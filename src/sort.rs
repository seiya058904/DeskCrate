//! Minimal rule-based auto filing.
//!
//! Safety rules: only *moves* (never deletes), never overwrites (unique names),
//! skips partial downloads / hidden / system files / recently changed files,
//! every executed batch is journaled and can be undone.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{collections::HashSet, os::windows::fs::MetadataExt};

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub name: String,
    /// Lower-case, without dots. Empty = any.
    pub extensions: Vec<String>,
    /// Case-insensitive substrings of the file name. Empty = any.
    pub keywords: Vec<String>,
    /// Only files untouched for at least this many days. 0 = any age.
    pub idle_days: u32,
    pub target: String,
}

impl Rule {
    /// A rule must constrain *something*, otherwise it would file everything.
    pub fn is_meaningful(&self) -> bool {
        !self.target.trim().is_empty()
            && (!self.extensions.is_empty() || !self.keywords.is_empty() || self.idle_days > 0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortCfg {
    pub enabled: bool,
    pub dry_run: bool,
    pub watch: Vec<String>,
    pub settle_seconds: u32,
    pub include_folders: bool,
    pub rules: Vec<Rule>,
}

impl Default for SortCfg {
    fn default() -> Self {
        SortCfg {
            enabled: false,
            dry_run: true,
            watch: Vec::new(),
            settle_seconds: 10,
            include_folders: false,
            rules: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub name: String,
    pub is_dir: bool,
    /// Last write time, Unix seconds.
    pub modified: u64,
    pub hidden_or_system: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Move {
    pub rule: String,
    pub from: PathBuf,
    pub to: PathBuf,
    source: Option<SourceVersion>,
}

#[derive(Clone, Debug, PartialEq)]
struct SourceVersion {
    attributes: u32,
    created: u64,
    modified: u64,
    len: u64,
}

impl From<&std::fs::Metadata> for SourceVersion {
    fn from(meta: &std::fs::Metadata) -> Self {
        Self {
            attributes: meta.file_attributes(),
            created: meta.creation_time(),
            modified: meta.last_write_time(),
            len: meta.file_size(),
        }
    }
}

#[derive(Default, Debug)]
pub struct Report {
    pub moved: Vec<Move>,
    pub skipped: Vec<(PathBuf, String)>,
}

pub fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

const PARTIAL: &[&str] =
    &["crdownload", "part", "partial", "download", "tmp", "temp", "opdownload", "!ut", "aria2", "xltd", "td", "bc!"];

/// In-progress downloads, Office lock files and temp files are never touched.
fn is_transient(name: &str) -> bool {
    if name.starts_with("~$")
        || name.starts_with(".~")
        || name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case("thumbs.db")
    {
        return true;
    }
    name.rsplit_once('.').is_some_and(|(_, ext)| PARTIAL.iter().any(|p| p.eq_ignore_ascii_case(ext)))
}

fn ext_of(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => ext.to_lowercase(),
        _ => String::new(),
    }
}

/// First matching rule for a candidate (all given criteria must hold).
#[cfg(test)]
pub fn rule_for<'a>(c: &Candidate, cfg: &'a SortCfg, now: u64, settle: u64) -> Option<&'a Rule> {
    if c.hidden_or_system || is_transient(&c.name) || (c.is_dir && !cfg.include_folders) {
        return None;
    }
    // Still being written / just arrived.
    if now.saturating_sub(c.modified) < settle {
        return None;
    }
    let ext = ext_of(&c.name);
    let lower = c.name.to_lowercase();
    cfg.rules.iter().filter(|r| r.is_meaningful()).find(|r| {
        (r.extensions.is_empty() || (!c.is_dir && r.extensions.contains(&ext)))
            && (r.keywords.is_empty() || r.keywords.iter().any(|k| lower.contains(&k.to_lowercase())))
            && (r.idle_days == 0 || now.saturating_sub(c.modified) >= r.idle_days as u64 * 86_400)
    })
}

fn rule_matches(c: &Candidate, ext: &str, lower: &str, now: u64, rule: &Rule, lower_kw: &[String]) -> bool {
    (rule.extensions.is_empty() || (!c.is_dir && rule.extensions.iter().any(|e| e == ext)))
        && (lower_kw.is_empty() || lower_kw.iter().any(|k| lower.contains(k.as_str())))
        && (rule.idle_days == 0 || now.saturating_sub(c.modified) >= rule.idle_days as u64 * 86_400)
}

/// `name`, or `name (2).ext`, `name (3).ext`… — the first that does not exist.
#[cfg(test)]
pub fn unique_dest(dir: &Path, name: &str, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    unique_dest_for(dir, name, false, exists)
}

/// Like [`unique_dest`], but preserves dots inside directory names (`v1.2` -> `v1.2 (2)`).
pub fn unique_dest_for(dir: &Path, name: &str, is_dir: bool, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let first = dir.join(name);
    if !exists(&first) {
        return Some(first);
    }
    let (stem, ext) = if is_dir {
        (name, "")
    } else {
        match name.rsplit_once('.') {
            Some((s, _)) if !s.is_empty() => (s, &name[s.len()..]),
            _ => (name, ""),
        }
    };
    (2..1000).map(|n| dir.join(format!("{stem} ({n}){ext}"))).find(|p| !exists(p))
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().trim_end_matches('\\').to_lowercase()
}

/// Canonicalise the existing portion even when a rule will create its target.
fn normalize_dir(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    for parent in path.ancestors() {
        if let Ok(real) = std::fs::canonicalize(parent) {
            return real.join(path.strip_prefix(parent).unwrap());
        }
    }
    path
}

/// Builds the move plan for every watched folder (reads directories only).
pub fn plan(cfg: &SortCfg, expand: impl Fn(&str) -> String) -> Vec<Move> {
    let now = now_unix();
    let settle = cfg.settle_seconds as u64;
    let compiled: Vec<_> = cfg
        .rules
        .iter()
        .filter(|rule| rule.is_meaningful())
        .map(|rule| {
            let lower_kw: Vec<String> = rule.keywords.iter().map(|k| k.to_lowercase()).collect();
            let target = {
                let raw = PathBuf::from(expand(&rule.target));
                if raw.as_os_str().is_empty() {
                    None
                } else {
                    std::path::absolute(raw).ok().map(|abs| {
                        let key = path_key(&normalize_dir(&abs));
                        (abs, key)
                    })
                }
            };
            (rule, lower_kw, target)
        })
        .collect();
    let mut moves = Vec::new();
    let mut claimed: HashSet<String> = HashSet::new();
    let mut visited = HashSet::new();
    for w in &cfg.watch {
        let dir = PathBuf::from(expand(w));
        if dir.as_os_str().is_empty() {
            continue;
        }
        let Ok(dir) = std::path::absolute(dir) else { continue };
        let real_dir = normalize_dir(&dir);
        let dir_key = path_key(&real_dir);
        if !visited.insert(dir_key.clone()) {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let attrs = meta.file_attributes();
            // Junctions/symlinks can point back into the watched root or outside it.
            if attrs & 0x400 != 0 {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else { continue };
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(now);
            let c = Candidate { name, is_dir: meta.is_dir(), modified, hidden_or_system: attrs & 0x6 != 0 };
            if c.hidden_or_system
                || is_transient(&c.name)
                || (c.is_dir && !cfg.include_folders)
                || now.saturating_sub(c.modified) < settle
            {
                continue;
            }
            let ext = ext_of(&c.name);
            let lower = c.name.to_lowercase();
            let Some((rule, _, target)) =
                compiled.iter().find(|(rule, lower_kw, _)| rule_matches(&c, &ext, &lower, now, rule, lower_kw))
            else {
                continue;
            };
            let Some((target, target_key)) = target.as_ref() else { continue };
            if &dir_key == target_key
                || (c.is_dir && {
                    let from_key = path_key(&real_dir.join(&c.name));
                    &from_key == target_key
                        || target_key.strip_prefix(&from_key).is_some_and(|suffix| suffix.starts_with('\\'))
                })
            {
                continue;
            }
            let key = |p: &Path| format!("{target_key}\\{}", p.file_name().unwrap().to_string_lossy().to_lowercase());
            let dest = unique_dest_for(target, &c.name, c.is_dir, |p| claimed.contains(&key(p)) || p.exists());
            if let Some(to) = dest {
                claimed.insert(key(&to));
                moves.push(Move { rule: rule.name.clone(), from: entry.path(), to, source: Some((&meta).into()) });
            }
        }
    }
    moves
}

fn move_no_replace(from: &Path, to: &Path) -> Result<(), String> {
    use windows::Win32::Storage::FileSystem::{MOVEFILE_COPY_ALLOWED, MOVEFILE_WRITE_THROUGH, MoveFileExW};
    use windows::core::HSTRING;
    // No MOVEFILE_REPLACE_EXISTING: an existing destination makes this fail.
    unsafe {
        MoveFileExW(
            &HSTRING::from(from.as_os_str()),
            &HSTRING::from(to.as_os_str()),
            MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH,
        )
        .map_err(|e| e.message())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileId(u32, u64, u64);

impl FileId {
    fn read(path: &Path) -> windows::core::Result<Self> {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
            OPEN_EXISTING,
        };
        use windows::core::HSTRING;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        unsafe {
            let h = CreateFileW(
                &HSTRING::from(path.as_os_str()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_DELETE | FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )?;
            let result = GetFileInformationByHandle(h, &mut info);
            let _ = CloseHandle(h);
            result?;
        }
        let t = info.ftCreationTime;
        Ok(Self(
            info.dwVolumeSerialNumber,
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
            (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime),
        ))
    }

    fn parse(s: &str) -> Option<Self> {
        let (volume, rest) = s.split_once(':')?;
        let (index, created) = rest.split_once(':')?;
        Some(Self(volume.parse().ok()?, index.parse().ok()?, created.parse().ok()?))
    }
}

impl std::fmt::Display for FileId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}:{}", self.0, self.1, self.2)
    }
}

fn source_matches(m: &Move) -> bool {
    std::fs::symlink_metadata(&m.from).ok().as_ref().map(SourceVersion::from) == m.source && m.source.is_some()
}

/// Flushes intent records before changing paths. A completed same-volume
/// move remains identifiable if the process stops before its commit record.
pub fn execute(moves: &[Move], journal: &Path) -> Report {
    execute_with(moves, journal, move_no_replace)
}

fn execute_with(moves: &[Move], journal: &Path, move_file: impl Fn(&Path, &Path) -> Result<(), String>) -> Report {
    use std::fmt::Write as _;
    use std::io::Write as _;
    let mut report = Report::default();
    let mut work = Vec::new();
    for m in moves {
        if !source_matches(m) || m.to.exists() {
            report.skipped.push((m.from.clone(), "Source changed or target already exists".into()));
            continue;
        }
        match FileId::read(&m.from) {
            Ok(id) => work.push((m, id)),
            Err(e) => report.skipped.push((m.from.clone(), e.message())),
        }
    }
    if work.is_empty() {
        return report;
    }

    let open = || -> std::io::Result<std::fs::File> {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(journal)?;
        // The leading delimiter separates any torn commit row from a later batch.
        let mut rows = format!("\n#batch {} {}\n", now_unix(), work.len());
        for (m, id) in &work {
            let _ = writeln!(rows, "#intent {}\t{}\t{id}", m.from.display(), m.to.display());
        }
        f.write_all(rows.as_bytes())?;
        f.sync_data()?;
        Ok(f)
    };
    let mut log = match open() {
        Ok(f) => f,
        Err(e) => {
            crate::log!("filing journal {}: {e}", journal.display());
            report.skipped.extend(work.iter().map(|(m, _)| (m.from.clone(), e.to_string())));
            return report;
        }
    };
    let mut prepared = HashSet::new();
    for (index, (m, id)) in work.iter().enumerate() {
        if !source_matches(m) || FileId::read(&m.from).ok() != Some(*id) {
            report.skipped.push((m.from.clone(), "Source disappeared or changed since planning".into()));
            continue;
        }
        if m.to.exists() {
            report.skipped.push((m.from.clone(), "Target already exists".into()));
            continue;
        }
        if let Some(parent) = m.to.parent()
            && !prepared.contains(parent)
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            report.skipped.push((m.from.clone(), e.to_string()));
            continue;
        }
        if let Some(parent) = m.to.parent() {
            prepared.insert(parent);
        }
        match move_file(&m.from, &m.to) {
            Ok(()) => {
                // MoveFileEx can succeed after copying across volumes even if it could not remove the source.
                if FileId::read(&m.from).ok() == Some(*id) {
                    report.skipped.push((m.from.clone(), format!("Source remains; copy at {}", m.to.display())));
                    continue;
                }
                let recorded = FileId::read(&m.to).map_err(|e| e.message()).and_then(|new_id| {
                    // A same-volume rename preserves the file ID. A different one points to a replacement.
                    if new_id.0 == id.0 && new_id != *id {
                        return Err("Destination identity changed after moving".into());
                    }
                    let committed = log.write_all(format!("#commit {index} {new_id}\n").as_bytes());
                    if new_id.0 == id.0 { committed } else { committed.and_then(|()| log.sync_data()) }
                        .map_err(|e| e.to_string())
                });
                if let Err(err) = recorded {
                    // Never move a replacement back in the name of rollback.
                    let reason = if FileId::read(&m.to).ok() == Some(*id) {
                        match move_no_replace(&m.to, &m.from) {
                            Ok(()) => err,
                            Err(rollback) => format!("{err}; rollback from {} failed: {rollback}", m.to.display()),
                        }
                    } else {
                        format!("{err}; inspect intent for {}", m.to.display())
                    };
                    crate::log!("filing journal {}: {reason}", journal.display());
                    report.skipped.push((m.from.clone(), reason));
                    report.skipped.extend(
                        work[index + 1..].iter().map(|(m, _)| (m.from.clone(), "Journal commit failed".into())),
                    );
                    return report;
                }
                report.moved.push((*m).clone());
            }
            Err(e) => report.skipped.push((m.from.clone(), e)),
        }
    }
    if let Err(e) = log.write_all(b"#end\n").and_then(|()| log.sync_data()) {
        crate::log!("filing journal {}: {e}", journal.display());
        report.skipped.push((journal.to_owned(), e.to_string()));
    }
    report
}

#[derive(Clone, Copy)]
enum Proof {
    Legacy,
    Intent(FileId),
    Confirmed(FileId),
}

struct JournalMove {
    from: PathBuf,
    to: PathBuf,
    proof: Proof,
}

struct Batch {
    at: u64,
    closed: bool,
    moves: Vec<JournalMove>,
}

impl Batch {
    fn undoable(&self) -> usize {
        self.moves.iter().filter(|m| !matches!(m.proof, Proof::Intent(_))).count()
    }
}

fn parse_move(line: &str, id_required: bool) -> Option<JournalMove> {
    let (from, rest) = line.split_once('\t')?;
    let (to, proof) = if id_required {
        let (to, id) = rest.split_once('\t')?;
        (to, Proof::Intent(FileId::parse(id)?))
    } else {
        (rest, Proof::Legacy)
    };
    if from.is_empty() || to.is_empty() || to.contains('\t') {
        return None;
    }
    Some(JournalMove { from: PathBuf::from(from), to: PathBuf::from(to), proof })
}

/// Batches in the journal, oldest first: (unix time, moves).
fn read_journal(journal: &Path) -> Vec<Batch> {
    let Ok(text) = std::fs::read_to_string(journal) else { return Vec::new() };
    let mut out: Vec<Batch> = Vec::new();
    // An append interrupted before the newline has no effect.
    for line in text.split_inclusive('\n').filter_map(|line| line.strip_suffix('\n')) {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("#batch ") {
            let ts = rest.split_whitespace().next().and_then(|t| t.parse().ok()).unwrap_or(0);
            out.push(Batch { at: ts, closed: false, moves: Vec::new() });
        } else if let Some(last) = out.last_mut() {
            if let Some(rest) = line.strip_prefix("#intent ") {
                if let Some(m) = parse_move(rest, true) {
                    last.moves.push(m);
                }
            } else if let Some(rest) = line.strip_prefix("#moved ") {
                if let Some(mut m) = parse_move(rest, true)
                    && let Proof::Intent(id) = m.proof
                {
                    m.proof = Proof::Confirmed(id);
                    last.moves.push(m);
                }
            } else if let Some((index, id)) = line.strip_prefix("#commit ").and_then(|rest| rest.split_once(' ')) {
                if let (Ok(index), Some(id)) = (index.parse::<usize>(), FileId::parse(id))
                    && let Some(m) = last.moves.get_mut(index)
                    && matches!(m.proof, Proof::Intent(_))
                {
                    m.proof = Proof::Confirmed(id);
                }
            } else if line == "#end" {
                last.closed = true;
            } else if let Some(m) = parse_move(line, false) {
                last.moves.push(m);
            }
        }
    }
    for batch in &mut out {
        batch.moves.retain_mut(|m| {
            let Proof::Intent(id) = m.proof else { return true };
            if batch.closed || m.from.exists() {
                return false;
            }
            if FileId::read(&m.to).ok() == Some(id) {
                m.proof = Proof::Confirmed(id);
                true
            } else {
                // A cross-volume intent can need manual recovery. Preserve the
                // paths, but never offer it as an automatically undoable move.
                m.to.exists()
            }
        });
    }
    out.retain(|batch| !batch.moves.is_empty());
    out
}

fn write_journal(journal: &Path, batches: &[Batch], tmp: &Path, mut f: std::fs::File) -> std::io::Result<()> {
    use std::fmt::Write as _;
    use std::io::Write as _;
    let mut text = String::new();
    for batch in batches {
        let _ = writeln!(text, "#batch {} {}", batch.at, batch.moves.len());
        for m in &batch.moves {
            let (from, to) = (m.from.display(), m.to.display());
            let _ = match m.proof {
                Proof::Legacy => writeln!(text, "{from}\t{to}"),
                Proof::Intent(id) => writeln!(text, "#intent {from}\t{to}\t{id}"),
                Proof::Confirmed(id) => writeln!(text, "#moved {from}\t{to}\t{id}"),
            };
        }
    }
    let written = f.write_all(text.as_bytes()).and_then(|()| f.sync_data());
    drop(f);
    let result = written.and_then(|()| std::fs::rename(tmp, journal));
    if result.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    result
}

fn create_journal_tmp(journal: &Path) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    loop {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = journal.with_extension(format!("log.{}-{seq}.tmp", std::process::id()));
        match std::fs::OpenOptions::new().create_new(true).write(true).open(&tmp) {
            Ok(f) => return Ok((tmp, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
}

/// Moves the most recent batch back. Files whose original name is taken again
/// come back under a unique name; nothing is ever overwritten.
pub fn undo_last(journal: &Path) -> Report {
    let mut batches = read_journal(journal);
    let mut report = Report::default();
    let Some(index) = batches.iter().rposition(|b| b.undoable() != 0) else { return report };
    let staged = std::fs::OpenOptions::new().write(true).open(journal).and_then(|_| create_journal_tmp(journal));
    let (tmp, staged) = match staged {
        Ok(pair) => pair,
        Err(e) => {
            crate::log!("undo journal {}: {e}", journal.display());
            report.skipped.extend(batches[index].moves.iter().map(|m| (m.to.clone(), e.to_string())));
            return report;
        }
    };
    let mut remaining = Vec::new();
    for m in std::mem::take(&mut batches[index].moves).into_iter().rev() {
        let JournalMove { from, to, proof } = &m;
        if matches!(proof, Proof::Intent(_)) {
            remaining.push(m);
            continue;
        }
        if !to.exists() || matches!(proof, Proof::Confirmed(id) if FileId::read(to).ok() != Some(*id)) {
            report.skipped.push((to.clone(), "Archived file no longer matches the journal".into()));
            continue;
        }
        let dir = from.parent().map(Path::to_path_buf).unwrap_or_default();
        let name = from.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let Some(back) = unique_dest_for(&dir, &name, to.is_dir(), |p| p.exists()) else {
            report.skipped.push((to.clone(), "Could not find an available destination name".into()));
            remaining.push(m);
            continue;
        };
        let _ = std::fs::create_dir_all(&dir);
        match move_no_replace(to, &back) {
            Ok(()) if !to.exists() => {
                report.moved.push(Move { rule: String::new(), from: to.clone(), to: back, source: None })
            }
            Ok(()) => {
                report.skipped.push((to.clone(), format!("Archive remains; copy at {}", back.display())));
                remaining.push(m);
            }
            Err(e) => {
                report.skipped.push((to.clone(), e));
                remaining.push(m);
            }
        }
    }
    remaining.reverse();
    batches[index].moves = remaining;
    batches.retain(|b| !b.moves.is_empty());
    if let Err(e) = write_journal(journal, &batches, &tmp, staged) {
        crate::log!("undo journal {}: {e}", journal.display());
        report.skipped.push((journal.to_owned(), e.to_string()));
    }
    report
}

pub fn last_batch_len(journal: &Path) -> usize {
    read_journal(journal).iter().rev().map(Batch::undoable).find(|&len| len != 0).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(case: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("deskcrate-sort-{case}-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        path
    }

    fn fixture_moves(base: &Path) -> Vec<Move> {
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&dst).unwrap();
        std::fs::write(src.join("a.png"), b"original").unwrap();
        let mut c = cfg(vec![Rule { target: dst.to_string_lossy().into(), ..rule("img", &["png"], &[], 0) }]);
        c.watch = vec![src.to_string_lossy().into()];
        c.settle_seconds = 0;
        let moves = plan(&c, |s| s.to_owned());
        assert_eq!(moves.len(), 1);
        moves
    }

    fn cfg(rules: Vec<Rule>) -> SortCfg {
        SortCfg { rules, ..SortCfg::default() }
    }

    fn rule(name: &str, ext: &[&str], kw: &[&str], idle: u32) -> Rule {
        Rule {
            name: name.into(),
            extensions: ext.iter().map(|s| s.to_string()).collect(),
            keywords: kw.iter().map(|s| s.to_string()).collect(),
            idle_days: idle,
            target: "X:\\t".into(),
        }
    }

    fn file(name: &str, age_days: u64) -> Candidate {
        Candidate {
            name: name.into(),
            is_dir: false,
            modified: 1_000_000_000 - age_days * 86_400,
            hidden_or_system: false,
        }
    }

    #[test]
    fn matching_rules() {
        let c = cfg(vec![rule("img", &["png"], &[], 0), rule("inv", &[], &["发票"], 0), rule("old", &["zip"], &[], 7)]);
        let now = 1_000_000_000;
        assert_eq!(rule_for(&file("a.PNG", 1), &c, now, 10).map(|r| r.name.as_str()), Some("img"));
        assert_eq!(rule_for(&file("3月发票.pdf", 1), &c, now, 10).map(|r| r.name.as_str()), Some("inv"));
        assert!(rule_for(&file("x.zip", 3), &c, now, 10).is_none());
        assert_eq!(rule_for(&file("x.zip", 8), &c, now, 10).map(|r| r.name.as_str()), Some("old"));
        // Partial downloads, hidden files, fresh files and folders are skipped.
        assert!(rule_for(&file("a.png.crdownload", 1), &c, now, 10).is_none());
        assert!(rule_for(&file("~$报告.png", 1), &c, now, 10).is_none());
        let mut hidden = file("a.png", 1);
        hidden.hidden_or_system = true;
        assert!(rule_for(&hidden, &c, now, 10).is_none());
        let fresh = Candidate { modified: now - 2, ..file("a.png", 0) };
        assert!(rule_for(&fresh, &c, now, 10).is_none());
        let dir = Candidate { is_dir: true, ..file("pics", 30) };
        assert!(rule_for(&dir, &c, now, 10).is_none());
        // A rule without criteria never matches.
        assert!(!rule("all", &[], &[], 0).is_meaningful());
    }

    #[test]
    fn unique_names_never_collide() {
        let taken = ["C:\\d\\a.txt", "C:\\d\\a (2).txt", "C:\\d\\proj.v1"];
        let exists = |p: &Path| taken.iter().any(|t| Path::new(t) == p);
        assert_eq!(unique_dest(Path::new("C:\\d"), "a.txt", exists).unwrap(), PathBuf::from("C:\\d\\a (3).txt"));
        assert_eq!(unique_dest(Path::new("C:\\d"), "b", exists).unwrap(), PathBuf::from("C:\\d\\b"));
        assert_eq!(
            unique_dest_for(Path::new("C:\\d"), "proj.v1", true, exists).unwrap(),
            PathBuf::from("C:\\d\\proj.v1 (2)")
        );
    }

    #[test]
    fn execute_and_undo_roundtrip() {
        let base = folder("roundtrip");
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.png"), b"new").unwrap();
        std::fs::write(dst.join("a.png"), b"existing").unwrap();
        let journal = base.join("undo.log");
        let mut c = cfg(vec![Rule { target: dst.to_string_lossy().into(), ..rule("img", &["png"], &[], 0) }]);
        c.watch = vec![src.to_string_lossy().into()];
        c.settle_seconds = 0;
        let moves = plan(&c, |s| s.to_owned());
        assert_eq!(moves.len(), 1);
        assert_eq!(moves[0].to, dst.join("a (2).png"));
        let r = execute(&moves, &journal);
        assert_eq!(r.moved.len(), 1);
        // The pre-existing file was not overwritten.
        assert_eq!(std::fs::read(dst.join("a.png")).unwrap(), b"existing");
        assert_eq!(last_batch_len(&journal), 1);
        let u = undo_last(&journal);
        assert_eq!(u.moved.len(), 1);
        assert_eq!(std::fs::read(src.join("a.png")).unwrap(), b"new");
        assert_eq!(last_batch_len(&journal), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn unusable_journal_leaves_source_and_destination_unchanged() {
        let base = folder("journal-unusable");
        let moves = fixture_moves(&base);
        let report = execute(&moves, &base); // Directories cannot be opened as an append log.
        assert_eq!(report.skipped.len(), 1);
        assert!(report.moved.is_empty());
        assert_eq!(std::fs::read(&moves[0].from).unwrap(), b"original");
        assert!(!moves[0].to.exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn successful_copy_with_retained_source_is_not_a_filing_move() {
        let base = folder("copy-only");
        let moves = fixture_moves(&base);
        let m = &moves[0];
        let log = base.join("undo.log");
        let report =
            execute_with(&moves, &log, |from, to| std::fs::copy(from, to).map(|_| ()).map_err(|e| e.to_string()));
        assert!(report.moved.is_empty());
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(last_batch_len(&log), 0);
        assert_eq!(std::fs::read(&m.from).unwrap(), b"original");
        assert_eq!(std::fs::read(&m.to).unwrap(), b"original");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn replay_recovers_interrupted_same_volume_move() {
        let base = folder("interrupted");
        let moves = fixture_moves(&base);
        let m = &moves[0];
        let log = base.join("undo.log");
        let id = FileId::read(&m.from).unwrap();
        std::fs::write(
            &log,
            format!("#batch 1 1\n#intent {}\t{}\t{id}\n#commit 0 12:34", m.from.display(), m.to.display()),
        )
        .unwrap();
        assert_eq!(last_batch_len(&log), 0, "intent alone cannot move a file");
        std::fs::rename(&m.from, &m.to).unwrap();
        assert_eq!(last_batch_len(&log), 1);
        assert_eq!(undo_last(&log).moved.len(), 1);
        assert_eq!(std::fs::read(&m.from).unwrap(), b"original");
        assert_eq!(last_batch_len(&log), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn undo_does_not_move_a_replacement_or_require_new_format() {
        let base = folder("replacement");
        let moves = fixture_moves(&base);
        let m = &moves[0];
        let log = base.join("undo.log");
        assert_eq!(execute(&moves, &log).moved.len(), 1);
        let original = base.join("retained.png");
        std::fs::rename(&m.to, &original).unwrap();
        std::fs::write(&m.to, b"replacement").unwrap();
        let undo = undo_last(&log);
        assert!(undo.moved.is_empty());
        assert_eq!(undo.skipped.len(), 1);
        assert_eq!(std::fs::read(&m.to).unwrap(), b"replacement");
        assert_eq!(std::fs::read(&original).unwrap(), b"original");
        assert!(!m.from.exists());

        std::fs::write(&log, format!("#batch 1 1\n{}\t{}\n", m.from.display(), original.display())).unwrap();
        assert_eq!(undo_last(&log).moved.len(), 1);
        assert_eq!(std::fs::read(&m.from).unwrap(), b"original");
        let _ = std::fs::remove_dir_all(&base);
    }
}
