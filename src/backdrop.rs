//! What is really behind the dock. Each app window under the plate is captured live with Windows.Graphics.Capture,
//! one capture per window. A window capture never contains the dock, so there is no feedback loop and nothing is
//! hidden from screenshots. Frames land on a thread-pool thread, which only copies them into a GPU texture of our own
//! and pokes the dock. The strip under the plate is read back when the dock asks, and also when a window moves (a
//! moved window sends no new frame).
//!
//! All of that runs on a worker thread with a D3D device of its own; the UI thread only sends it the plate's region
//! and takes finished strips, it never waits on it. Twice the capture API blocked for good (3 and 4 Dec 2026:
//! Close(), then a capture start waiting on the device lock a stuck Close() held), and each time it froze the dock.
//! A worker stuck that long is logged to hang.log and replaced; the dock shows the plain wallpaper glass meanwhile.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};

use tiny_skia::{Pixmap, PixmapPaint, Transform};
use windows::core::{IInspectable, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::*;

/// Posted to the dock window: wParam 0 = a captured window drew a new frame, 1 = windows moved, opened or closed,
/// 2 = the capture worker finished new strips (Backdrop::take).
pub const WM_BACKDROP: u32 = WM_APP + 20;

const MAX_WINDOWS: usize = 8;
/// A worker busy this long is stuck in the capture API or the driver, not slow: a job takes a few ms.
const STUCK_MS: u64 = 3000;
/// Workers replaced per dock before live glass gives up for the run (a stuck one keeps its thread and device).
const MAX_RESTARTS: u32 = 3;
/// borderless window capture is missing (Windows 10): live backdrop off for the rest of the run
static NO_BORDERLESS: AtomicBool = AtomicBool::new(false);

/// COM pointers moved into the frame handler. D3D11 is made thread-safe below (SetMultithreadProtected).
struct Sendable<T>(T);
unsafe impl<T> Send for Sendable<T> {}
unsafe impl<T> Sync for Sendable<T> {}
impl<T> Sendable<T> {
    // a method call makes closures capture the whole wrapper, not its !Send field
    fn get(&self) -> &T {
        &self.0
    }
}

#[derive(Default)]
struct Latest {
    tex: Option<ID3D11Texture2D>,
    w: u32,
    h: u32,
    fresh: bool,
}

/// Session, pool and FrameArrived token of a capture being stopped.
type Teardown = Sendable<(GraphicsCaptureSession, Direct3D11CaptureFramePool, i64)>;

type Strip = (RECT, Arc<Pixmap>); // screen rect and pixels of the part of a window under the dock

struct Cap {
    live: Option<Teardown>,
    latest: Arc<Sendable<Mutex<Latest>>>,
    rect: RECT, // the window on screen when its crop was read
    crop: Option<Strip>,
    closer: Sender<Teardown>,
}

/// Close() waits on a lock inside GraphicsCapture.dll that a frame callback in flight can hold for good (hang.log,
/// 3 Dec 2026). Each worker stops its captures on a closer thread of its own, so a stuck Close() holds up neither
/// the worker's next job nor, once that worker is replaced, the next worker's.
fn spawn_closer(shared: Arc<Shared>) -> Sender<Teardown> {
    let (tx, rx) = channel::<Teardown>();
    let _ = std::thread::Builder::new().name("capture-close".into()).spawn(move || {
        shared.closer.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
        crate::hang::register("capture-close");
        let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
        for t in rx {
            let (session, pool, token) = &t.0;
            let _ = pool.RemoveFrameArrived(windows::Foundation::EventRegistrationToken { Value: *token });
            let _ = session.Close();
            let _ = pool.Close();
        }
    });
    tx
}

impl Drop for Cap {
    fn drop(&mut self) {
        if let Some(t) = self.live.take() {
            let _ = self.closer.send(t);
        }
    }
}

type Device = (ID3D11Device, ID3D11DeviceContext, IDirect3DDevice);

/// The capture workers' D3D device, never the UI thread's (gfx::d3d, which the GPU genie uses): a stuck Close()
/// holding its lock then stalls only capture. Dropped when a worker is replaced, so the next one starts on a fresh
/// device instead of the one that may still be locked.
static CAP_DEV: Mutex<Option<Sendable<Device>>> = Mutex::new(None);

fn capture_device() -> Option<Device> {
    let mut slot = CAP_DEV.lock().ok()?;
    if let Some(d) = slot.as_ref() {
        if unsafe { d.0 .0.GetDeviceRemovedReason() }.is_ok() {
            return Some(d.0.clone());
        }
    }
    let (dev, ctx) = crate::gfx::new_d3d()?;
    let rt: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dev.cast::<IDXGIDevice>().ok()?) }.ok()?.cast().ok()?;
    *slot = Some(Sendable((dev.clone(), ctx.clone(), rt.clone())));
    Some((dev, ctx, rt))
}

fn forget_capture_device() {
    if let Ok(mut slot) = CAP_DEV.lock() {
        *slot = None;
    }
}

/// Between a dock and its worker.
#[derive(Default)]
struct Shared {
    busy_since: AtomicU64, // ms (now_ms) when the running job began, 0 = idle
    worker: AtomicU32,     // thread ids, for hang.log
    closer: AtomicU32,
    out: Mutex<Option<Vec<Strip>>>, // strips the dock has not taken yet, bottom to top
}

fn now_ms() -> u64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1
}

enum Job {
    Update(RECT),
    Clear,
}

/// The worker's side: the captures and the device they live on.
struct Captures {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    rt: IDirect3DDevice,
    caps: HashMap<isize, Cap>,
    order: Vec<isize>, // top to bottom
    notify: isize,
    pending: Arc<AtomicBool>,
    staging: Option<(ID3D11Texture2D, u32, u32)>,
    region: RECT,
    closer: Sender<Teardown>,
}

fn spawn_worker(notify: isize, pending: Arc<AtomicBool>, shared: Arc<Shared>) -> Option<Sender<Job>> {
    let (tx, rx) = channel::<Job>();
    std::thread::Builder::new()
        .name("glass-capture".into())
        .spawn(move || {
            shared.worker.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
            crate::hang::register("glass-capture");
            let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
            let Some((dev, ctx, rt)) = capture_device() else { return };
            let closer = spawn_closer(shared.clone());
            let mut c = Captures {
                dev, ctx, rt, caps: HashMap::new(), order: Vec::new(), notify, pending, staging: None, region: RECT::default(), closer,
            };
            while let Ok(mut job) = rx.recv() {
                while let Ok(j) = rx.try_recv() {
                    job = j; // only the latest region matters
                }
                shared.busy_since.store(now_ms(), Ordering::Relaxed);
                let changed = match job {
                    Job::Update(r) => c.update(r),
                    Job::Clear => {
                        c.clear();
                        true
                    }
                };
                shared.busy_since.store(0, Ordering::Relaxed);
                if changed {
                    if let Ok(mut o) = shared.out.lock() {
                        *o = Some(c.strips());
                    }
                    unsafe {
                        let _ = PostMessageW(HWND(notify as *mut _), WM_BACKDROP, WPARAM(2), LPARAM(0));
                    }
                }
            }
        })
        .ok()?;
    Some(tx)
}

thread_local! {
    static NOTIFY: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static LAYOUT_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

unsafe extern "system" fn on_event(_: HWINEVENTHOOK, _: u32, h: HWND, obj: i32, _: i32, _: u32, _: u32) {
    if obj != 0 || h.0.is_null() || LAYOUT_PENDING.get() || GetAncestor(h, GA_ROOT) != h {
        return;
    }
    LAYOUT_PENDING.set(true);
    let _ = PostMessageW(HWND(NOTIFY.get() as *mut _), WM_BACKDROP, WPARAM(1), LPARAM(0));
}

fn rect_of(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe { DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32).ok()? };
    (r.right > r.left && r.bottom > r.top).then_some(r)
}

fn intersect(a: &RECT, b: &RECT) -> Option<RECT> {
    let r = RECT { left: a.left.max(b.left), top: a.top.max(b.top), right: a.right.min(b.right), bottom: a.bottom.min(b.bottom) };
    (r.right > r.left && r.bottom > r.top).then_some(r)
}

/// Visible, uncloaked app windows overlapping `region`, top to bottom, down to the first opaque one covering it all.
fn windows_under(region: &RECT) -> Vec<(isize, RECT)> {
    struct S {
        region: RECT,
        me: u32,
        out: Vec<(isize, RECT)>,
    }
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        let s = &mut *(l.0 as *mut S);
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return true.into();
        }
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid == s.me {
            return true.into();
        }
        let ex = GetWindowLongW(h, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TRANSPARENT.0 != 0 {
            return true.into(); // click-through overlays
        }
        if ex & WS_EX_LAYERED.0 != 0 {
            // a layered window faded all the way out (overlays, hidden tool windows) shows nothing
            let (mut alpha, mut flags) = (255u8, LAYERED_WINDOW_ATTRIBUTES_FLAGS(0));
            if GetLayeredWindowAttributes(h, None, Some(&mut alpha), Some(&mut flags)).is_ok() && flags.0 & LWA_ALPHA.0 != 0 && alpha == 0 {
                return true.into();
            }
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut _, 4);
        if cloaked != 0 {
            return true.into();
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(h, &mut cls) as usize;
        let cls = String::from_utf16_lossy(&cls[..n]);
        if matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return true.into();
        }
        let Some(r) = rect_of(h) else { return true.into() };
        if intersect(&r, &s.region).is_none() {
            return true.into();
        }
        s.out.push((h.0 as isize, r));
        let covers = r.left <= s.region.left && r.top <= s.region.top && r.right >= s.region.right && r.bottom >= s.region.bottom;
        (!(covers && ex & WS_EX_LAYERED.0 == 0) && s.out.len() < MAX_WINDOWS).into()
    }
    let mut s = S { region: *region, me: unsafe { GetCurrentProcessId() }, out: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut s as *mut S as isize));
    }
    s.out
}

impl Captures {
    fn clear(&mut self) {
        self.caps.clear();
        self.order.clear();
        self.region = RECT::default();
    }

    fn start(&self, h: isize) -> Option<Cap> {
        unsafe {
            let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().ok()?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(HWND(h as *mut _)).ok()?;
            let size = item.Size().ok()?;
            let fmt = DirectXPixelFormat::B8G8R8A8UIntNormalized;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&self.rt, fmt, 2, size).ok()?;
            let latest = Arc::new(Sendable(Mutex::new(Latest::default())));
            let (l2, dev, ctx, rt) = (latest.clone(), Sendable(self.dev.clone()), Sendable(self.ctx.clone()), Sendable(self.rt.clone()));
            let (pending, notify) = (self.pending.clone(), self.notify);
            let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
                let Some(pool) = pool.as_ref() else { return Ok(()) };
                let frame = pool.TryGetNextFrame()?;
                let size = frame.ContentSize()?;
                let src: ID3D11Texture2D = frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                src.GetDesc(&mut desc);
                let (w, h) = ((size.Width.max(1) as u32).min(desc.Width), (size.Height.max(1) as u32).min(desc.Height));
                {
                    let mut l = l2.get().lock().unwrap();
                    if l.tex.is_none() || (l.w, l.h) != (w, h) {
                        let d = D3D11_TEXTURE2D_DESC {
                            Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT, ..Default::default()
                        };
                        let mut t = None;
                        dev.get().CreateTexture2D(&d, None, Some(&mut t))?;
                        (l.tex, l.w, l.h) = (t, w, h);
                    }
                    if let Some(t) = &l.tex {
                        let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
                        ctx.get().CopySubresourceRegion(t, 0, 0, 0, 0, &src, 0, Some(&bx));
                    }
                    l.fresh = true;
                }
                drop(frame);
                if size.Width as u32 != desc.Width || size.Height as u32 != desc.Height {
                    pool.Recreate(rt.get(), DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, size)?;
                }
                if !pending.swap(true, Ordering::AcqRel) {
                    let _ = PostMessageW(HWND(notify as *mut _), WM_BACKDROP, WPARAM(0), LPARAM(0));
                }
                Ok(())
            });
            // Windows 10 has no borderless capture (IsBorderRequired is Windows 11 / 20348+): every captured window
            // would get a yellow frame. Skip live capture there; the dock keeps its wallpaper glass.
            if NO_BORDERLESS.load(Ordering::Relaxed) {
                return None;
            }
            let session = pool.CreateCaptureSession(&item).ok()?;
            if session.SetIsBorderRequired(false).is_err() {
                NO_BORDERLESS.store(true, Ordering::Relaxed);
                return None;
            }
            let _ = session.SetIsCursorCaptureEnabled(false);
            let token = pool.FrameArrived(&handler).ok()?.Value;
            // from here on a Cap exists, so every way out stops the capture on the closer thread
            let cap = Cap { live: Some(Sendable((session, pool, token))), latest, rect: RECT::default(), crop: None, closer: self.closer.clone() };
            cap.live.as_ref()?.0 .0.StartCapture().ok()?;
            Some(cap)
        }
    }

    /// Copy `r` (texture pixels) of `tex` to the CPU.
    fn read(&mut self, tex: &ID3D11Texture2D, r: RECT) -> Option<Pixmap> {
        let (w, h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
        let mut pm = Pixmap::new(w, h)?;
        unsafe {
            if self.staging.as_ref().map(|s| (s.1, s.2)) != Some((w, h)) {
                let d = D3D11_TEXTURE2D_DESC {
                    Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_STAGING,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, ..Default::default()
                };
                let mut t = None;
                self.dev.CreateTexture2D(&d, None, Some(&mut t)).ok()?;
                self.staging = Some((t?, w, h));
            }
            let st = &self.staging.as_ref()?.0;
            let bx = D3D11_BOX { left: r.left as u32, top: r.top as u32, front: 0, right: r.right as u32, bottom: r.bottom as u32, back: 1 };
            self.ctx.CopySubresourceRegion(st, 0, 0, 0, 0, tex, 0, Some(&bx));
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut m)).ok()?;
            let src = std::slice::from_raw_parts(m.pData as *const u8, m.RowPitch as usize * h as usize);
            let row = w as usize * 4;
            let dst = pm.data_mut();
            let (mut any_alpha, mut any_colour) = (false, false);
            for y in 0..h as usize {
                let s = &src[y * m.RowPitch as usize..][..row];
                dst[y * row..][..row].copy_from_slice(s);
                any_alpha |= s.chunks_exact(4).any(|p| p[3] != 0);
                any_colour |= s.iter().any(|&b| b != 0);
            }
            self.ctx.Unmap(st, 0);
            if !any_alpha && any_colour {
                // some windows hand over no alpha at all: they are opaque. All zero is a fully clear
                // window (an invisible overlay), not a black one: it stays see-through.
                dst.chunks_exact_mut(4).for_each(|p| p[3] = 255);
            }
        }
        Some(pm)
    }

    /// Bring the captures in line with the windows behind `region` (screen pixels) and re-read the strips
    /// that changed. True when what the dock shows would look different.
    fn update(&mut self, region: RECT) -> bool {
        let list = windows_under(&region);
        let region_moved = region != self.region;
        self.region = region;
        let before = self.caps.len();
        self.caps.retain(|h, _| list.iter().any(|(w, _)| w == h));
        let mut changed = self.caps.len() != before;
        for (h, _) in &list {
            if !self.caps.contains_key(h) {
                if let Some(c) = self.start(*h) {
                    self.caps.insert(*h, c);
                }
            }
        }
        let order: Vec<isize> = list.iter().map(|(h, _)| *h).collect();
        changed |= order != self.order;
        self.order = order;
        for (h, rect) in &list {
            let Some(cap) = self.caps.get(h) else { continue };
            let latest = cap.latest.clone();
            let mut l = latest.get().lock().unwrap();
            let Some(tex) = l.tex.clone() else { continue };
            if !(l.fresh || region_moved || cap.rect != *rect || cap.crop.is_none()) {
                continue;
            }
            l.fresh = false;
            let (tw, th) = (l.w as i32, l.h as i32);
            drop(l);
            let cr = *rect;
            // the frame covers the window's visible frame bounds
            let crop = intersect(&cr, &region).and_then(|vis| {
                let t = RECT {
                    left: (vis.left - cr.left).clamp(0, tw), top: (vis.top - cr.top).clamp(0, th),
                    right: (vis.right - cr.left).clamp(0, tw), bottom: (vis.bottom - cr.top).clamp(0, th),
                };
                (t.right > t.left && t.bottom > t.top).then_some(())?;
                let pm = self.read(&tex, t)?;
                Some((RECT { left: cr.left + t.left, top: cr.top + t.top, right: cr.left + t.right, bottom: cr.top + t.bottom }, Arc::new(pm)))
            });
            let cap = self.caps.get_mut(h).unwrap();
            let same = match (&cap.crop, &crop) {
                (Some((ra, a)), Some((rb, b))) => ra == rb && a.data() == b.data(),
                (None, None) => true,
                _ => false,
            };
            changed |= !same;
            cap.rect = cr;
            cap.crop = crop;
        }
        changed
    }

    /// The crops to draw, bottom to top.
    fn strips(&self) -> Vec<Strip> {
        self.order.iter().rev().filter_map(|h| self.caps.get(h)?.crop.clone()).collect()
    }
}

/// The dock's side. Nothing here waits on the worker: jobs go out on a channel, strips come back through
/// `Shared::out` (WM_BACKDROP 2 says when).
pub struct Backdrop {
    notify: isize,
    pending: Arc<AtomicBool>,
    shared: Arc<Shared>,
    jobs: Option<Sender<Job>>, // None: live glass is off (no worker would start, or too many got stuck)
    restarts: u32,
    strips: Vec<Strip>,
    region: RECT,
}

impl Backdrop {
    pub fn new(notify: HWND, primary: bool) -> Option<Backdrop> {
        // Windows 10 cannot capture without a border (SetIsBorderRequired is Windows 11 / 20348+), and its
        // capture close has locked the desktop for seconds before. Use the wallpaper glass there, no worker.
        if !crate::gfx::windows_11() {
            return None;
        }
        unsafe {
            if !GraphicsCaptureSession::IsSupported().ok()? {
                return None;
            }
            let notify = notify.0 as isize;
            let pending = Arc::new(AtomicBool::new(false));
            let shared = Arc::new(Shared::default());
            let jobs = Some(spawn_worker(notify, pending.clone(), shared.clone())?);
            // The primary window broadcasts layout changes; capture frame notifications stay per dock.
            if primary {
                NOTIFY.set(notify);
                // window opened, closed, moved, raised, minimized or restored
                for (a, b) in [(0x0003u32, 0x0003u32), (0x0016, 0x0017), (0x8001, 0x8003), (0x800B, 0x800B)] {
                    SetWinEventHook(a, b, None, Some(on_event), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS);
                }
            }
            Some(Backdrop { notify, pending, shared, jobs, restarts: 0, strips: Vec::new(), region: RECT::default() })
        }
    }

    /// The dock handled a WM_BACKDROP: let the next one through.
    pub fn handled(&self, layout: bool) {
        if layout {
            LAYOUT_PENDING.set(false);
        } else {
            self.pending.store(false, Ordering::Release);
        }
    }

    /// Stop every capture (dock hidden, or no glass wanted).
    pub fn clear(&mut self) {
        self.strips.clear();
        self.region = RECT::default(); // start again on the next render
        self.send(Job::Clear);
    }

    /// Ask the worker to bring the captures in line with the windows behind `region` (screen pixels). True when
    /// what the dock shows changed since the last call: strips arrived, or a stuck worker was dropped.
    pub fn update(&mut self, region: RECT) -> bool {
        self.region = region;
        self.send(Job::Update(region));
        self.take()
    }

    /// Take the strips the worker finished. True when there were any, or the glass fell back to the wallpaper.
    pub fn take(&mut self) -> bool {
        let mut changed = self.check_stuck();
        if let Ok(mut o) = self.shared.out.try_lock() {
            if let Some(v) = o.take() {
                self.strips = v;
                changed = true;
            }
        }
        changed
    }

    fn send(&mut self, job: Job) {
        let Some(tx) = &self.jobs else { return };
        if let Err(e) = tx.send(job) {
            // the worker ended (its device was lost): start another
            self.replace_worker("capture worker ended");
            if let Some(tx) = &self.jobs {
                let _ = tx.send(e.0);
            }
        }
    }

    /// A job running for STUCK_MS: leave that worker (and its device) behind and start a fresh one.
    fn check_stuck(&mut self) -> bool {
        let since = self.shared.busy_since.load(Ordering::Relaxed);
        if self.jobs.is_none() || since == 0 || now_ms().saturating_sub(since) < STUCK_MS {
            return false;
        }
        let threads = [
            ("glass-capture", self.shared.worker.load(Ordering::Relaxed)),
            ("capture-close", self.shared.closer.load(Ordering::Relaxed)),
        ];
        crate::hang::report_threads("live glass capture stuck for 3 s, worker replaced", &threads);
        self.replace_worker("stuck");
        if let Some(tx) = &self.jobs {
            let _ = tx.send(Job::Update(self.region));
        }
        let had = !self.strips.is_empty();
        self.strips.clear();
        had
    }

    fn replace_worker(&mut self, _why: &str) {
        self.jobs = None;
        self.restarts += 1;
        if self.restarts > MAX_RESTARTS {
            return; // wallpaper glass for the rest of the run
        }
        forget_capture_device();
        self.shared = Arc::new(Shared::default());
        self.pending = Arc::new(AtomicBool::new(false));
        self.jobs = spawn_worker(self.notify, self.pending.clone(), self.shared.clone());
    }

    pub fn region(&self) -> RECT {
        self.region
    }

    /// Draw the captured windows, bottom to top, over `out` (the wallpaper under `region` already in it).
    pub fn draw(&self, region: RECT, out: &mut Pixmap) {
        for (r, pm) in &self.strips {
            out.draw_pixmap(r.left - region.left, r.top - region.top, pm.as_ref().as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
    }
}
