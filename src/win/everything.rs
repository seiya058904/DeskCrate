//! Everything (voidtools) IPC client — `WM_COPYDATA` + `EVERYTHING_IPC_QUERY2W`.
//! Nothing is bundled; when Everything is not running, searches stay local.
//! Replies arrive asynchronously as `WM_COPYDATA` on our host window.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, FindWindowW, GetWindowThreadProcessId, MSGFLT_ALLOW, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, WM_COPYDATA,
};
use windows::core::w;

const COPYDATA_QUERY2W: usize = 18;
const REQUEST_FILE_NAME: u32 = 0x1;
const REQUEST_PATH: u32 = 0x2;
const REQUEST_FIELDS: u32 = REQUEST_FILE_NAME | REQUEST_PATH;
const SORT_DATE_MODIFIED_DESC: u32 = 14;
const ITEM_FOLDER: u32 = 0x1;
const ITEM_DRIVE: u32 = 0x2;

/// Tag in `COPYDATASTRUCT::dwData` identifying our replies.
pub const REPLY_TAG: usize = 0xE700_0000;
pub const REPLY_TAG_MASK: usize = 0xFF00_0000;
pub const MAX_REPLY_BYTES: usize = 8 * 1024 * 1024;
const REVISION_MASK: u32 = 0x00FF_FFFF;
const SEND_TIMEOUT_MS: u32 = 1500;

struct Request {
    token: u64,
    revision: u32,
    text: String,
    max: u32,
}

#[derive(Clone, Copy)]
struct InFlight {
    token: u64,
    revision: u32,
    max: u32,
    process: u32,
}

#[derive(Default)]
struct Queue {
    revision: u32,
    pending: VecDeque<Request>,
    active: Option<InFlight>,
    started: bool,
    closed: bool,
}

pub struct SearchWorker {
    host: isize,
    queue: Arc<(Mutex<Queue>, Condvar)>,
}

pub struct SearchReply {
    pub token: u64,
    pub revision: u32,
    pub total: u32,
    pub hits: Vec<Hit>,
}

impl SearchWorker {
    pub fn new(host: HWND) -> Self {
        Self { host: host.0 as isize, queue: Arc::new((Mutex::new(Queue::default()), Condvar::new())) }
    }

    pub fn search(&self, token: u64, text: String, max: u32) -> u32 {
        let (lock, wake) = &*self.queue;
        let mut q = lock.lock().unwrap();
        q.revision = q.revision % REVISION_MASK + 1;
        let revision = q.revision;
        if let Some(req) = q.pending.iter_mut().find(|req| req.token == token) {
            *req = Request { token, revision, text, max };
        } else {
            q.pending.push_back(Request { token, revision, text, max });
        }
        if q.active.is_some_and(|a| a.token == token) {
            q.active = None;
        }
        if !q.started {
            let host = self.host;
            let state = Arc::clone(&self.queue);
            q.started = std::thread::Builder::new()
                .name("everything".into())
                .stack_size(256 * 1024)
                .spawn(move || send_queries(state, host))
                .is_ok();
            if !q.started {
                q.pending.clear();
            }
        }
        wake.notify_one();
        revision
    }

    pub fn cancel(&self, token: u64) {
        let (lock, wake) = &*self.queue;
        let mut q = lock.lock().unwrap();
        q.pending.retain(|req| req.token != token);
        if q.active.is_some_and(|a| a.token == token) {
            q.active = None;
            wake.notify_one();
        }
    }

    pub fn take_reply(&self, sender: HWND, tag: usize, b: &[u8]) -> Option<SearchReply> {
        if tag & !((REPLY_TAG_MASK as u32 | REVISION_MASK) as usize) != 0
            || tag & REPLY_TAG_MASK != REPLY_TAG
            || b.len() > MAX_REPLY_BYTES
        {
            return None;
        }
        let revision = tag as u32 & REVISION_MASK;
        let (lock, wake) = &*self.queue;
        let flight = lock.lock().unwrap().active.filter(|a| a.revision == revision && a.process != 0)?;
        // The SDK does not require a sender HWND. Check its process when supplied.
        if !sender.is_invalid() {
            let mut process = 0;
            unsafe { GetWindowThreadProcessId(sender, Some(&mut process)) };
            if process != flight.process {
                return None;
            }
        }
        let (total, hits) = parse_reply(b, flight.max)?;
        let mut q = lock.lock().unwrap();
        if q.active.is_none_or(|a| a.revision != revision) {
            return None;
        }
        q.active = None;
        wake.notify_one();
        Some(SearchReply { token: flight.token, revision, total, hits })
    }
}

impl Drop for SearchWorker {
    fn drop(&mut self) {
        let (lock, wake) = &*self.queue;
        lock.lock().unwrap().closed = true;
        wake.notify_one();
    }
}

fn send_queries(queue: Arc<(Mutex<Queue>, Condvar)>, host: isize) {
    let (lock, wake) = &*queue;
    loop {
        let mut q = wake.wait_while(lock.lock().unwrap(), |q| q.pending.is_empty() && !q.closed).unwrap();
        if q.closed {
            return;
        }
        let req = q.pending.pop_front().unwrap();
        q.active = Some(InFlight { token: req.token, revision: req.revision, max: req.max, process: 0 });
        drop(q);

        let server = ipc_window();
        let mut process = 0;
        if let Some(server) = server {
            unsafe { GetWindowThreadProcessId(server, Some(&mut process)) };
        }
        let mut q = lock.lock().unwrap();
        let Some(flight) = q.active.as_mut() else { continue };
        let Some(server) = server.filter(|_| process != 0) else {
            q.active = None;
            continue;
        };
        flight.process = process;
        drop(q);

        let tag = REPLY_TAG as u32 | req.revision;
        let sent = query(server, HWND(host as *mut _), tag, &req.text, req.max);
        let mut q = lock.lock().unwrap();
        if sent {
            // Everything permits one outstanding request per reply HWND.
            q = wake
                .wait_timeout_while(q, Duration::from_millis(u64::from(SEND_TIMEOUT_MS)), |q| {
                    !q.closed && q.active.is_some_and(|a| a.revision == req.revision)
                })
                .unwrap()
                .0;
        }
        q.active = None;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub name: String,
    pub dir: String,
    pub is_dir: bool,
}

impl Hit {
    pub fn full_path(&self) -> String {
        crate::shell::join(&self.dir, &self.name)
    }
}

/// Everything's IPC window (1.4, then 1.5 alpha instance name).
fn ipc_window() -> Option<HWND> {
    for class in [w!("EVERYTHING_TASKBAR_NOTIFICATION"), w!("EVERYTHING_TASKBAR_NOTIFICATION_(1.5a)")] {
        if let Ok(h) = unsafe { FindWindowW(class, None) }
            && !h.is_invalid()
        {
            return Some(h);
        }
    }
    None
}

/// Lets an elevated/unelevated Everything deliver replies to `reply`.
pub fn allow_replies(reply: HWND) {
    unsafe {
        let _ = ChangeWindowMessageFilterEx(reply, WM_COPYDATA, MSGFLT_ALLOW, None);
    }
}

fn encode_query(reply: HWND, tag: u32, text: &str, max: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(28 + (text.len() + 1) * 2);
    for d in [reply.0 as usize as u32, tag, 0, 0, max, REQUEST_FIELDS, SORT_DATE_MODIFIED_DESC] {
        v.extend_from_slice(&d.to_le_bytes());
    }
    for u in text.encode_utf16().chain(std::iter::once(0)) {
        v.extend_from_slice(&u.to_le_bytes());
    }
    v
}

/// Sends a query; the reply arrives later (or re-entrantly) as WM_COPYDATA.
fn query(everything: HWND, reply: HWND, tag: u32, text: &str, max: u32) -> bool {
    let packet = encode_query(reply, tag, text, max);
    let cds =
        COPYDATASTRUCT { dwData: COPYDATA_QUERY2W, cbData: packet.len() as u32, lpData: packet.as_ptr() as *mut _ };
    let mut result = 0usize;
    unsafe {
        SendMessageTimeoutW(
            everything,
            WM_COPYDATA,
            WPARAM(reply.0 as usize),
            LPARAM(&cds as *const _ as isize),
            SMTO_ABORTIFHUNG,
            SEND_TIMEOUT_MS,
            Some(&mut result),
        )
        .0 != 0
            && result != 0
    }
}

fn rd32(b: &[u8], o: usize) -> Option<u32> {
    b.get(o..o + 4).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_str(b: &[u8], cursor: &mut usize) -> Option<String> {
    let len = rd32(b, *cursor)? as usize;
    if len > 32_768 {
        return None;
    }
    let start = *cursor + 4;
    let end = start + len * 2;
    let bytes = b.get(start..end)?;
    if b.get(end..end + 2)? != [0, 0] {
        return None;
    }
    *cursor = end + 2;
    let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    if units.contains(&0) {
        return None;
    }
    String::from_utf16(&units).ok()
}

/// Parses an `EVERYTHING_IPC_LIST2` reply: (total matches, hits).
fn parse_reply(b: &[u8], max: u32) -> Option<(u32, Vec<Hit>)> {
    let total = rd32(b, 0)?;
    let n = rd32(b, 4)?;
    let flags = rd32(b, 12)?;
    let n_items = n as usize;
    let data_start = 20 + n_items * 8;
    if n > max || n > total || data_start > b.len() || flags != REQUEST_FIELDS {
        return None;
    }
    let mut hits = Vec::with_capacity(n_items);
    for i in 0..n_items {
        let item_flags = rd32(b, 20 + i * 8)?;
        let mut cur = rd32(b, 24 + i * 8)? as usize;
        if cur < data_start {
            return None;
        }
        let name = read_str(b, &mut cur)?;
        let dir = read_str(b, &mut cur)?;
        hits.push(Hit { name, dir, is_dir: item_flags & (ITEM_FOLDER | ITEM_DRIVE) != 0 });
    }
    Some((total, hits))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_str(v: &mut Vec<u8>, s: &str) {
        let u: Vec<u16> = s.encode_utf16().collect();
        v.extend_from_slice(&(u.len() as u32).to_le_bytes());
        for x in u.iter().chain(std::iter::once(&0)) {
            v.extend_from_slice(&x.to_le_bytes());
        }
    }

    #[test]
    fn parses_list2() {
        // Header (20) + 2 item headers (16) + data.
        let mut data = Vec::new();
        let off0 = 36u32;
        push_str(&mut data, "报告.docx");
        push_str(&mut data, "D:\\文档");
        let off1 = off0 + data.len() as u32;
        push_str(&mut data, "照片");
        push_str(&mut data, "E:\\");
        let mut b = Vec::new();
        for d in [57u32, 2, 0, REQUEST_FILE_NAME | REQUEST_PATH, 14, 0, off0, ITEM_FOLDER, off1] {
            b.extend_from_slice(&d.to_le_bytes());
        }
        b.extend_from_slice(&data);
        let (total, hits) = parse_reply(&b, 2).unwrap();
        assert_eq!(total, 57);
        assert_eq!(hits[0], Hit { name: "报告.docx".into(), dir: "D:\\文档".into(), is_dir: false });
        assert!(hits[1].is_dir);
        assert_eq!(hits[1].full_path(), "E:\\照片");
        // Truncated buffers are rejected, never read out of bounds.
        assert!(parse_reply(&b[..b.len() - 3], 2).is_none());
        assert!(parse_reply(&b, 1).is_none());
        b[24..28].copy_from_slice(&12u32.to_le_bytes());
        assert!(parse_reply(&b, 2).is_none());
    }

    #[test]
    fn encodes_query_header() {
        let q = encode_query(HWND(0x1234 as *mut _), 7, "ab", 30);
        assert_eq!(q.len(), 28 + 6);
        assert_eq!(rd32(&q, 0), Some(0x1234));
        assert_eq!(rd32(&q, 4), Some(7));
        assert_eq!(rd32(&q, 16), Some(30));
    }
}
