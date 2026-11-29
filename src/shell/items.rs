//! Folder enumeration (FindFirstFileEx, no COM) and Explorer-like ordering.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_INVALID_NAME, ERROR_NO_MORE_FILES, HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_SYSTEM,
    FIND_FIRST_EX_LARGE_FETCH, FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
    WIN32_FIND_DATAW,
};
use windows::Win32::UI::Shell::StrCmpLogicalW;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::PCWSTR;

use super::icons::IconKey;
use crate::util::wide;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    pub display: String,
    pub is_dir: bool,
    pub attrs: u32,
    pub ext: String,
    /// Last write time (FILETIME ticks); drives the capsule's "latest" summary.
    pub mtime: u64,
    file_stamp: u64,
}

/// Icon key for an arbitrary path (search results; attributes unknown).
pub fn key_for(dir: &str, name: &str, is_dir: bool) -> IconKey {
    if is_dir {
        return IconKey::Folder;
    }
    let (_, ext) = display_name(name, false, false);
    if ext.is_empty() || PER_FILE_ICON.contains(&ext.as_str()) {
        IconKey::Path(super::join(dir, name), (0, 0))
    } else {
        IconKey::Ext(ext)
    }
}

const ALWAYS_HIDE_EXT: &[&str] = &["lnk", "url", "pif", "appref-ms", "website"];
const PER_FILE_ICON: &[&str] =
    &["exe", "lnk", "ico", "url", "cur", "ani", "scr", "msc", "cpl", "appref-ms", "website", "pif"];

impl Item {
    pub fn matches_filter(&self, lowercase_needle: &str) -> bool {
        if lowercase_needle.is_ascii() && self.name.is_ascii() {
            let needle = lowercase_needle.as_bytes();
            // `display` is always a prefix of the ASCII full name.
            return needle.is_empty()
                || self.name.as_bytes().windows(needle.len()).any(|part| part.eq_ignore_ascii_case(needle));
        }
        self.name.to_lowercase().contains(lowercase_needle)
            || (self.display != self.name && self.display.to_lowercase().contains(lowercase_needle))
    }

    /// Icon key; with `thumbs`, media and files with a shell thumbnail
    /// provider get a per-file thumbnail (upstream default), like Explorer.
    pub fn icon_key_with(&self, dir: &str, thumbs: bool) -> IconKey {
        if thumbs && !self.is_dir && super::icons::has_thumbnail(&self.ext) {
            return IconKey::Thumb(super::join(dir, &self.name), (self.mtime, self.file_stamp));
        }
        self.icon_key(dir)
    }

    pub fn icon_key(&self, dir: &str) -> IconKey {
        if self.is_dir {
            // Explorer marks customised folders (desktop.ini) read-only or system.
            if self.attrs & (FILE_ATTRIBUTE_READONLY.0 | FILE_ATTRIBUTE_SYSTEM.0) != 0 {
                IconKey::Path(super::join(dir, &self.name), (self.mtime, self.file_stamp))
            } else {
                IconKey::Folder
            }
        } else if self.ext.is_empty() || PER_FILE_ICON.contains(&self.ext.as_str()) {
            IconKey::Path(super::join(dir, &self.name), (self.mtime, self.file_stamp))
        } else {
            IconKey::Ext(self.ext.clone())
        }
    }
}

pub fn display_name(name: &str, is_dir: bool, hide_ext: bool) -> (String, String) {
    if is_dir {
        return (name.to_owned(), String::new());
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => {
            let ext = name[dot + 1..].to_ascii_lowercase();
            let hide = hide_ext || ALWAYS_HIDE_EXT.contains(&ext.as_str());
            let shown = if hide { name[..dot].to_owned() } else { name.to_owned() };
            (shown, ext)
        }
        _ => (name.to_owned(), String::new()),
    }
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
        let attrs = data.dwFileAttributes;
        let name = if show_hidden || attrs & FILE_ATTRIBUTE_HIDDEN.0 == 0 {
            let end = data.cFileName.iter().position(|&c| c == 0).unwrap_or(data.cFileName.len());
            // A lossy name could resolve to another real file with that spelling.
            String::from_utf16(&data.cFileName[..end]).unwrap_or_default()
        } else {
            String::new()
        };
        let skip = name == "."
            || name == ".."
            || name.is_empty()
            || name.eq_ignore_ascii_case("desktop.ini")
            || name.eq_ignore_ascii_case("thumbs.db");
        if !skip {
            let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            let (display, ext) = display_name(&name, is_dir, hide_ext);
            let t = data.ftLastWriteTime;
            let mtime = ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
            let t = data.ftCreationTime;
            let created = ((t.dwHighDateTime as u64) << 32) | t.dwLowDateTime as u64;
            let size = ((data.nFileSizeHigh as u64) << 32) | data.nFileSizeLow as u64;
            let file_stamp = created ^ size.rotate_left(21) ^ (attrs as u64).rotate_left(42);
            out.push(Item { display, ext, is_dir, attrs, name, mtime, file_stamp });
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

/// Folders first, then Explorer's natural ("logical") order.
fn sort(items: &mut [Item]) {
    let mut keys = Vec::new();
    let mut order: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let start = keys.len();
            keys.extend(item.display.encode_utf16());
            keys.push(0);
            (index, start)
        })
        .collect();
    order.sort_unstable_by(|&(a, a_start), &(b, b_start)| {
        items[b]
            .is_dir
            .cmp(&items[a].is_dir)
            .then_with(|| {
                let r =
                    unsafe { StrCmpLogicalW(PCWSTR(keys.as_ptr().add(a_start)), PCWSTR(keys.as_ptr().add(b_start))) };
                r.cmp(&0)
            })
            .then_with(|| a.cmp(&b))
    });
    // Apply destination -> source permutation in place. Mark each traversed
    // index as settled so duplicate labels preserve enumeration order.
    for start in 0..items.len() {
        let mut current = start;
        while order[current].0 != start {
            let next = order[current].0;
            items.swap(current, next);
            order[current].0 = current;
            current = next;
        }
        order[current].0 = current;
    }
}

struct FolderRequest {
    token: u64,
    revision: u64,
    dir: String,
    show_hidden: bool,
    hide_ext: bool,
}

pub struct FolderReply {
    pub token: u64,
    pub revision: u64,
    pub result: Result<FolderSnapshot, u32>,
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
    closed: bool,
}

/// Enumerates off the UI thread. Each grid can have only one queued or ready
/// snapshot; a newer request invalidates any in-flight work for that grid.
pub struct FolderLoader(Arc<(Mutex<FolderQueue>, Condvar)>);

impl FolderLoader {
    pub fn new(notify: HWND, msg: u32) -> Self {
        let queue = Arc::new((Mutex::new(FolderQueue::default()), Condvar::new()));
        let worker_queue = Arc::clone(&queue);
        let hwnd = notify.0 as isize;
        std::thread::Builder::new()
            .name("folders".into())
            .stack_size(256 * 1024)
            .spawn(move || load_folders(worker_queue, hwnd, msg))
            .expect("spawn folder worker");
        Self(queue)
    }

    pub fn request(&self, token: u64, dir: String, show_hidden: bool, hide_ext: bool) -> u64 {
        let (lock, wake) = &*self.0;
        let mut queue = lock.lock().unwrap();
        queue.revision += 1;
        let revision = queue.revision;
        queue.live.insert(token, revision);
        queue.ready.retain(|reply| reply.token != token);
        if let Some(req) = queue.pending.iter_mut().find(|req| req.token == token) {
            *req = FolderRequest { token, revision, dir, show_hidden, hide_ext };
        } else {
            queue.pending.push_back(FolderRequest { token, revision, dir, show_hidden, hide_ext });
        }
        wake.notify_one();
        revision
    }

    pub fn cancel(&self, token: u64) {
        let mut queue = self.0.0.lock().unwrap();
        queue.live.remove(&token);
        queue.pending.retain(|req| req.token != token);
        queue.ready.retain(|reply| reply.token != token);
    }

    pub fn drain(&self) -> Vec<FolderReply> {
        std::mem::take(&mut self.0.0.lock().unwrap().ready)
    }
}

impl Drop for FolderLoader {
    fn drop(&mut self) {
        let (lock, wake) = &*self.0;
        lock.lock().unwrap().closed = true;
        wake.notify_one();
    }
}

fn load_folders(queue: Arc<(Mutex<FolderQueue>, Condvar)>, notify: isize, msg: u32) {
    let (lock, wake) = &*queue;
    loop {
        let req = {
            let mut queue = wake.wait_while(lock.lock().unwrap(), |q| q.pending.is_empty() && !q.closed).unwrap();
            if queue.closed {
                return;
            }
            queue.pending.pop_front().unwrap()
        };
        let result = list(&req.dir, req.show_hidden, req.hide_ext, || {
            let queue = lock.lock().unwrap();
            queue.closed || queue.live.get(&req.token) != Some(&req.revision)
        });
        let Some(result) = result else { continue };
        let result = result.map(|items| {
            let latest = items
                .iter()
                .enumerate()
                .filter(|(_, item)| item.mtime != 0)
                .max_by_key(|(_, item)| item.mtime)
                .map(|(i, _)| i);
            FolderSnapshot { items, latest }
        });
        let mut queue = lock.lock().unwrap();
        if queue.closed || queue.live.get(&req.token) != Some(&req.revision) {
            continue;
        }
        queue.live.remove(&req.token);
        let needs_wake = queue.ready.is_empty();
        queue.ready.push(FolderReply { token: req.token, revision: req.revision, result });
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

    fn sample(name: String, display: String, is_dir: bool) -> Item {
        Item { name, display, is_dir, attrs: 0, ext: String::new(), mtime: 0, file_stamp: 0 }
    }

    #[test]
    fn display_names() {
        assert_eq!(display_name("App.lnk", false, false).0, "App");
        assert_eq!(display_name("a.pdf", false, false).0, "a.pdf");
        assert_eq!(display_name("a.pdf", false, true).0, "a");
        assert_eq!(display_name(".gitignore", false, true).0, ".gitignore");
        assert_eq!(display_name("dir.v2", true, true).0, "dir.v2");
    }

    #[test]
    fn natural_order_folders_first() {
        let mk = |n: &str, d: bool| sample(n.into(), n.into(), d);
        let mut v = vec![mk("file10", false), mk("file2", false), mk("zdir", true)];
        sort(&mut v);
        let names: Vec<_> = v.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, ["zdir", "file2", "file10"]);
    }

    #[test]
    fn equal_display_names_preserve_order() {
        let mut items = vec![
            sample("a10.txt".into(), "a10".into(), false),
            sample("A2.jpg".into(), "A2".into(), false),
            sample("A2.txt".into(), "A2".into(), false),
            sample("dir".into(), "dir".into(), true),
        ];
        sort(&mut items);
        assert_eq!(items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["dir", "A2.jpg", "A2.txt", "a10.txt"]);
    }

    #[test]
    #[ignore = "Windows natural-sort before/after benchmark"]
    fn compare_natural_sort() {
        fn before(items: &mut [Item]) {
            let keys: Vec<Vec<u16>> = items.iter().map(|item| wide(&item.display)).collect();
            let mut order: Vec<_> = (0..items.len()).collect();
            order.sort_by(|&a, &b| {
                items[b].is_dir.cmp(&items[a].is_dir).then_with(|| {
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
                    sample(format!("{display}.txt"), display, i % 31 == 0)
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
