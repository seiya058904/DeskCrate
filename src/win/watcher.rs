//! Event-driven directory watching without extra threads.
//!
//! `ReadDirectoryChangesW` completes into an APC completion routine that runs
//! on the UI thread while the message loop waits alertably
//! (`MsgWaitForMultipleObjectsEx(MWMO_ALERTABLE)`). Idle = zero wake-ups.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use windows::Win32::Foundation::{CloseHandle, ERROR_NOTIFY_ENUM_DIR, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows::Win32::System::IO::{CancelIoEx, OVERLAPPED};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::HSTRING;

#[derive(Debug, Clone, Copy)]
pub struct Event {
    pub id: WatchId,
    pub token: u64,
    /// The watch died (directory removed / unreachable).
    pub gone: bool,
}

struct Watch {
    ov: OVERLAPPED,
    handle: HANDLE,
    buf: Vec<u32>,
    token: u64,
    file: Option<Box<[u8]>>,
    closing: bool,
}

thread_local! {
    static WATCHES: RefCell<HashMap<usize, Box<Watch>>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<usize> = const { Cell::new(1) };
    static EVENTS: RefCell<HashMap<WatchId, Event>> = RefCell::new(HashMap::new());
    static NOTIFY: Cell<(isize, u32)> = const { Cell::new((0, 0)) };
}

/// Window + message posted when events are queued.
pub fn set_notify(hwnd: HWND, msg: u32) {
    NOTIFY.with(|n| n.set((hwnd.0 as isize, msg)));
}

pub fn take_events() -> impl Iterator<Item = Event> {
    EVENTS.with(|e| std::mem::take(&mut *e.borrow_mut()).into_values())
}

fn push(ev: Event) {
    let first = EVENTS.with(|e| {
        let mut pending = e.borrow_mut();
        let first = pending.is_empty();
        pending.entry(ev.id).and_modify(|old| old.gone |= ev.gone).or_insert(ev);
        first
    });
    let (hwnd, msg) = NOTIFY.with(Cell::get);
    if first && hwnd != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(hwnd as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// Opaque watch id.
#[derive(Debug, PartialEq, Eq, Clone, Copy, Hash)]
pub struct WatchId(usize);

/// `file` filters the directory signal to an ASCII filename (config reload).
/// Folder consumers only need an invalidation, so they skip the records entirely.
pub fn watch(path: &str, token: u64, file: Option<&str>) -> Option<WatchId> {
    let handle = unsafe {
        CreateFileW(
            &HSTRING::from(path),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
        .ok()?
    };
    let id = NEXT_ID.with(|n| {
        let v = n.get();
        n.set(v + 1);
        v
    });
    let mut w = Box::new(Watch {
        ov: OVERLAPPED::default(),
        handle,
        buf: vec![0u32; 8192],
        token,
        file: file.map(|name| name.as_bytes().into()),
        closing: false,
    });
    w.ov.hEvent = HANDLE(id as *mut _);
    if !issue(&mut w) {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    WATCHES.with(|m| m.borrow_mut().insert(id, w));
    Some(WatchId(id))
}

/// Cancels the watch; resources are released in the completion routine.
pub fn unwatch(id: WatchId) {
    WATCHES.with(|m| {
        if let Some(w) = m.borrow_mut().get_mut(&id.0)
            && !w.closing
        {
            w.closing = true;
            unsafe {
                let _ = CancelIoEx(w.handle, Some(&w.ov));
                let _ = CloseHandle(w.handle);
            }
        }
    });
}

fn issue(w: &mut Watch) -> bool {
    const FILTER: FILE_NOTIFY_CHANGE = FILE_NOTIFY_CHANGE(
        FILE_NOTIFY_CHANGE_FILE_NAME.0
            | FILE_NOTIFY_CHANGE_DIR_NAME.0
            | FILE_NOTIFY_CHANGE_ATTRIBUTES.0
            | FILE_NOTIFY_CHANGE_SIZE.0
            | FILE_NOTIFY_CHANGE_LAST_WRITE.0,
    );
    let bytes = (w.buf.len() * 4) as u32;
    w.ov = OVERLAPPED { hEvent: w.ov.hEvent, ..Default::default() };
    unsafe {
        ReadDirectoryChangesW(
            w.handle,
            w.buf.as_mut_ptr() as *mut _,
            bytes,
            false,
            FILTER,
            None,
            Some(&mut w.ov),
            Some(completion),
        )
        .is_ok()
    }
}

unsafe extern "system" fn completion(err: u32, bytes: u32, ov: *mut OVERLAPPED) {
    let id = WatchId(unsafe { (*ov).hEvent.0 as usize });
    let event = WATCHES.with(|m| {
        let mut map = m.borrow_mut();
        let w = map.get_mut(&id.0)?;
        if w.closing {
            map.remove(&id.0);
            return None;
        }
        let overflow = err == ERROR_NOTIFY_ENUM_DIR.0 || bytes == 0;
        let hit = overflow || w.file.as_ref().is_none_or(|name| contains_name(&w.buf, bytes as usize, name));
        let gone = (err != 0 && err != ERROR_NOTIFY_ENUM_DIR.0) || !issue(w);
        let token = w.token;
        if gone && let Some(w) = map.remove(&id.0) {
            unsafe {
                let _ = CloseHandle(w.handle);
            }
        }
        (hit || gone).then_some(Event { id, token, gone })
    });
    if let Some(ev) = event {
        push(ev);
    }
}

fn contains_name(buf: &[u32], len: usize, name: &[u8]) -> bool {
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, len.min(buf.len() * 4)) };
    let mut off = 0usize;
    while off + 12 <= bytes.len() {
        let rd = |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]);
        let next = rd(off) as usize;
        let name_len = rd(off + 8) as usize;
        let start = off + 12;
        let Some(utf16) = bytes.get(start..start + name_len) else { return true };
        if name.len() * 2 == utf16.len()
            && utf16.as_chunks::<2>().0.iter().zip(name).all(|(&[lo, hi], c)| hi == 0 && lo.eq_ignore_ascii_case(c))
        {
            return true;
        }
        if next == 0 {
            return false;
        }
        if next < 12 || next > bytes.len() - off {
            return true;
        }
        off += next;
    }
    true
}
