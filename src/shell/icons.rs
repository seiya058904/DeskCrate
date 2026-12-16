//! Native shell icons with a bounded LRU cache.
//!
//! Extraction runs on one STA worker thread (slow shell extensions never block
//! the UI). The worker waits on its bounded queue when idle.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT};
use windows::Win32::Graphics::Direct2D::{D2D1_BITMAP_PROPERTIES, ID2D1Bitmap, ID2D1RenderTarget};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    GetDIBits, GetObjectW, HDC, HGDIOBJ,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize, IBindCtx,
};
use windows::Win32::UI::Shell::{
    IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF, SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::core::{HSTRING, Interface};

/// Inline lowercase extension key (zero heap allocation for common extensions).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum SmallExt {
    Inline { len: u8, bytes: [u8; 15] },
    Heap(Box<str>),
}

impl SmallExt {
    pub fn from_raw(raw: &str) -> Self {
        if raw.is_ascii() && raw.len() <= 15 {
            let mut bytes = [0u8; 15];
            for (dst, &b) in bytes.iter_mut().zip(raw.as_bytes()) {
                *dst = b.to_ascii_lowercase();
            }
            SmallExt::Inline { len: raw.len() as u8, bytes }
        } else {
            SmallExt::Heap(raw.to_lowercase().into_boxed_str())
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            SmallExt::Inline { len, bytes } => std::str::from_utf8(&bytes[..*len as usize]).unwrap_or(""),
            SmallExt::Heap(s) => s,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum IconKey {
    /// Shared by every file with this (lower-case) extension.
    Ext(SmallExt),
    /// Per-file icon (exe, lnk, custom folders…).
    Path(String, (u64, u64)),
    /// Plain folder.
    Folder,
    /// Per-file thumbnail (images, videos, documents with a thumbnail handler).
    Thumb(String, (u64, u64)),
}

const MAX_THUMB_TYPES: usize = 512;
const MAX_PENDING: usize = 128;
const MAX_ENTRIES: usize = 1024;
const FAILURE_RETRY: Duration = Duration::from_secs(5);

/// Media types upstream always previews (`IconHelper.IsMediaFile`).
const MEDIA: &[&str] = &[
    "jpg", "jpeg", "jfif", "png", "gif", "bmp", "webp", "heic", "heif", "avif", "tif", "tiff", "ico", "jxl", "dng",
    "mp4", "m4v", "mov", "mkv", "avi", "wmv", "webm", "mpg", "mpeg", "3gp",
];

thread_local! {
    static THUMB_EXT: RefCell<HashMap<SmallExt, bool>> = RefCell::new(HashMap::new());
}

/// `true` when files of `ext` (raw, any case) get a shell thumbnail: media, or
/// any type with a registered `IThumbnailProvider` (PDF, PSD, Office…).
pub fn has_thumbnail(ext: &str) -> bool {
    if ext.is_empty() {
        return false;
    }
    let key = SmallExt::from_raw(ext);
    if MEDIA.contains(&key.as_str()) {
        return true;
    }
    THUMB_EXT.with(|m| {
        if let Some(v) = m.borrow().get(&key) {
            return *v;
        }
        let v = thumbnail_handler_registered(key.as_str());
        let mut cache = m.borrow_mut();
        if cache.len() >= MAX_THUMB_TYPES {
            cache.clear();
        }
        cache.insert(key, v);
        v
    })
}

fn thumbnail_handler_registered(ext: &str) -> bool {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CLASSES_ROOT, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW, RegOpenKeyExW,
    };
    const IID: &str = r"ShellEx\{E357FCCD-A995-4576-B01F-234630154E96}";
    let exists = |sub: String| unsafe {
        let mut k = HKEY::default();
        let ok = RegOpenKeyExW(HKEY_CLASSES_ROOT, &HSTRING::from(sub), Some(0), KEY_READ, &mut k).is_ok();
        if ok {
            let _ = RegCloseKey(k);
        }
        ok
    };
    if exists(format!(r".{ext}\{IID}")) || exists(format!(r"SystemFileAssociations\.{ext}\{IID}")) {
        return true;
    }
    // Many apps (PDF viewers, Office, PSD handlers) register IThumbnailProvider under their ProgID.
    let mut buf = [0u16; 128];
    let mut size = (buf.len() * 2) as u32;
    let ok = unsafe {
        RegGetValueW(
            HKEY_CLASSES_ROOT,
            &HSTRING::from(format!(".{ext}")),
            None,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .is_ok()
    };
    if ok {
        let progid = crate::util::from_wide(&buf);
        if !progid.is_empty() && exists(format!(r"{progid}\{IID}")) {
            return true;
        }
    }
    false
}

struct Request {
    key: IconKey,
    px: u32,
    path: String,
    epoch: u64,
}

struct Reply {
    key: IconKey,
    px: u32,
    image: Option<(u32, u32, Vec<u8>)>,
}

enum Slot {
    Pending,
    Failed {
        at: Instant,
        used: u64,
    },
    /// Premultiplied pixels are the source of truth; the device bitmap is
    /// rebuilt whenever the (idle-released) render target is recreated.
    Ready {
        pixels: Vec<u8>,
        w: u32,
        h: u32,
        bmp: Option<(u64, ID2D1Bitmap)>,
        used: u64,
    },
}

#[derive(Default)]
struct Queue {
    requests: VecDeque<Request>,
    replies: Vec<Reply>,
    epoch: u64,
    closed: bool,
}

#[derive(Default)]
struct Stats {
    bitmap_hits: u64,
    pixel_hits: u64,
    pending_hits: u64,
    negative_hits: u64,
    misses: u64,
    ready: u64,
    failed: u64,
    evictions: u64,
    queue_drops: u64,
}

pub struct IconCache {
    map: HashMap<(IconKey, u32), Slot>,
    bytes: usize,
    budget: usize,
    clock: u64,
    queue: Arc<(Mutex<Queue>, Condvar)>,
    stats: Stats,
}

impl IconCache {
    /// Starts the worker. `notify` receives `msg` whenever replies are ready.
    pub fn new(notify: HWND, msg: u32, budget_bytes: usize) -> Self {
        let queue = Arc::new((Mutex::new(Queue::default()), Condvar::new()));
        let worker_queue = Arc::clone(&queue);
        let notify = notify.0 as isize;
        std::thread::Builder::new()
            .name("icons".into())
            .stack_size(256 * 1024)
            .spawn(move || worker(worker_queue, notify, msg))
            .expect("spawn icon worker");
        IconCache { map: HashMap::new(), bytes: 0, budget: budget_bytes, clock: 0, queue, stats: Stats::default() }
    }

    /// Returns the bitmap if cached; otherwise queues extraction and returns `None`.
    pub fn get(
        &mut self,
        key: IconKey,
        px: u32,
        sample_path: impl FnOnce() -> String,
        rt: &ID2D1RenderTarget,
        generation: u64,
    ) -> Option<ID2D1Bitmap> {
        self.clock += 1;
        let k = (key, px);
        match self.map.get_mut(&k) {
            Some(Slot::Ready { pixels, w, h, bmp, used }) => {
                *used = self.clock;
                return match bmp {
                    Some((g, b)) if *g == generation => {
                        self.stats.bitmap_hits += 1;
                        Some(b.clone())
                    }
                    _ => {
                        self.stats.pixel_hits += 1;
                        let b = create_bitmap(rt, *w, *h, pixels)?;
                        *bmp = Some((generation, b.clone()));
                        Some(b)
                    }
                };
            }
            Some(Slot::Pending) => {
                self.stats.pending_hits += 1;
                return None;
            }
            Some(Slot::Failed { at, used }) if at.elapsed() < FAILURE_RETRY => {
                *used = self.clock;
                self.stats.negative_hits += 1;
                return None;
            }
            _ => {}
        }
        let path = sample_path();
        self.stats.misses += 1;
        let (lock, wake) = &*self.queue;
        let mut q = lock.lock().unwrap();
        if q.requests.len() == MAX_PENDING
            && let Some(stale) = q.requests.pop_front()
        {
            self.map.remove(&(stale.key, stale.px));
            self.stats.queue_drops += 1;
        }
        let epoch = q.epoch;
        q.requests.push_back(Request { key: k.0.clone(), px, path, epoch });
        self.map.insert(k, Slot::Pending);
        wake.notify_one();
        None
    }

    /// Stores finished extractions. Returns `true` if any arrived.
    pub fn drain(&mut self) -> bool {
        let replies = std::mem::take(&mut self.queue.0.lock().unwrap().replies);
        let any = !replies.is_empty();
        for reply in replies {
            let k = (reply.key, reply.px);
            let slot = match reply.image {
                Some((w, h, pixels)) => {
                    self.stats.ready += 1;
                    self.bytes += pixels.len();
                    Slot::Ready { pixels, w, h, bmp: None, used: self.clock }
                }
                None => {
                    self.stats.failed += 1;
                    Slot::Failed { at: Instant::now(), used: self.clock }
                }
            };
            if let Some(Slot::Ready { pixels, .. }) = self.map.insert(k, slot) {
                self.bytes -= pixels.len();
            }
        }
        if self.bytes > self.budget || self.map.len() > MAX_ENTRIES {
            self.evict();
        }
        any
    }

    /// Releases device bitmaps (pixels stay cached).
    pub fn drop_bitmaps(&mut self) {
        for s in self.map.values_mut() {
            if let Slot::Ready { bmp, .. } = s {
                *bmp = None;
            }
        }
    }

    fn evict(&mut self) {
        let target = if self.bytes > self.budget { self.budget * 3 / 4 } else { self.budget };
        let mut ready: Vec<(u64, (IconKey, u32))> = self
            .map
            .iter()
            .filter_map(|(k, s)| match s {
                Slot::Ready { used, .. } | Slot::Failed { used, .. } => Some((*used, k.clone())),
                _ => None,
            })
            .collect();
        ready.sort_by_key(|(u, _)| *u);
        for (_, k) in ready {
            if self.bytes <= target && self.map.len() <= MAX_ENTRIES {
                break;
            }
            if let Some(Slot::Ready { pixels, .. }) = self.map.remove(&k) {
                self.bytes -= pixels.len();
            }
            self.stats.evictions += 1;
        }
    }

    /// Drops every cached bitmap (e.g. on DPI/theme change, collapse, or idle trim).
    pub fn clear(&mut self) {
        let mut q = self.queue.0.lock().unwrap();
        q.epoch += 1;
        q.requests.clear();
        q.replies.clear();
        self.map.clear();
        self.bytes = 0;
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn log_stats(&self) {
        let s = &self.stats;
        crate::log!(
            "icons bitmap={} pixels={} pending={} negative={} misses={} ready={} failed={} evictions={} queue_drops={}",
            s.bitmap_hits,
            s.pixel_hits,
            s.pending_hits,
            s.negative_hits,
            s.misses,
            s.ready,
            s.failed,
            s.evictions,
            s.queue_drops,
        );
    }
}

impl Drop for IconCache {
    fn drop(&mut self) {
        let (lock, wake) = &*self.queue;
        lock.lock().unwrap().closed = true;
        wake.notify_one();
    }
}

fn create_bitmap(rt: &ID2D1RenderTarget, w: u32, h: u32, px: &[u8]) -> Option<ID2D1Bitmap> {
    let props = D2D1_BITMAP_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
    };
    unsafe { rt.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(px.as_ptr() as *const _), w * 4, &props).ok() }
}

fn worker(queue: Arc<(Mutex<Queue>, Condvar)>, notify: isize, msg: u32) {
    let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok() };
    let dc = unsafe { CreateCompatibleDC(None) };
    let (lock, wake) = &*queue;
    loop {
        let req = {
            let mut q = wake.wait_while(lock.lock().unwrap(), |q| q.requests.is_empty() && !q.closed).unwrap();
            if q.closed {
                break;
            }
            // Prioritize the most recently requested (currently visible) tiles first.
            q.requests.pop_back().unwrap()
        };
        let image = if com && !dc.is_invalid() {
            extract(dc, &req.path, req.px, matches!(req.key, IconKey::Thumb(..)))
        } else {
            None
        };
        let mut q = lock.lock().unwrap();
        if req.epoch != q.epoch || q.closed {
            continue;
        }
        let needs_wake = q.replies.is_empty();
        q.replies.push(Reply { key: req.key, px: req.px, image });
        if needs_wake {
            unsafe {
                let _ = PostMessageW(Some(HWND(notify as *mut _)), msg, WPARAM(0), LPARAM(0));
            }
        }
    }
    unsafe {
        if !dc.is_invalid() {
            let _ = DeleteDC(dc);
        }
        if com {
            CoUninitialize();
        }
    }
}

/// Extracts the icon of `path` at `px` pixels as premultiplied, top-down BGRA.
fn extract(dc: HDC, path: &str, px: u32, thumbnail: bool) -> Option<(u32, u32, Vec<u8>)> {
    unsafe {
        let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None::<&IBindCtx>).ok()?;
        let factory: IShellItemImageFactory = item.cast().ok()?;
        let size = SIZE { cx: px as i32, cy: px as i32 };
        let get = |flags: SIIGBF| factory.GetImage(size, flags).ok();
        let preview = thumbnail.then(|| get(SIIGBF_RESIZETOFIT)).flatten();
        let hbm = preview.or_else(|| get(SIIGBF_ICONONLY))?;
        let mut bm = BITMAP::default();
        let got = GetObjectW(HGDIOBJ(hbm.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _));
        let result = (|| {
            if got == 0 || bm.bmWidth <= 0 || bm.bmHeight == 0 {
                return None;
            }
            let (w, h) = (bm.bmWidth as u32, bm.bmHeight.unsigned_abs());
            let max_dimension = px.max(128).saturating_mul(2);
            if w > max_dimension || h > max_dimension {
                return None;
            }
            let len = w.checked_mul(h)?.checked_mul(4)? as usize;
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut buf = vec![0u8; len];
            let lines = GetDIBits(dc, hbm, 0, h, Some(buf.as_mut_ptr() as *mut _), &mut bmi, DIB_RGB_COLORS);
            if lines != h as i32 {
                return None;
            }
            fix_alpha(&mut buf);
            Some((w, h, buf))
        })();
        let _ = DeleteObject(HGDIOBJ(hbm.0));
        result
    }
}

/// Shell bitmaps come either without alpha (all zero), with straight alpha, or
/// already premultiplied. Normalise to premultiplied.
pub fn fix_alpha(bgra: &mut [u8]) {
    let mut any_alpha = false;
    let mut straight = false;
    for p in bgra.as_chunks::<4>().0 {
        if p[3] != 0 {
            any_alpha = true;
        }
        if p[0] > p[3] || p[1] > p[3] || p[2] > p[3] {
            straight = true;
        }
    }
    if !any_alpha {
        for p in bgra.as_chunks_mut::<4>().0 {
            p[3] = 255;
        }
    } else if straight {
        for p in bgra.as_chunks_mut::<4>().0 {
            let a = p[3] as u32;
            for c in &mut p[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fix_alpha;

    #[test]
    fn alpha_normalisation() {
        let mut opaque = vec![10, 20, 30, 0, 40, 50, 60, 0];
        fix_alpha(&mut opaque);
        assert_eq!(opaque[3], 255);
        let mut straight = vec![200, 200, 200, 128];
        fix_alpha(&mut straight);
        assert_eq!(straight, vec![100, 100, 100, 128]);
        let mut pre = vec![100, 100, 100, 128];
        fix_alpha(&mut pre);
        assert_eq!(pre, vec![100, 100, 100, 128]);
    }
}
