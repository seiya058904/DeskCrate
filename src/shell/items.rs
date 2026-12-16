//! Folder enumeration (`FindFirstFileExW`, no COM), Explorer-like natural ordering,
//! incremental directory patching, and on-demand parallel folder loading.

use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_INVALID_NAME, ERROR_NO_MORE_FILES, HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
    FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    WIN32_FIND_DATAW,
};
use windows::Win32::UI::Shell::StrCmpLogicalW;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::PCWSTR;

use super::icons::{IconKey, SmallExt};
use crate::util::wide;

/// Compact directory item (48 bytes, single heap allocation for `name`).
/// `display()` and `ext_raw()` are zero-copy slices into `name`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    pub mtime: u64,
    file_stamp: u64,
    pub attrs: u32,
    display_len: u16,
    /// Byte index of the last `.` separating stem and extension, or `0` if none.
    dot: u16,
}

const ALWAYS_HIDE_EXT: &[&str] = &["lnk", "url", "pif", "appref-ms", "website"];
const PER_FILE_ICON: &[&str] =
    &["exe", "lnk", "ico", "url", "cur", "ani", "scr", "msc", "cpl", "appref-ms", "website", "pif"];

#[inline]
fn ext_in(raw: &str, list: &[&str]) -> bool {
    !raw.is_empty() && list.iter().any(|e| raw.eq_ignore_ascii_case(e))
}

/// Icon key for an arbitrary path (search results; attributes unknown).
pub fn key_for(dir: &str, name: &str, is_dir: bool) -> IconKey {
    if is_dir {
        return IconKey::Folder;
    }
    let (_, dot) = display_bounds(name, false, false);
    if dot == 0 {
        return IconKey::Path(super::join(dir, name), (0, 0));
    }
    let raw = &name[dot + 1..];
    if ext_in(raw, PER_FILE_ICON) {
        IconKey::Path(super::join(dir, name), (0, 0))
    } else {
        IconKey::Ext(SmallExt::from_raw(raw))
    }
}

/// Computes `(display_byte_len, dot_byte_index)` for a filename.
#[inline]
fn display_bounds(name: &str, is_dir: bool, hide_ext: bool) -> (usize, usize) {
    if is_dir {
        return (name.len(), 0);
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => {
            let ext = &name[dot + 1..];
            let hide = hide_ext || ext_in(ext, ALWAYS_HIDE_EXT);
            (if hide { dot } else { name.len() }, dot)
        }
        _ => (name.len(), 0),
    }
}

impl Item {
    pub fn new(name: String, attrs: u32, mtime: u64, file_stamp: u64, hide_ext: bool) -> Self {
        let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
        let (display_len, dot) = display_bounds(&name, is_dir, hide_ext);
        let display_len = u16::try_from(display_len).unwrap_or(u16::MAX);
        let dot = u16::try_from(dot).unwrap_or(0);
        Item { name, mtime, file_stamp, attrs, display_len, dot }
    }

    #[inline]
    pub fn is_dir(&self) -> bool {
        self.attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0
    }

    #[inline]
    pub fn display(&self) -> &str {
        let end = (self.display_len as usize).min(self.name.len());
        &self.name[..end]
    }

    #[inline]
    pub fn ext_raw(&self) -> &str {
        let dot = self.dot as usize;
        if dot == 0 || dot + 1 >= self.name.len() { "" } else { &self.name[dot + 1..] }
    }

    #[inline]
    pub fn has_hidden_ext(&self) -> bool {
        !self.is_dir() && self.dot != 0 && (self.display_len as usize) < self.name.len()
    }

    pub fn matches_filter(&self, lowercase_needle: &str) -> bool {
        if lowercase_needle.is_empty() {
            return true;
        }
        if lowercase_needle.is_ascii() && self.name.is_ascii() {
            let needle = lowercase_needle.as_bytes();
            return self.name.as_bytes().windows(needle.len()).any(|part| part.eq_ignore_ascii_case(needle));
        }
        // `display` is always a prefix of `name`, so checking `name` covers both.
        self.name.to_lowercase().contains(lowercase_needle)
    }

    /// Icon key; with `thumbs`, media and files with a shell thumbnail
    /// provider get a per-file thumbnail (upstream default), like Explorer.
    pub fn icon_key_with(&self, dir: &str, thumbs: bool) -> IconKey {
        if thumbs && !self.is_dir() && super::icons::has_thumbnail(self.ext_raw()) {
            return IconKey::Thumb(super::join(dir, &self.name), (self.mtime, self.file_stamp));
        }
        self.icon_key(dir)
    }

    pub fn icon_key(&self, dir: &str) -> IconKey {
        if self.is_dir() {
            // Explorer marks customised folders (desktop.ini) read-only or system.
            if self.attrs & (FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_SYSTEM.0) != 0 {
                IconKey::Path(super::join(dir, &self.name), (self.mtime, self.file_stamp))
            } else {
                IconKey::Folder
            }
        } else {
            let ext = self.ext_raw();
            if ext.is_empty() || ext_in(ext, PER_FILE_ICON) {
                IconKey::Path(super::join(dir, &self.name), (self.mtime, self.file_stamp))
            } else {
                IconKey::Ext(SmallExt::from_raw(ext))
            }
        }
    }
}

#[cfg(test)]
pub fn display_name(name: &str, is_dir: bool, hide_ext: bool) -> (String, String) {
    let (len, dot) = display_bounds(name, is_dir, hide_ext);
    let ext = if dot == 0 { String::new() } else { name[dot + 1..].to_ascii_lowercase() };
    (name[..len].to_owned(), ext)
}

fn item_from_find(data: &WIN32_FIND_DATAW, show_hidden: bool, hide_ext: bool) -> Option<Item> {
    let attrs = data.dwFileAttributes;
    if !show_hidden && attrs & FILE_ATTRIBUTE_HIDDEN.0 != 0 {
        return None;
    }
    let end = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
    // A lossy name could resolve to another real file with that spelling.
    let name = String::from_utf16(&data.cFileName[..end]).ok()?;
    let skip = name.is_empty()
        || name == "."
        || name == ".."
        || name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case("thumbs.db");
    if skip {
        return None;
    }
    let t = data.ftLastWriteTime;
    let mtime = ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
    let t = data.ftCreationTime;
    let created = ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
    let size = ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64;
    let file_stamp = created ^ size.rotate_left(21) ^ (attrs as u64).rotate_left(42);
    Some(Item::new(name, attrs, mtime, file_stamp, hide_ext))
}

/// Lists `dir`. A cancellation returns no snapshot; errors carry the Win32 code.
fn list(dir: &str, show_hidden: bool, hide_ext: bool, cancel: impl Fn() -> bool) -> Option<Result<Vec<Item>, u32>> {
    if dir.contains('\0') {
        return Some(Err(ERROR_INVALID_NAME.0));
    }
    let pattern = wide(&super::join(dir, "*"));
    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            &mut data as *mut _ as *mut _,
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    };
    let handle = match handle {
        Ok(h) => h,
        Err(e) => {
            let code = (e.code().0 as u32) & 0xFFFF;
            return Some(if code == ERROR_FILE_NOT_FOUND.0 { Ok(Vec::new()) } else { Err(code) });
        }
    };
    let mut out = Vec::new();
    let mut visited = 0usize;
    let result = loop {
        if visited.is_multiple_of(256) && cancel() {
            break None;
        }
        visited += 1;
        if let Some(item) = item_from_find(&data, show_hidden, hide_ext) {
            out.push(item);
        }
        if let Err(e) = unsafe { FindNextFileW(handle, &mut data) } {
            let code = (e.code().0 as u32) & 0xFFFF;
            break Some(if code == ERROR_NO_MORE_FILES.0 { Ok(out) } else { Err(code) });
        }
    };
    unsafe {
        let _ = FindClose(handle);
    }
    if cancel() {
        return None;
    }
    result.map(|result| {
        result.map(|mut items| {
            sort(&mut items);
            items
        })
    })
}

/// Probes one specific top-level filename inside `dir` without enumerating siblings.
/// Returns `None` when callers should fall back to a full directory scan.
fn probe_single(dir: &str, name: &str, show_hidden: bool, hide_ext: bool) -> Option<Option<Item>> {
    if dir.contains('\0')
        || name.is_empty()
        || name.contains(['*', '?', '\\', '/', '\0'])
        || name == "."
        || name == ".."
    {
        return None;
    }
    if name.eq_ignore_ascii_case("desktop.ini") || name.eq_ignore_ascii_case("thumbs.db") {
        return Some(None);
    }
    let pattern = wide(&super::join(dir, name));
    let mut data = WIN32_FIND_DATAW::default();
    let handle = unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            &mut data as *mut _ as *mut _,
            FindExSearchNameMatch,
            None,
            Default::default(),
        )
    };
    match handle {
        Ok(h) => {
            unsafe {
                let _ = FindClose(h);
            }
            Some(item_from_find(&data, show_hidden, hide_ext))
        }
        Err(e) => {
            let code = (e.code().0 as u32) & 0xFFFF;
            if code == ERROR_FILE_NOT_FOUND.0 {
                Some(None)
            } else {
                // Directory vanished, access denied, or network error: let full scan report it.
                None
            }
        }
    }
}

// ---- Explorer-identical natural ordering ------------------------------------

/// Calibrates single-character ASCII ordering against the system's `StrCmpLogicalW`
/// once per process so the pure-ASCII fast path matches Windows on every locale.
fn ascii_ranks() -> &'static [u8; 128] {
    static RANKS: OnceLock<[u8; 128]> = OnceLock::new();
    RANKS.get_or_init(|| {
        let mut chars: [u8; 128] = std::array::from_fn(|i| i as u8);
        chars.sort_by(|&a, &b| {
            let wa = [u16::from(a), 0];
            let wb = [u16::from(b), 0];
            let r = unsafe { StrCmpLogicalW(PCWSTR(wa.as_ptr()), PCWSTR(wb.as_ptr())) };
            r.cmp(&0)
        });
        let mut ranks = [0u8; 128];
        let mut rank = 0u8;
        for (idx, &ch) in chars.iter().enumerate() {
            if idx > 0 {
                let wa = [u16::from(chars[idx - 1]), 0];
                let wb = [u16::from(ch), 0];
                if unsafe { StrCmpLogicalW(PCWSTR(wa.as_ptr()), PCWSTR(wb.as_ptr())) } != 0 {
                    rank += 1;
                }
            }
            ranks[ch as usize] = rank;
        }
        ranks
    })
}

/// Pure-ASCII natural comparator calibrated to match `StrCmpLogicalW` exactly.
/// Returns `None` on runs exceeding 9 significant digits so Win32's 32-bit
/// overflow semantics are delegated directly to `StrCmpLogicalW`.
fn cmp_ascii_logical(a: &[u8], b: &[u8]) -> Option<Ordering> {
    let ranks = ascii_ranks();
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.len() && j < b.len() {
        let (ca, cb) = (a[i], b[j]);
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let sa = i;
            let sb = j;
            while i < a.len() && a[i] == b'0' {
                i += 1;
            }
            while j < b.len() && b[j] == b'0' {
                j += 1;
            }
            let za = i - sa;
            let zb = j - sb;
            let da = i;
            let db = j;
            while i < a.len() && a[i].is_ascii_digit() {
                i += 1;
            }
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let sig_a = &a[da..i];
            let sig_b = &b[db..j];
            if sig_a.len() > 9 || sig_b.len() > 9 {
                return None;
            }
            match sig_a.len().cmp(&sig_b.len()).then_with(|| sig_a.cmp(sig_b)) {
                Ordering::Equal => {
                    // StrCmpLogicalW breaks equal numeric runs immediately by total
                    // digit length: more leading zeros sorts BEFORE fewer ("01" < "1").
                    if za != zb {
                        return Some(zb.cmp(&za));
                    }
                }
                ord => return Some(ord),
            }
        } else {
            if ca != cb {
                let ord = ranks[ca as usize].cmp(&ranks[cb as usize]);
                if ord != Ordering::Equal {
                    return Some(ord);
                }
            }
            i += 1;
            j += 1;
        }
    }
    Some(a.len().saturating_sub(i).cmp(&b.len().saturating_sub(j)))
}

#[inline]
fn is_simple_ascii(s: &str) -> bool {
    // Exclude '-' and '\'' because Windows word-sort gives them secondary weights
    // ("a-b" > "ab"), and exclude control characters.
    s.bytes().all(|b| (0x20..0x7F).contains(&b) && b != b'-' && b != b'\'')
}

fn cmp_win32_str(a: &str, b: &str) -> Ordering {
    let mut ba = [0u16; 264];
    let mut bb = [0u16; 264];
    if a.is_ascii() && b.is_ascii() && a.len() < ba.len() && b.len() < bb.len() {
        for (dst, &ch) in ba.iter_mut().zip(a.as_bytes()) {
            *dst = u16::from(ch);
        }
        ba[a.len()] = 0;
        for (dst, &ch) in bb.iter_mut().zip(b.as_bytes()) {
            *dst = u16::from(ch);
        }
        bb[b.len()] = 0;
        return unsafe { StrCmpLogicalW(PCWSTR(ba.as_ptr()), PCWSTR(bb.as_ptr())) }.cmp(&0);
    }
    let wa = wide(a);
    let wb = wide(b);
    unsafe { StrCmpLogicalW(PCWSTR(wa.as_ptr()), PCWSTR(wb.as_ptr())) }.cmp(&0)
}

/// Natural ordering identical to `StrCmpLogicalW`.
pub fn cmp_natural_str(a: &str, b: &str) -> Ordering {
    if is_simple_ascii(a)
        && is_simple_ascii(b)
        && let Some(ord) = cmp_ascii_logical(a.as_bytes(), b.as_bytes())
    {
        return ord;
    }
    cmp_win32_str(a, b)
}

#[inline]
fn cmp_item_key(item: &Item, is_dir: bool, display: &str) -> Ordering {
    is_dir.cmp(&item.is_dir()).then_with(|| cmp_natural_str(item.display(), display))
}

fn names_match(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b || a.to_lowercase() == b.to_lowercase()
    }
}

/// Folders first, then Explorer's natural ("logical") order.
fn sort(items: &mut [Item]) {
    if items.len() <= 1 {
        return;
    }
    // Stable partition: folders before files (preserving enumeration order within each half).
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let split = items.iter().filter(|it| it.is_dir()).count();
    if split > 0 && split < items.len() {
        dirs.reserve(split);
        files.reserve(items.len() - split);
        for it in items.iter_mut() {
            if it.is_dir() {
                dirs.push(std::mem::take(it));
            } else {
                files.push(std::mem::take(it));
            }
        }
        sort_slice(&mut dirs);
        sort_slice(&mut files);
        for (dst, src) in items.iter_mut().zip(dirs.into_iter().chain(files)) {
            *dst = src;
        }
        return;
    }
    sort_slice(items);
}

#[inline]
fn is_u16_digit(c: u16) -> bool {
    (b'0' as u16..=b'9' as u16).contains(&c)
}

/// Fast UTF-16 natural comparison for arbitrary Unicode/hyphenated strings.
/// Commits an ordering only when the strings are identical or their first
/// difference is a numeric run (<= 9 significant digits) or printable-ASCII
/// end-of-string; otherwise returns `None` so callers delegate from index 0
/// to Win32 `StrCmpLogicalW`.
fn cmp_utf16_prefix_numeric(a: &[u16], b: &[u16]) -> Option<Ordering> {
    let (mut i, mut j) = (0usize, 0usize);
    loop {
        let ca = *a.get(i).unwrap_or(&0);
        let cb = *b.get(j).unwrap_or(&0);
        if ca == 0 && cb == 0 {
            return Some(Ordering::Equal);
        }
        if ca == 0 {
            return ((0x20..0x7F).contains(&cb)).then_some(Ordering::Less);
        }
        if cb == 0 {
            return ((0x20..0x7F).contains(&ca)).then_some(Ordering::Greater);
        }
        if is_u16_digit(ca) && is_u16_digit(cb) {
            let sa = i;
            let sb = j;
            while i < a.len() && a[i] == b'0' as u16 {
                i += 1;
            }
            while j < b.len() && b[j] == b'0' as u16 {
                j += 1;
            }
            let za = i - sa;
            let zb = j - sb;
            let da = i;
            let db = j;
            while i < a.len() && is_u16_digit(a[i]) {
                i += 1;
            }
            while j < b.len() && is_u16_digit(b[j]) {
                j += 1;
            }
            let sig_a = &a[da..i];
            let sig_b = &b[db..j];
            if sig_a.len() > 9 || sig_b.len() > 9 {
                return None;
            }
            match sig_a.len().cmp(&sig_b.len()).then_with(|| sig_a.cmp(sig_b)) {
                Ordering::Equal => {
                    if za != zb {
                        return Some(zb.cmp(&za));
                    }
                }
                ord => return Some(ord),
            }
        } else if ca == cb {
            i += 1;
            j += 1;
        } else {
            return None;
        }
    }
}

fn sort_slice(items: &mut [Item]) {
    if items.len() <= 1 {
        return;
    }
    // Encode UTF-16 only for non-simple-ASCII entries; pure-ASCII entries compare in-place
    // directly on `Item::display().as_bytes()` with zero FFI overhead.
    let mut keys: Vec<u16> = Vec::new();
    const ASCII_SENTINEL: u32 = u32::MAX;
    let mut order: Vec<(u32, u32, u32)> = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let disp = item.display();
        let (key_off, key_len) = if is_simple_ascii(disp) {
            (ASCII_SENTINEL, 0)
        } else {
            let start = keys.len() as u32;
            keys.extend(disp.encode_utf16());
            let len = keys.len() as u32 - start;
            keys.push(0);
            (start, len)
        };
        order.push((index as u32, key_off, key_len));
    }
    order.sort_unstable_by(|&(a, a_off, a_len), &(b, b_off, b_len)| {
        let ord = if a_off == ASCII_SENTINEL && b_off == ASCII_SENTINEL {
            let sa = items[a as usize].display();
            let sb = items[b as usize].display();
            cmp_ascii_logical(sa.as_bytes(), sb.as_bytes()).unwrap_or_else(|| cmp_win32_str(sa, sb))
        } else if a_off != ASCII_SENTINEL && b_off != ASCII_SENTINEL {
            let sa = &keys[a_off as usize..(a_off + a_len) as usize];
            let sb = &keys[b_off as usize..(b_off + b_len) as usize];
            cmp_utf16_prefix_numeric(sa, sb).unwrap_or_else(|| {
                let r = unsafe {
                    StrCmpLogicalW(PCWSTR(keys.as_ptr().add(a_off as usize)), PCWSTR(keys.as_ptr().add(b_off as usize)))
                };
                r.cmp(&0)
            })
        } else if a_off == ASCII_SENTINEL {
            let mut buf = [0u16; 264];
            let s = items[a as usize].display();
            if s.len() < buf.len() {
                for (dst, &ch) in buf.iter_mut().zip(s.as_bytes()) {
                    *dst = u16::from(ch);
                }
                buf[s.len()] = 0;
                unsafe { StrCmpLogicalW(PCWSTR(buf.as_ptr()), PCWSTR(keys.as_ptr().add(b_off as usize))) }.cmp(&0)
            } else {
                let w = wide(s);
                unsafe { StrCmpLogicalW(PCWSTR(w.as_ptr()), PCWSTR(keys.as_ptr().add(b_off as usize))) }.cmp(&0)
            }
        } else {
            let mut buf = [0u16; 264];
            let s = items[b as usize].display();
            if s.len() < buf.len() {
                for (dst, &ch) in buf.iter_mut().zip(s.as_bytes()) {
                    *dst = u16::from(ch);
                }
                buf[s.len()] = 0;
                unsafe { StrCmpLogicalW(PCWSTR(keys.as_ptr().add(a_off as usize)), PCWSTR(buf.as_ptr())) }.cmp(&0)
            } else {
                let w = wide(s);
                unsafe { StrCmpLogicalW(PCWSTR(keys.as_ptr().add(a_off as usize)), PCWSTR(w.as_ptr())) }.cmp(&0)
            }
        };
        ord.then_with(|| a.cmp(&b))
    });
    // Apply destination -> source permutation in place.
    for start in 0..items.len() {
        let mut current = start;
        while order[current].0 as usize != start {
            let next = order[current].0 as usize;
            items.swap(current, next);
            order[current].0 = current as u32;
            current = next;
        }
        order[current].0 = current as u32;
    }
}

// ---- Incremental patch application ------------------------------------------

pub struct Probe {
    pub query: String,
    pub item: Option<Item>,
}

#[derive(Default, Debug)]
pub struct PatchOutcome {
    pub structure_changed: bool,
    pub meta_changed: Vec<usize>,
    pub latest_changed: bool,
}

fn find_in_sorted(items: &[Item], is_dir: bool, display: &str, name: &str) -> Option<usize> {
    let start = items.partition_point(|it| cmp_item_key(it, is_dir, display) == Ordering::Less);
    for (offset, it) in items[start..].iter().enumerate() {
        if it.is_dir() != is_dir || cmp_natural_str(it.display(), display) != Ordering::Equal {
            break;
        }
        if names_match(&it.name, name) {
            return Some(start + offset);
        }
    }
    None
}

fn compute_latest(items: &[Item]) -> Option<usize> {
    items.iter().enumerate().filter(|(_, item)| item.mtime != 0).max_by_key(|(_, item)| item.mtime).map(|(i, _)| i)
}

/// Applies targeted file probes to an already-sorted item slice in O(k log N).
pub fn apply_probes(
    items: &mut Vec<Item>,
    latest: &mut Option<usize>,
    probes: Vec<Probe>,
    hide_ext: bool,
) -> PatchOutcome {
    let mut out = PatchOutcome::default();
    let old_latest_idx = *latest;
    let old_latest_mtime = old_latest_idx.and_then(|i| items.get(i)).map(|it| it.mtime);
    let mut latest_mtime_dropped = false;

    for Probe { query, item } in probes {
        match item {
            Some(new_item) => {
                let is_dir = new_item.is_dir();
                let found = find_in_sorted(items, is_dir, new_item.display(), &new_item.name).or_else(|| {
                    (!names_match(&query, &new_item.name)).then(|| {
                        let (qlen, _) = display_bounds(&query, is_dir, hide_ext);
                        find_in_sorted(items, is_dir, &query[..qlen], &query)
                    })?
                });
                if let Some(idx) = found {
                    if items[idx] == new_item {
                        continue;
                    }
                    let same_identity = items[idx].name == new_item.name
                        && items[idx].display_len == new_item.display_len
                        && items[idx].dot == new_item.dot
                        && items[idx].is_dir() == new_item.is_dir();
                    if old_latest_idx == Some(idx) && new_item.mtime < items[idx].mtime {
                        latest_mtime_dropped = true;
                    }
                    items[idx] = new_item;
                    if same_identity {
                        if !out.structure_changed && !out.meta_changed.contains(&idx) {
                            out.meta_changed.push(idx);
                        }
                    } else {
                        out.structure_changed = true;
                    }
                } else {
                    // Check if the same name existed with opposite file/dir kind (e.g. replaced).
                    let opp_dir = !is_dir;
                    let (opp_len, _) = display_bounds(&new_item.name, opp_dir, hide_ext);
                    if let Some(opp_idx) = find_in_sorted(items, opp_dir, &new_item.name[..opp_len], &new_item.name) {
                        items.remove(opp_idx);
                    }
                    let pos =
                        items.partition_point(|it| cmp_item_key(it, is_dir, new_item.display()) != Ordering::Greater);
                    items.insert(pos, new_item);
                    out.structure_changed = true;
                }
            }
            None => {
                let (flen, _) = display_bounds(&query, false, hide_ext);
                let found = find_in_sorted(items, false, &query[..flen], &query)
                    .or_else(|| find_in_sorted(items, true, &query, &query));
                if let Some(idx) = found {
                    items.remove(idx);
                    out.structure_changed = true;
                }
            }
        }
    }

    if out.structure_changed {
        out.meta_changed.clear();
        let new_latest = compute_latest(items);
        out.latest_changed = new_latest != old_latest_idx || new_latest.is_some();
        *latest = new_latest;
    } else if !out.meta_changed.is_empty() {
        let new_latest = match old_latest_idx {
            Some(mut best_idx) if !latest_mtime_dropped => {
                let mut best_mtime = old_latest_mtime.unwrap_or(0);
                for &idx in &out.meta_changed {
                    let m = items[idx].mtime;
                    if m > best_mtime || (m == best_mtime && m != 0 && idx > best_idx) {
                        best_mtime = m;
                        best_idx = idx;
                    }
                }
                (best_mtime != 0).then_some(best_idx)
            }
            _ => compute_latest(items),
        };
        out.latest_changed = new_latest != old_latest_idx;
        *latest = new_latest;
    }
    out
}

// ---- Async FolderLoader (on-demand parallel workers + UNC isolation) --------

enum FolderOp {
    Full,
    Patch(Vec<String>),
}

struct FolderRequest {
    token: u64,
    revision: u64,
    dir: String,
    show_hidden: bool,
    hide_ext: bool,
    op: FolderOp,
}

pub enum FolderUpdate {
    Full(FolderSnapshot),
    Patch(Vec<Probe>),
}

pub struct FolderReply {
    pub token: u64,
    pub revision: u64,
    pub result: Result<FolderUpdate, u32>,
}

pub struct FolderSnapshot {
    pub items: Vec<Item>,
    pub latest: Option<usize>,
}

#[derive(Default)]
struct FolderQueue {
    revision: u64,
    live: HashMap<u64, u64>,
    pending: VecDeque<FolderRequest>,
    ready: Vec<FolderReply>,
    workers: usize,
    idle_workers: usize,
    max_workers: usize,
    closed: bool,
}

const HELPER_IDLE_TIMEOUT: Duration = Duration::from_secs(2);

/// Enumerates and patches off the UI thread. Keeps one parked worker at idle,
/// and spawns short-lived helpers when multiple grids load concurrently or a
/// slow UNC share occupies a worker.
pub struct FolderLoader {
    queue: Arc<(Mutex<FolderQueue>, Condvar)>,
    notify: isize,
    msg: u32,
}

impl FolderLoader {
    pub fn new(notify: HWND, msg: u32) -> Self {
        let max_workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(2, 4);
        let queue =
            Arc::new((Mutex::new(FolderQueue { workers: 1, max_workers, ..Default::default() }), Condvar::new()));
        let worker_queue = Arc::clone(&queue);
        let hwnd = notify.0 as isize;
        std::thread::Builder::new()
            .name("folders".into())
            .stack_size(256 * 1024)
            .spawn(move || load_folders(worker_queue, hwnd, msg, false))
            .expect("spawn folder worker");
        Self { queue, notify: hwnd, msg }
    }

    pub fn request(&self, token: u64, dir: String, show_hidden: bool, hide_ext: bool) -> u64 {
        self.enqueue(token, dir, show_hidden, hide_ext, FolderOp::Full)
    }

    pub fn request_patch(&self, token: u64, dir: String, show_hidden: bool, hide_ext: bool, names: Vec<String>) -> u64 {
        if names.is_empty() {
            return self.request(token, dir, show_hidden, hide_ext);
        }
        self.enqueue(token, dir, show_hidden, hide_ext, FolderOp::Patch(names))
    }

    fn enqueue(&self, token: u64, dir: String, show_hidden: bool, hide_ext: bool, op: FolderOp) -> u64 {
        let (lock, wake) = &*self.queue;
        let mut queue = lock.lock().unwrap();
        queue.revision += 1;
        let revision = queue.revision;
        queue.live.insert(token, revision);
        if matches!(op, FolderOp::Full) {
            queue.ready.retain(|reply| reply.token != token);
        }
        if let Some(req) = queue.pending.iter_mut().find(|req| req.token == token) {
            let next_op = match (&mut req.op, op) {
                (FolderOp::Patch(old), FolderOp::Patch(new))
                    if req.dir == dir && req.show_hidden == show_hidden && req.hide_ext == hide_ext =>
                {
                    let mut merged = std::mem::take(old);
                    let mut overflow = false;
                    for n in new {
                        if !merged.iter().any(|e| e.eq_ignore_ascii_case(&n)) {
                            if merged.len() >= crate::win::watcher::MAX_DELTA_NAMES {
                                overflow = true;
                                break;
                            }
                            merged.push(n);
                        }
                    }
                    if overflow { FolderOp::Full } else { FolderOp::Patch(merged) }
                }
                _ => FolderOp::Full,
            };
            *req = FolderRequest { token, revision, dir, show_hidden, hide_ext, op: next_op };
        } else {
            queue.pending.push_back(FolderRequest { token, revision, dir, show_hidden, hide_ext, op });
        }
        let spawn_helper = queue.idle_workers == 0 && queue.workers < queue.max_workers && !queue.closed;
        if spawn_helper {
            queue.workers += 1;
        }
        wake.notify_one();
        drop(queue);
        if spawn_helper {
            let worker_queue = Arc::clone(&self.queue);
            let hwnd = self.notify;
            let msg = self.msg;
            if std::thread::Builder::new()
                .name("folders-aux".into())
                .stack_size(256 * 1024)
                .spawn(move || load_folders(worker_queue, hwnd, msg, true))
                .is_err()
            {
                self.queue.0.lock().unwrap().workers -= 1;
            }
        }
        revision
    }

    pub fn cancel(&self, token: u64) {
        let mut queue = self.queue.0.lock().unwrap();
        queue.live.remove(&token);
        queue.pending.retain(|req| req.token != token);
        queue.ready.retain(|reply| reply.token != token);
    }

    pub fn drain(&self) -> Vec<FolderReply> {
        std::mem::take(&mut self.queue.0.lock().unwrap().ready)
    }
}

impl Drop for FolderLoader {
    fn drop(&mut self) {
        let (lock, wake) = &*self.queue;
        lock.lock().unwrap().closed = true;
        wake.notify_all();
    }
}

fn load_folders(queue: Arc<(Mutex<FolderQueue>, Condvar)>, notify: isize, msg: u32, ephemeral: bool) {
    let (lock, wake) = &*queue;
    loop {
        let req = {
            let mut q = lock.lock().unwrap();
            q.idle_workers += 1;
            loop {
                if q.closed {
                    q.idle_workers -= 1;
                    q.workers -= 1;
                    return;
                }
                if let Some(req) = q.pending.pop_front() {
                    q.idle_workers -= 1;
                    break req;
                }
                if ephemeral {
                    let (guard, timeout) = wake.wait_timeout(q, HELPER_IDLE_TIMEOUT).unwrap();
                    q = guard;
                    if timeout.timed_out() && q.pending.is_empty() {
                        q.idle_workers -= 1;
                        q.workers -= 1;
                        return;
                    }
                } else {
                    q = wake.wait(q).unwrap();
                }
            }
        };
        let is_cancelled = || {
            let q = lock.lock().unwrap();
            q.closed || q.live.get(&req.token) != Some(&req.revision)
        };
        let update: Option<Result<FolderUpdate, u32>> = match req.op {
            FolderOp::Patch(names) => {
                let mut probes = Vec::with_capacity(names.len());
                let mut fallback = false;
                for name in names {
                    if is_cancelled() {
                        fallback = false;
                        probes.clear();
                        break;
                    }
                    match probe_single(&req.dir, &name, req.show_hidden, req.hide_ext) {
                        Some(item) => probes.push(Probe { query: name, item }),
                        None => {
                            fallback = true;
                            break;
                        }
                    }
                }
                if is_cancelled() {
                    None
                } else if fallback {
                    list(&req.dir, req.show_hidden, req.hide_ext, is_cancelled).map(|res| {
                        res.map(|items| {
                            let latest = compute_latest(&items);
                            FolderUpdate::Full(FolderSnapshot { items, latest })
                        })
                    })
                } else {
                    Some(Ok(FolderUpdate::Patch(probes)))
                }
            }
            FolderOp::Full => list(&req.dir, req.show_hidden, req.hide_ext, is_cancelled).map(|res| {
                res.map(|items| {
                    let latest = compute_latest(&items);
                    FolderUpdate::Full(FolderSnapshot { items, latest })
                })
            }),
        };
        let Some(result) = update else { continue };
        let mut q = lock.lock().unwrap();
        if q.closed || q.live.get(&req.token) != Some(&req.revision) {
            continue;
        }
        q.live.remove(&req.token);
        let needs_wake = q.ready.is_empty();
        q.ready.push(FolderReply { token: req.token, revision: req.revision, result });
        if needs_wake {
            unsafe {
                let _ = PostMessageW(Some(HWND(notify as *mut _)), msg, WPARAM(0), LPARAM(0));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: String, is_dir: bool, hide_ext: bool) -> Item {
        let attrs = if is_dir { FILE_ATTRIBUTE_DIRECTORY.0 } else { 0 };
        Item::new(name, attrs, 0, 0, hide_ext)
    }

    #[test]
    fn compact_item_size_and_display_names() {
        assert_eq!(std::mem::size_of::<Item>(), 48);
        assert_eq!(display_name("App.lnk", false, false).0, "App");
        assert_eq!(display_name("a.pdf", false, false).0, "a.pdf");
        assert_eq!(display_name("a.pdf", false, true).0, "a");
        assert_eq!(display_name(".gitignore", false, true).0, ".gitignore");
        assert_eq!(display_name("dir.v2", true, true).0, "dir.v2");

        let it = sample("Report.PDF".into(), false, true);
        assert_eq!(it.display(), "Report");
        assert_eq!(it.ext_raw(), "PDF");
        assert!(it.has_hidden_ext());
        assert!(it.matches_filter("rep"));
        assert!(it.matches_filter("pdf"));
    }

    #[test]
    fn natural_order_folders_first() {
        let mk = |n: &str, d: bool| sample(n.into(), d, false);
        let mut v = vec![mk("file10", false), mk("file2", false), mk("zdir", true)];
        sort(&mut v);
        let names: Vec<_> = v.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["zdir", "file2", "file10"]);
    }

    #[test]
    fn equal_display_names_preserve_order() {
        let mut items = vec![
            sample("a10.txt".into(), false, true),
            sample("A2.jpg".into(), false, true),
            sample("A2.txt".into(), false, true),
            sample("dir".into(), true, true),
        ];
        sort(&mut items);
        assert_eq!(items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["dir", "A2.jpg", "A2.txt", "a10.txt"]);
    }

    #[test]
    fn ascii_fast_path_matches_win32_strcmplogicalw() {
        let cases = [
            "",
            " ",
            "!",
            "_",
            "0",
            "00",
            "000",
            "1",
            "01",
            "001",
            "01a",
            "1a",
            "01b",
            "1b",
            "2",
            "10",
            "010",
            "999999999",
            "1000000000",
            "2147483647",
            "2147483648",
            "00000000001",
            "00000000002",
            "9999999999999999999999999999",
            "10000000000000000000000000000",
            "a",
            "A",
            "a-b",
            "ab",
            "a'b",
            "a--b",
            "co-op",
            "coop",
            "a-1",
            "a1",
            "a0",
            "a00",
            "a1",
            "a01",
            "a2",
            "a10",
            "a_1",
            "a 1",
            "a.1",
            "a1b",
            "a01a",
            "Report 0 sample",
            "Report 2 sample",
            "Report 10 sample",
            "Report 100 sample",
            "file (2)",
            "file (10)",
            "file",
            "FILE",
            "~temp",
            "[draft]",
            "a-b",
            "ab",
            "a'b",
            "Report-0-1",
            "归档-10",
            "归档-2",
            "Invoicé-10",
            "Invoicé-2",
        ];
        for &a in &cases {
            for &b in &cases {
                let wa = wide(a);
                let wb = wide(b);
                let expected = unsafe { StrCmpLogicalW(PCWSTR(wa.as_ptr()), PCWSTR(wb.as_ptr())) }.cmp(&0);
                let actual = cmp_natural_str(a, b);
                assert_eq!(actual, expected, "mismatch comparing {a:?} vs {b:?}");
            }
        }
        // Exhaustively verify every printable ASCII byte in word & digit context.
        for byte in 0x20u8..0x7F {
            let ch = byte as char;
            let s1 = format!("a{ch}b");
            let s2 = format!("a{ch}2");
            let s3 = format!("a{ch}10");
            for (a, b) in [(s1.as_str(), "ab"), (s1.as_str(), "a_b"), (s2.as_str(), s3.as_str()), (s2.as_str(), "a2")] {
                let wa = wide(a);
                let wb = wide(b);
                let expected = unsafe { StrCmpLogicalW(PCWSTR(wa.as_ptr()), PCWSTR(wb.as_ptr())) }.cmp(&0);
                assert_eq!(cmp_natural_str(a, b), expected, "byte {byte:#x} ({ch:?}): {a:?} vs {b:?}");
            }
        }
        // Verify UTF-16 prefix+numeric fast path on adversarial Unicode & punctuation cases.
        let utf16_cases = [
            "a",
            "a-",
            "a'",
            "a-1",
            "a-01",
            "a-2",
            "a-10",
            "01-b",
            "1-a",
            "a-1b",
            "a-1-a",
            "归档-1",
            "归档-01",
            "归档-2",
            "归档-10",
            "归档-01a",
            "归档-1b",
            "e\u{0301}",
            "e\u{0301}1",
            "e\u{0301}2",
            "\u{1F600}2",
            "\u{1F600}10",
            "\u{1F601}2",
            "a\u{200B}",
        ];
        for &a in &utf16_cases {
            for &b in &utf16_cases {
                let wa: Vec<u16> = a.encode_utf16().collect();
                let wb: Vec<u16> = b.encode_utf16().collect();
                let wa0 = wide(a);
                let wb0 = wide(b);
                let expected = unsafe { StrCmpLogicalW(PCWSTR(wa0.as_ptr()), PCWSTR(wb0.as_ptr())) }.cmp(&0);
                if let Some(actual) = cmp_utf16_prefix_numeric(&wa, &wb) {
                    assert_eq!(actual, expected, "utf16 fast-path mismatch comparing {a:?} vs {b:?}");
                }
            }
        }
    }

    #[test]
    fn incremental_patch_updates_inserts_and_removes_in_order() {
        let mut items = vec![
            Item::new("dir_b".into(), FILE_ATTRIBUTE_DIRECTORY.0, 10, 1, true),
            Item::new("Report 1.txt".into(), 0, 20, 1, true),
            Item::new("Report 2.txt".into(), 0, 30, 1, true),
            Item::new("Report 10.txt".into(), 0, 40, 1, true),
        ];
        let mut latest = compute_latest(&items);
        assert_eq!(latest, Some(3));

        // 1. Metadata-only touch on existing item keeps structure intact.
        let out = apply_probes(
            &mut items,
            &mut latest,
            vec![Probe { query: "Report 1.txt".into(), item: Some(Item::new("Report 1.txt".into(), 0, 99, 2, true)) }],
            true,
        );
        assert!(!out.structure_changed);
        assert_eq!(out.meta_changed, vec![1]);
        assert!(out.latest_changed);
        assert_eq!(latest, Some(1));

        // 2. Adding a folder + removing a file + adding a file preserves exact sorted order.
        let out = apply_probes(
            &mut items,
            &mut latest,
            vec![
                Probe {
                    query: "000-marker".into(),
                    item: Some(Item::new("000-marker".into(), FILE_ATTRIBUTE_DIRECTORY.0, 120, 1, true)),
                },
                Probe { query: "Report 2.txt".into(), item: None },
                Probe { query: "Report 3.txt".into(), item: Some(Item::new("Report 3.txt".into(), 0, 50, 1, true)) },
            ],
            true,
        );
        assert!(out.structure_changed);
        assert_eq!(
            items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["000-marker", "dir_b", "Report 1.txt", "Report 3.txt", "Report 10.txt"]
        );
        assert_eq!(latest, Some(0));
    }

    #[test]
    #[ignore = "Windows natural-sort before/after benchmark"]
    fn compare_natural_sort() {
        fn before(items: &mut [Item]) {
            let keys: Vec<Vec<u16>> = items.iter().map(|item| wide(item.display())).collect();
            let mut order: Vec<_> = (0..items.len()).collect();
            order.sort_by(|&a, &b| {
                items[b].is_dir().cmp(&items[a].is_dir()).then_with(|| {
                    let r = unsafe { StrCmpLogicalW(PCWSTR(keys[a].as_ptr()), PCWSTR(keys[b].as_ptr())) };
                    r.cmp(&0)
                })
            });
            let sorted: Vec<_> = order.iter().map(|&i| items[i].clone()).collect();
            items.clone_from_slice(&sorted);
        }
        for n in [128, 10_000, 50_000] {
            let mut fixture: Vec<_> = (0..n)
                .map(|i| {
                    let display = format!("{}-{}-{i}", ["Report", "归档", "Invoicé", "画像"][i % 4], i % 151);
                    sample(format!("{display}.txt"), i % 31 == 0, true)
                })
                .collect();
            fixture.sort_unstable_by(|a, b| a.name.cmp(&b.name));
            let mut old_samples = Vec::new();
            let mut new_samples = Vec::new();
            for _ in 0..13 {
                let mut old = fixture.clone();
                let mut new = fixture.clone();
                let start = std::time::Instant::now();
                before(&mut old);
                old_samples.push(start.elapsed().as_secs_f64() * 1000.0);
                let start = std::time::Instant::now();
                sort(&mut new);
                new_samples.push(start.elapsed().as_secs_f64() * 1000.0);
                assert_eq!(old, new);
            }
            old_samples.sort_by(f64::total_cmp);
            new_samples.sort_by(f64::total_cmp);
            println!("{n:>5} entries: median {:.3} -> {:.3} ms", old_samples[6], new_samples[6]);
        }
    }
}
