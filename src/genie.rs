//! Genie minimize/restore (port of Genie.cs). Keeps recent snapshots of app windows and, when one minimizes
//! or comes back from the dock, bends the snapshot into the dock icon: a 128-row strip mesh rasterized on the
//! CPU (bilinear, all cores) into a click-through layered overlay. Only the mesh's bounding box is drawn and
//! pushed each frame (UpdateLayeredWindow with a source point), so the cost follows what is on screen.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tiny_skia::{IntSize, Pixmap};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetCompositionTimingInfo, DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS, DWM_TIMING_INFO};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT,
    RIM_TYPEMOUSE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::genie_gpu::{Gpu, Look};
use crate::gfx::Surface;
use crate::{push, shell, Ev};

// Rows of the strip mesh. The GPU draws each strip as two affine triangles, so few rows show as kinks in the
// curved sides and a diagonal shear in the content; 128 keeps both under a pixel and still costs nothing.
pub(crate) const ROWS: usize = 128;
const MAX_SNAPS: usize = 8; // windows still on screen
const MAX_MINIMIZED: usize = 6; // in memory (and SNAP_BYTES_MINIMIZED); older ones are read back from disk
const TIMER_CAPTURE: usize = 1;
const TIMER_PENDING: usize = 2;
const TIMER_DISARM: usize = 3;
const TIMER_HOVER: usize = 4;
const TIMER_CELL: usize = 5;
const WM_CAPTURED: u32 = WM_APP + 5;
/// a restore's persisted snapshots finished loading on a worker
const WM_RESTORE_READY: u32 = WM_APP + 9;
const HTMINBUTTON: isize = 8;

pub enum GenieEv {
    Timer(usize),
    Captured,
    Down(i32, i32),
    Up(bool),
    Hover(i32, i32),
    Display,
    RestoreReady(u64),
}

// ------------------------------------------------------------------ window actions

pub fn minimize_all(wins: &[HWND]) {
    for &w in wins {
        shell::minimize(w);
    }
}

/// `minimized` is front first. They come back from the back, each put on top of the one before, so they
/// stack the way the genie drew them (Windows may refuse to activate a restored window, leaving it behind).
pub fn restore_all(front: HWND, minimized: &[HWND]) {
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, HWND_TOP, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE};
    for &w in minimized.iter().rev() {
        shell::restore(w);
        unsafe {
            let _ = SetWindowPos(w, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
    shell::activate(front);
}

/// What happens when the overlay is up (`Then` on start) or the motion is over (on done).
#[derive(Clone)]
pub enum Then {
    Nothing,
    Minimize(Vec<HWND>),
    Restore(HWND, Vec<HWND>),
}

impl Then {
    fn run(self) {
        match self {
            Then::Nothing => {}
            Then::Minimize(w) => minimize_all(&w),
            Then::Restore(f, m) => restore_async(f, m),
        }
    }
}

/// restore_all on a thread of its own. ShowWindow on another process's window waits until that app has
/// handled the restore, which for a busy app (a browser, an editor) is a good part of a second; on the frame
/// loop that froze the overlay on its last frame and the window then popped in.
pub fn restore_async(front: HWND, minimized: Vec<HWND>) {
    let (f, m): (isize, Vec<isize>) = (front.0 as isize, minimized.iter().map(|h| h.0 as isize).collect());
    let spawned = std::thread::Builder::new().name("genie-restore".into()).spawn(move || {
        let m: Vec<HWND> = m.into_iter().map(hwnd_of).collect();
        restore_all(hwnd_of(f), &m);
    });
    if spawned.is_err() {
        restore_all(front, &minimized);
    }
}

/// After a restore: the snapshot stays up until the real window is out of the dock and has had a moment to
/// paint, then dissolves into it instead of vanishing, which hides whatever changed since the snapshot.
const RESTORE_WAIT_MAX: f64 = 0.6; // give up waiting for the window after this long
const RESTORE_PAINT: f64 = 0.05; // frames for the window to paint once it is shown
const RESTORE_FADE: f64 = 0.12;

// ------------------------------------------------------------------ Windows' own minimize animation

/// Puts Windows' minimize animation back to the user's saved setting (WindowMetrics\MinAnimate).
pub fn restore_system_animation() {
    set_min_animate(read_min_animate().unwrap_or(true));
}

fn read_min_animate() -> Option<bool> {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let mut buf = [0u16; 8];
    let mut len = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!("Control Panel\\Desktop\\WindowMetrics"), w!("MinAnimate"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len))
    };
    if r.is_err() {
        return None;
    }
    Some(buf[0] != '0' as u16)
}

/// Not written to the profile (no SPIF_UPDATEINIFILE), so a reboot undoes it.
pub fn set_min_animate(on: bool) {
    let mut ai = ANIMATIONINFO { cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32, iMinAnimate: on as i32 };
    unsafe {
        let _ = SystemParametersInfoW(SPI_SETANIMATION, ai.cbSize, Some(&mut ai as *mut _ as *mut _), SPIF_SENDCHANGE);
    }
}

// ------------------------------------------------------------------ geometry

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct R {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl R {
    fn right(&self) -> f64 {
        self.x + self.w
    }
    fn bottom(&self) -> f64 {
        self.y + self.h
    }
    fn grow(&self, m: f64) -> R {
        R { x: self.x - m, y: self.y - m, w: self.w + 2.0 * m, h: self.h + 2.0 * m }
    }
    fn union(&self, o: &R) -> R {
        let (l, t) = (self.x.min(o.x), self.y.min(o.y));
        R { x: l, y: t, w: self.right().max(o.right()) - l, h: self.bottom().max(o.bottom()) - t }
    }
}

/// Windows build number (22000 = Windows 11, 20348 = Server 2022 with borderless capture).
fn windows_build() -> u32 {
    static BUILD: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *BUILD.get_or_init(|| {
        use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
        let mut buf = [0u16; 16];
        let mut len = (buf.len() * 2) as u32;
        let r = unsafe {
            RegGetValueW(HKEY_LOCAL_MACHINE, w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion"), w!("CurrentBuildNumber"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len))
        };
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        if r.is_err() { return 0; }
        String::from_utf16_lossy(&buf[..n]).parse().unwrap_or(0)
    })
}

/// Windows 11 rounds window corners (build 22000 on); Windows 10 does not.
pub(crate) fn rounded_corners() -> bool {
    windows_build() >= 22000
}

/// Borderless window capture (`SetIsBorderRequired`) arrived with Windows Server 2022 / Windows 11.
pub(crate) fn borderless_capture() -> bool {
    windows_build() >= 20348
}

/// The look of a window at `win` (screen pixels) the way DWM draws it: rounded corners on Windows 11 and a
/// soft shadow, scaled to its monitor's DPI. A maximized window (it fills the work area) has neither.
fn look_of(win: R) -> Look {
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    let rc = RECT { left: win.x as i32, top: win.y as i32, right: win.right() as i32, bottom: win.bottom() as i32 };
    let (mut s, mut maxed) = (1.0f32, false);
    unsafe {
        let mon = MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST);
        let (mut dx, mut dy) = (0u32, 0u32);
        if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
            s = dx as f32 / 96.0;
        }
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let w = mi.rcWork;
            maxed = rc.left <= w.left + 1 && rc.top <= w.top + 1 && rc.right >= w.right - 1 && rc.bottom >= w.bottom - 1;
        }
    }
    if maxed {
        return Look::flat(win.w, win.h);
    }
    let (sigma, drop) = (SHADOW_SIGMA * s, SHADOW_DROP * s);
    Look {
        w: win.w as f32, h: win.h as f32, margin: (drop + 3.0 * sigma).ceil(),
        radius: if rounded_corners() { CORNER * s } else { 0.0 }, sigma, shadow: SHADOW_ALPHA, drop,
    }
}

/// Windows 11's window corner radius and (roughly) its active-window shadow, at 100% scale.
const CORNER: f32 = 8.0;
const SHADOW_SIGMA: f32 = 10.0;
const SHADOW_DROP: f32 = 4.0;
const SHADOW_ALPHA: f32 = 0.32;
/// The most any look grows a window by (at 300% scale), so the overlay always has room for the shadow.
const MARGIN_MAX: f64 = 3.0 * (SHADOW_DROP as f64 + 3.0 * SHADOW_SIGMA as f64) + 1.0;

fn smooth(x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

/// Quintic ease: like `smooth` but its acceleration also starts and ends at zero, so the slide eases into the
/// icon without the small jolt smoothstep has where it lands.
fn smoother(x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    x * x * x * (x * (x * 6.0 - 15.0) + 10.0)
}

/// The display refresh a frame presented now will show at, and the refresh period, both in seconds on the QPC
/// clock. Animation time taken from it advances in exact refresh steps, so the motion stays even however late
/// in the loop the frame is drawn (Instant::now() there jitters by a millisecond or two, which at genie speed
/// is several pixels of stutter). None when DWM gives no timing.
fn next_vblank() -> Option<(f64, f64)> {
    unsafe {
        let mut ti = DWM_TIMING_INFO { cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
        DwmGetCompositionTimingInfo(HWND::default(), &mut ti).ok()?;
        let (mut now, mut freq) = (0i64, 0i64);
        QueryPerformanceCounter(&mut now).ok()?;
        QueryPerformanceFrequency(&mut freq).ok()?;
        let (vb, per) = (ti.qpcVBlank as f64, ti.qpcRefreshPeriod as f64);
        if per <= 0.0 || freq <= 0 || vb <= 0.0 {
            return None;
        }
        // floor, not round: a stale qpcVBlank (DWM not updated it yet) then still lands on the right refresh
        let k = ((now as f64 - vb) / per).floor().max(0.0);
        let f = freq as f64;
        Some(((vb + (k + 1.0) * per) / f, per / f))
    }
}

/// Genie: first the sides bend into a funnel towards the icon (squeeze), then every row slides down and piles
/// up at the icon's bottom edge (slide). p = 0 is the window, p = 1 is fully inside the icon.
/// Returns (left, right, y) per row edge, screen pixels.
fn shape(win: R, icon: R, p: f64) -> Vec<(f64, f64, f64)> {
    let squeeze = smooth(p / 0.45);
    let slide = smoother((p - 0.22) / 0.78);
    let travel = icon.bottom() - win.y;
    let funnel = (icon.y - win.y).max(1.0);
    (0..=ROWS)
        .map(|i| {
            let v = i as f64 / ROWS as f64;
            let y = (win.y + win.h * v + travel * slide).min(icon.bottom());
            let f = smooth((y - win.y) / funnel);
            let l = win.x + (icon.x - win.x) * f * squeeze;
            let r = win.right() + (icon.right() - win.right()) * f * squeeze;
            (l, r, y)
        })
        .collect()
}

/// Rasterize the strip mesh into `dst` (premultiplied BGRA, `stride` px per row), whose top-left pixel sits at
/// screen (`ox`, `oy`). Scanline by scanline: find the strip, interpolate its edges, sample bilinearly in
/// fixed point (two channels per u32 lane pair). Lines go out in small blocks that threads pull from a shared
/// counter, so fast and slow cores (P/E, or parked cores on battery) finish together.
fn raster(dst: &mut [u8], stride: usize, ox: f64, oy: f64, w: usize, h: usize, rows: &[(f64, f64, f64)], tex: &Pixmap) {
    const BLOCK: usize = 24;
    let blocks = h.div_ceil(BLOCK);
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16).min(blocks).max(1);
    let (tw, th) = (tex.width() as usize, tex.height() as usize);
    let td: &[u32] = bytemuck_u32(tex.data());
    let base = dst.as_mut_ptr() as usize;
    let len = dst.len();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = || loop {
        let b = next.fetch_add(1, Ordering::Relaxed);
        if b >= blocks {
            return;
        }
        let mut seg = 0usize;
        for ly in b * BLOCK..((b + 1) * BLOCK).min(h) {
            let off = ly * stride * 4;
            if off + w * 4 > len {
                return;
            }
            // SAFETY: every line belongs to exactly one block, and blocks are handed out once
            let line = unsafe { std::slice::from_raw_parts_mut((base + off) as *mut u32, w) };
            line.fill(0);
            let yc = oy + ly as f64 + 0.5;
            let (top, bot) = (rows[0].2, rows[ROWS].2);
            let vc = ((yc - top + 0.5).clamp(0.0, 1.0)) * ((bot - yc + 0.5).clamp(0.0, 1.0));
            if vc <= 0.0 || bot - top < 1e-3 {
                continue; // also: fully collapsed into the icon's edge, nothing left to draw
            }
            let yy = yc.clamp(top, bot - 1e-6);
            while seg + 1 < ROWS && rows[seg + 1].2 <= yy {
                seg += 1;
            }
            while seg > 0 && rows[seg].2 > yy {
                seg -= 1;
            }
            let (a, b2) = (rows[seg], rows[seg + 1]);
            let span = b2.2 - a.2;
            if span <= 1e-6 {
                continue;
            }
            let t = ((yy - a.2) / span).clamp(0.0, 1.0);
            let l = a.0 + (b2.0 - a.0) * t;
            let r = a.1 + (b2.1 - a.1) * t;
            if r - l < 0.01 {
                continue;
            }
            let v = (seg as f64 + t) / ROWS as f64;
            let sy = (v * th as f64 - 0.5).clamp(0.0, (th - 1) as f64);
            let y0t = sy as usize;
            let fy = (sy.fract() * 256.0) as u32;
            let y1t = (y0t + 1).min(th - 1);
            let (row0, row1) = (&td[y0t * tw..y0t * tw + tw], &td[y1t * tw..y1t * tw + tw]);
            let x_from = ((l - ox - 1.0).floor().max(0.0)) as usize;
            let x_to = ((r - ox + 1.0).ceil().max(0.0) as usize).min(w);
            // texture x as a linear function of the output x, 16.16 fixed point
            let ds = tw as f64 / (r - l);
            let s0 = ((ox + x_from as f64 + 0.5 - l) * ds - 0.5) * 65536.0;
            let (s0, ds) = (s0 as i64, (ds * 65536.0) as i64);
            let smax = ((tw - 1) as i64) << 16;
            let vc8 = (vc * 256.0 + 0.5) as u32;
            // interior pixels are fully covered horizontally; only the edge pixels need the slow path
            let in_from = (l - ox + 0.5).ceil().max(0.0) as usize;
            let in_to = ((r - ox - 0.5).floor().max(0.0) as usize).min(w);
            for x in x_from..x_to {
                let cov8 = if x >= in_from && x < in_to {
                    vc8
                } else {
                    let xc = ox + x as f64 + 0.5;
                    let c = (xc - l + 0.5).clamp(0.0, 1.0) * (r - xc + 0.5).clamp(0.0, 1.0) * vc;
                    (c * 256.0 + 0.5) as u32
                };
                if cov8 == 0 {
                    continue;
                }
                let sx = (s0 + (x - x_from) as i64 * ds).clamp(0, smax);
                let x0t = (sx >> 16) as usize;
                let fx = ((sx >> 8) & 0xFF) as u32;
                let x1t = (x0t + 1).min(tw - 1);
                let top = lerp2(row0[x0t], row0[x1t], fx);
                let btm = lerp2(row1[x0t], row1[x1t], fx);
                let mut c = lerp2(top, btm, fy) & 0x00FF_FFFF;
                if cov8 < 256 {
                    let rb = ((c & 0x00FF_00FF) * cov8 >> 8) & 0x00FF_00FF;
                    let g = ((c & 0x0000_FF00) * cov8 >> 8) & 0x0000_FF00;
                    c = rb | g;
                }
                line[x] = c | (cov8.min(255) << 24);
            }
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads {
            s.spawn(&work);
        }
        work();
    });
}

/// Blend two BGRA pixels, f in 0..=256 towards `b`, two channels per masked lane.
#[inline(always)]
fn lerp2(a: u32, b: u32, f: u32) -> u32 {
    let g = 256 - f;
    let rb = ((a & 0x00FF_00FF) * g + (b & 0x00FF_00FF) * f) >> 8 & 0x00FF_00FF;
    let ag = ((a >> 8) & 0x00FF_00FF) * g + ((b >> 8) & 0x00FF_00FF) * f & 0xFF00_FF00;
    rb | ag
}

fn bytemuck_u32(b: &[u8]) -> &[u32] {
    // tiny-skia pixmaps are 4-byte aligned RGBA/BGRA rows
    assert!(b.as_ptr() as usize % 4 == 0 && b.len() % 4 == 0);
    unsafe { std::slice::from_raw_parts(b.as_ptr() as *const u32, b.len() / 4) }
}

// ------------------------------------------------------------------ snapshots

struct Snap {
    img: Arc<Pixmap>,
    rect: R, // screen pixels
    at: Instant,
}

/// Snapshot width limit. The restore ends on the snapshot laid exactly over the real window, so it has to be
/// full resolution: the old 1024 px ones showed as a blurry window that turned sharp when the real one took
/// over (and the other way round as a minimize began). Unscaled is no slower to grab than shrunk (~21 ms for
/// 1920x1040, HALFTONE scaling costs as much as it saves).
const SNAP_W: i32 = 2560;
/// Memory for snapshots of minimized windows (newest first; older ones come back from disk) and for windows
/// still on screen; the newest of each kind is always kept. About what 14 shrunk snapshots used to take.
const SNAP_BYTES_MINIMIZED: usize = 32 << 20;
const SNAP_BYTES_ON_SCREEN: usize = 28 << 20;
/// Snapshots of windows still on screen other than the newest are halved down to under 2x this width
/// (2560 -> 1280, 1920 -> 960): a quarter of the memory, so several fit the budget. They are the fallback when
/// a window can't be read at minimize time (Chrome stops drawing a window that is covered, and PrintWindow
/// then returns black), which is softer at the very end of a restore but beats no genie at all.
const OLD_SNAP_W: u32 = 800;

/// Copies a window's pixels straight off the screen (the window in front is what's visible there), shrunk to
/// at most `max_w` px wide by GDI (HALFTONE) so no bigger bitmap is ever allocated.
fn grab(r: RECT, max_w: i32) -> Option<Pixmap> {
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let dw = w.min(max_w);
    let dh = ((h as f64 * dw as f64 / w as f64).round() as i32).max(1);
    unsafe {
        let sdc = GetDC(HWND::default());
        let mdc = CreateCompatibleDC(sdc);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: dw, biHeight: -dh, biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let out = match CreateDIBSection(sdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(dib) => {
                let old = SelectObject(mdc, dib);
                if dw == w && dh == h {
                    // no scaling: a plain copy is 18 ms faster on a maximized window than HALFTONE
                    let _ = BitBlt(mdc, 0, 0, dw, dh, sdc, r.left, r.top, SRCCOPY);
                } else {
                    SetStretchBltMode(mdc, HALFTONE);
                    let _ = SetBrushOrgEx(mdc, 0, 0, None);
                    let _ = StretchBlt(mdc, 0, 0, dw, dh, sdc, r.left, r.top, w, h, SRCCOPY);
                }
                let _ = GdiFlush();
                SelectObject(mdc, old);
                let mut v = std::slice::from_raw_parts(bits as *const u8, (dw * dh * 4) as usize).to_vec();
                for px in v.chunks_exact_mut(4) {
                    px[3] = 255;
                }
                let _ = DeleteObject(dib);
                Pixmap::from_vec(v, IntSize::from_wh(dw as u32, dh as u32)?)
            }
            Err(_) => None,
        };
        let _ = DeleteDC(mdc);
        ReleaseDC(HWND::default(), sdc);
        out
    }
}

fn virtual_screen() -> R {
    unsafe {
        R {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN) as f64,
            y: GetSystemMetrics(SM_YVIRTUALSCREEN) as f64,
            w: GetSystemMetrics(SM_CXVIRTUALSCREEN) as f64,
            h: GetSystemMetrics(SM_CYVIRTUALSCREEN) as f64,
        }
    }
}

/// A window's own pixels, read from DWM even where other windows cover it (PrintWindow with
/// PW_RENDERFULLCONTENT), cropped to its visible frame `r`. The screen grab only sees what is in front, so
/// this is what lets several windows animate at once. None if it fails, the window is wider than SNAP_W, or
/// it comes back black (some GPU-drawn windows do), so the caller can fall back to the screen.
fn grab_window(h: HWND, r: RECT) -> Option<Pixmap> {
    // PrintWindow talks to the window's thread and has no timeout: a hung app would block this worker (and
    // whoever joins it) forever. Skip it and let the caller fall back to the last cached snapshot.
    if unsafe { windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow(h).as_bool() } {
        return None;
    }
    unsafe {
        let mut wr = RECT::default();
        GetWindowRect(h, &mut wr).ok()?;
        let (ww, wh) = (wr.right - wr.left, wr.bottom - wr.top);
        let (cx, cy, w, hh) = (r.left - wr.left, r.top - wr.top, r.right - r.left, r.bottom - r.top);
        if ww <= 0 || wh <= 0 || w <= 0 || hh <= 0 || w > SNAP_W || cx < 0 || cy < 0 || cx + w > ww || cy + hh > wh {
            return None;
        }
        let sdc = GetDC(HWND::default());
        let mdc = CreateCompatibleDC(sdc);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: ww, biHeight: -wh, biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let out = match CreateDIBSection(sdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(dib) => {
                let old = SelectObject(mdc, dib);
                let ok = windows::Win32::Storage::Xps::PrintWindow(h, mdc, windows::Win32::Storage::Xps::PRINT_WINDOW_FLAGS(2)).as_bool();
                let _ = GdiFlush();
                SelectObject(mdc, old);
                let src = std::slice::from_raw_parts(bits as *const u32, (ww * wh) as usize);
                let mut v: Vec<u8> = Vec::with_capacity((w * hh * 4) as usize);
                let mut lit = 0u32;
                for y in 0..hh {
                    let row = &src[((cy + y) * ww + cx) as usize..((cy + y) * ww + cx + w) as usize];
                    for &px in row {
                        if px & 0x00F0_F0F0 != 0 {
                            lit += 1;
                        }
                        v.extend_from_slice(&(px | 0xFF00_0000).to_le_bytes());
                    }
                }
                let _ = DeleteObject(dib);
                // black (or nearly) means the window did not render into the print: not a usable snapshot
                if ok && lit as i64 * 100 > (w as i64 * hh as i64) { Pixmap::from_vec(v, IntSize::from_wh(w as u32, hh as u32)?) } else { None }
            }
            Err(_) => None,
        };
        let _ = DeleteDC(mdc);
        ReleaseDC(HWND::default(), sdc);
        out
    }
}

/// A picture of a window for the dock's window fan: from DWM while it is on screen (even covered), else the
/// snapshot saved when it was minimized (the pid must still match: hwnds get reused). Full size; None if
/// neither is there.
pub fn window_picture(h: HWND) -> Option<Pixmap> {
    if unsafe { IsIconic(h) }.as_bool() {
        let pid = shell::window_pid(h).to_string();
        let f = snap_files(h.0 as isize).into_iter().find(|f| {
            f.file_stem().is_some_and(|s| s.to_string_lossy().split('_').nth(1) == Some(pid.as_str()))
        })?;
        return crate::gfx::image_file(&f.to_string_lossy(), 4096);
    }
    grab_window(h, window_rect(h)?)
}

/// grab_window for several windows at once, one thread each (~12-22 ms apiece). Those that fail are left out.
/// PrintWindow has no timeout, so a busy/hung window must not keep the caller (the UI thread) waiting: collect
/// what arrives within 200 ms and let late threads finish into a closed channel.
fn grab_windows(hs: &[isize]) -> Vec<(isize, Pixmap, R)> {
    if hs.is_empty() {
        return Vec::new();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    for &k in hs {
        let tx = tx.clone();
        let _ = std::thread::Builder::new().name("grab".into()).spawn(move || {
            let Some(r) = window_rect(hwnd_of(k)) else { return };
            let Some(img) = grab_window(hwnd_of(k), r) else { return };
            let _ = tx.send((k, img, R { x: r.left as f64, y: r.top as f64, w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64 }));
        });
    }
    drop(tx); // when every worker is done the channel disconnects; a stuck worker leaves its clone alive
    let deadline = Instant::now() + Duration::from_millis(200);
    let mut out = Vec::new();
    loop {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else { break };
        match rx.recv_timeout(left) {
            Ok(v) => out.push(v),
            Err(_) => break,
        }
    }
    out
}

/// `wins` sorted by z-order, front first; any not found among the top-level windows go last.
fn front_first(wins: &[HWND]) -> Vec<HWND> {
    let mut order = Vec::with_capacity(wins.len());
    unsafe {
        let mut h = GetTopWindow(HWND::default()).unwrap_or_default();
        while !h.0.is_null() && order.len() < wins.len() {
            if wins.contains(&h) {
                order.push(h);
            }
            h = GetWindow(h, GW_HWNDNEXT).unwrap_or_default();
        }
    }
    for &w in wins {
        if !order.contains(&w) {
            order.push(w);
        }
    }
    order
}

/// The window's visible frame on screen, clipped to all monitors; None if too small to bother.
fn window_rect(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe {
        // a hung window can block DwmGetWindowAttribute; its legacy rect is enough for the animation frame
        if windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow(h).as_bool() {
            GetWindowRect(h, &mut r).ok()?;
        } else if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32).is_err() {
            GetWindowRect(h, &mut r).ok()?;
        }
    }
    let v = virtual_screen();
    r.left = r.left.max(v.x as i32);
    r.top = r.top.max(v.y as i32);
    r.right = r.right.min(v.right() as i32);
    r.bottom = r.bottom.min(v.bottom() as i32);
    ((r.right - r.left) >= 80 && (r.bottom - r.top) >= 60).then_some(r)
}

fn snap_dir() -> String {
    format!("{}\\MacDock\\snaps", std::env::var("LOCALAPPDATA").unwrap_or_default())
}

fn snap_files(h: isize) -> Vec<std::path::PathBuf> {
    let prefix = format!("{h}_");
    std::fs::read_dir(snap_dir())
        .map(|d| d.flatten().map(|e| e.path()).filter(|p| p.file_name().map(|n| n.to_string_lossy().starts_with(&prefix)).unwrap_or(false)).collect())
        .unwrap_or_default()
}

fn forget(h: isize) {
    for f in snap_files(h) {
        let _ = std::fs::remove_file(f);
    }
}

/// The min-button cells learned from clicks that minimized before our press path could cover them: the app
/// either minimized on the press itself or draws its own title bar (Chromium, Electron). Keyed by process id,
/// offsets in DIPs from the window's top-right corner, so they survive size, position and DPI changes.
fn cells_file() -> String {
    format!("{}\\genie-cells.txt", crate::config::dir())
}

fn load_cells() -> HashMap<u32, (f64, f64)> {
    std::fs::read_to_string(cells_file()).map(|t| parse_cells(&t)).unwrap_or_default()
}

/// "pid dx dy" per record, separated by line ends or (as one earlier build wrote) the two characters
/// backslash-n; anything unparsable is skipped.
fn parse_cells(t: &str) -> HashMap<u32, (f64, f64)> {
    let sep = format!("{}n", char::from(92));
    let flat = t.replace(&sep, " ");
    let mut m = HashMap::new();
    let v: Vec<&str> = flat.split_whitespace().collect();
    for rec in v.chunks(3) {
        if let [p, x, y] = rec {
            if let (Ok(p), Ok(x), Ok(y)) = (p.parse::<u32>(), x.parse::<f64>(), y.parse::<f64>()) {
                m.insert(p, (x, y));
            }
        }
    }
    m
}

fn save_cells(m: &HashMap<u32, (f64, f64)>) {
    use std::fmt::Write as _;
    let mut s = String::new();
    for (p, (x, y)) in m {
        let _ = writeln!(s, "{p} {x:.1} {y:.1}");
    }
    let _ = std::fs::create_dir_all(crate::config::dir());
    let _ = std::fs::write(cells_file(), s);
}

/// A picture that is nearly one flat colour: a window that has not painted yet, a white flash, a black
/// WebView. Such a frame must never be laid over the window — it is what made a reopened ZCode look blank.
fn blank_picture(img: &Pixmap) -> bool {
    let (w, h) = (img.width() as usize, img.height() as usize);
    if w < 8 || h < 8 {
        return true;
    }
    let d = img.data();
    let at = |x: usize, y: usize| -> [i32; 3] {
        let i = (y * w + x) * 4;
        [d[i] as i32, d[i + 1] as i32, d[i + 2] as i32]
    };
    let base = at(w / 2, h / 2);
    let (sx, sy) = ((w / 40).max(1), (h / 40).max(1));
    let (mut same, mut n) = (0u32, 0u32);
    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            let c = at(x, y);
            n += 1;
            if (c[0] - base[0]).abs() + (c[1] - base[1]).abs() + (c[2] - base[2]).abs() < 24 {
                same += 1;
            }
            x += sx;
        }
        y += sy;
    }
    same * 100 / n.max(1) > 96
}

fn dpi_scale(h: HWND) -> f64 {
    let d = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(h) }.max(96);
    d as f64 / 96.0
}

/// Is (x, y) in the cell a Windows caption puts its minimize button in? Third button from the right, about
/// 46 DIP wide: dx 84..140, dy 6..46 from the window's top-right corner. Apps that draw their own title bar
/// follow the same convention, so this covers a button the first time before its app taught us where it is.
fn min_guess(h: HWND, x: i32, y: i32) -> bool {
    let Some(r) = window_rect(h) else { return false };
    let s = dpi_scale(h);
    let dx = (r.right - x) as f64 / s;
    let dy = (y - r.top) as f64 / s;
    (84.0..140.0).contains(&dx) && (6.0..46.0).contains(&dy)
}

/// Is (x, y) on the min button learned for this window's app?
fn cell_hit(cells: &HashMap<u32, (f64, f64)>, h: HWND, x: i32, y: i32) -> bool {
    let Some(&(ax, ay)) = cells.get(&shell::window_pid(h)) else { return false };
    let Some(r) = window_rect(h) else { return false };
    let s = dpi_scale(h);
    let dx = (r.right - x) as f64 / s;
    let dy = (y - r.top) as f64 / s;
    (dx - ax).abs() <= 26.0 && (dy - ay).abs() <= 20.0
}

/// Monotonic milliseconds since the process started: press/reveal/minimize intervals must not jump when the
/// wall clock is adjusted (an NTP step showed up as "minimized 3 s after the press").
fn now_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Small diagnostic log of animations that could not play, kept under ~100 KB. Milliseconds matter here:
/// whether the armed frame went up before the window minimized is the whole point of the button path.
pub(crate) fn log(s: &str) {
    let path = format!("{}\\genie.log", crate::config::dir());
    if std::fs::metadata(&path).map(|m| m.len() > 100_000).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let _ = writeln!(f, "{}.{:03} {s}", d.as_secs(), d.subsec_millis());
    }
}

thread_local! {
    static LOOP: std::cell::Cell<(f64, f64, u32)> = const { std::cell::Cell::new((0.0, 0.0, 0)) };
}

/// Main loop timings (dock frame ms, DwmFlush ms), summed while an animation runs.
pub fn loop_times(dock: f64, flush: f64) {
    LOOP.with(|c| {
        let (d, f, n) = c.get();
        c.set((d + dock, f + flush, n + 1));
    });
}

fn on_battery() -> bool {
    let mut ps = windows::Win32::System::Power::SYSTEM_POWER_STATUS::default();
    unsafe { windows::Win32::System::Power::GetSystemPowerStatus(&mut ps).is_ok() && ps.ACLineStatus == 0 }
}

fn describe(h: HWND) -> String {
    let pid = shell::window_pid(h);
    format!("pid {pid} ({:?})", h.0)
}

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..n])
}

// ------------------------------------------------------------------ overlay window

static OVERLAY: AtomicIsize = AtomicIsize::new(0);
static ARMED_FOR: AtomicIsize = AtomicIsize::new(0);
static ARM_X: AtomicI32 = AtomicI32::new(0);
static ARM_Y: AtomicI32 = AtomicI32::new(0);
/// the armed frame went on screen when the button went down, so the overlay is already there when the
/// window goes
static REVEALED: AtomicBool = AtomicBool::new(false);
/// when that happened (epoch ms), cleared once an animation has taken it over: the diagnostic for this path
static REVEAL_MS: AtomicU64 = AtomicU64::new(0);

fn hwnd_of(v: isize) -> HWND {
    HWND(v as *mut _)
}

/// What the window itself says is under (x, y) (WM_NCHITTEST); 0 when it did not answer in time (a hung or
/// very busy window). Apps that draw their own caption buttons in the client area answer HTCLIENT there.
fn hit_test(h: HWND, x: i32, y: i32) -> isize {
    unsafe {
        let lp = LPARAM((((y & 0xFFFF) << 16) | (x & 0xFFFF)) as isize);
        let mut hit = 0usize;
        if SendMessageTimeoutW(h, WM_NCHITTEST, WPARAM(0), lp, SMTO_ABORTIFHUNG, 50, Some(&mut hit)).0 == 0 {
            return 0;
        }
        hit as isize
    }
}

/// The top-right corner of a window, where its minimize button is: 320x110 DIP covers any caption and DPI.
fn in_corner_zone(h: HWND, x: i32, y: i32) -> bool {
    unsafe {
        let mut wr = RECT::default();
        if GetWindowRect(h, &mut wr).is_err() {
            return false;
        }
        let s = (windows::Win32::UI::HiDpi::GetDpiForWindow(h).max(96) as f64 / 96.0).clamp(1.0, 4.0);
        x >= wr.right - (320.0 * s) as i32 && x <= wr.right && y >= wr.top && y <= wr.top + (110.0 * s) as i32
    }
}

/// The strip at the bottom of the monitor a window is on, where the dock and its icons sit (wide enough for any
/// dock height: 400 DIP). The arm draws into window ∪ strip, so the animation's surface is already big enough
/// and the visible overlay is never moved or resized as it starts.
fn dock_band(win: R) -> R {
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    let rc = RECT { left: win.x as i32, top: win.y as i32, right: win.right() as i32, bottom: win.bottom() as i32 };
    unsafe {
        let mon = MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return win;
        }
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let s = (dx.max(96) as f64 / 96.0).clamp(1.0, 4.0);
        let m = mi.rcMonitor;
        let top = ((m.bottom as f64 - 400.0 * s) as i32).max(m.top);
        R { x: m.left as f64, y: top as f64, w: (m.right - m.left) as f64, h: (m.bottom - top) as f64 }
    }
}

// ------------------------------------------------------------------ the minimize button, seen by raw input
// A press on a window's minimize button arms its snapshot (drawn into the hidden overlay), and the release shows
// it at once, before the window has finished vanishing. The earlier build watched this with a global WH_MOUSE_LL
// hook, which left a kernel Section / ALPC port pair behind on every mouse event; raw input (`RIDEV_INPUTSINK`)
// reports the same presses and releases with no handles. It runs on a thread of its own, so the dock still sleeps
// while only the pointer moves.

static RAW_HWND: AtomicIsize = AtomicIsize::new(0);
static RAW_TID: AtomicU32 = AtomicU32::new(0);
static RAW_RUNNING: AtomicBool = AtomicBool::new(false);
static RAW_LEFT_DOWN: AtomicBool = AtomicBool::new(false);
/// when the left button last went down (monotonic ms): tells a minimize on the press from one on the release
static DOWN_MS: AtomicU64 = AtomicU64::new(0);
/// when the raw-input path last posted a press, so the button poller can leave that one alone
static RAW_DOWN_MS: AtomicU64 = AtomicU64::new(0);
/// until when the cover must survive a pointer that has left the button: right after a release on the button,
/// a slow app (Explorer takes ~150 ms) minimizes a few frames later, and a stray move over the desktop in
/// between used to drop the cover
static HOLD_MS: AtomicU64 = AtomicU64::new(0);
static POLLER_ALIVE: AtomicBool = AtomicBool::new(false);
static DOWN_X: AtomicI32 = AtomicI32::new(0);
static DOWN_Y: AtomicI32 = AtomicI32::new(0);
const WM_RAW_DOWN: u32 = WM_APP + 6;
const WM_RAW_UP: u32 = WM_APP + 7;
const WM_RAW_MOVE: u32 = WM_APP + 8;

/// The button flags of a WM_INPUT when it is a mouse report with a left press or release.
fn raw_buttons(l: LPARAM) -> Option<u16> {
    unsafe {
        let mut ri = RAWINPUT::default();
        let mut size = std::mem::size_of::<RAWINPUT>() as u32;
        let n = GetRawInputData(HRAWINPUT(l.0 as *mut _), RID_INPUT, Some(&mut ri as *mut _ as *mut _), &mut size, std::mem::size_of::<RAWINPUTHEADER>() as u32);
        if n == 0 || n == u32::MAX || ri.header.dwType != RIM_TYPEMOUSE.0 {
            return None;
        }
        let b = ri.data.mouse.Anonymous.Anonymous.usButtonFlags;
        (b & (RI_MOUSE_LEFT_BUTTON_DOWN | RI_MOUSE_LEFT_BUTTON_UP) as u16 != 0).then_some(b)
    }
}

/// Register the input sink against the raw-input thread's window (or remove it): WINEVENT-free, handle-free.
fn register_raw_input(on: bool) {
    let target = RAW_HWND.load(Ordering::SeqCst);
    if on && target == 0 {
        return;
    }
    let dev = RAWINPUTDEVICE {
        usUsagePage: 0x01, // HID usage page: generic desktop
        usUsage: 0x02,     // mouse
        dwFlags: if on { RIDEV_INPUTSINK } else { RIDEV_REMOVE },
        hwndTarget: if on { hwnd_of(target) } else { HWND::default() },
    };
    unsafe {
        if let Err(e) = RegisterRawInputDevices(&[dev], std::mem::size_of::<RAWINPUTDEVICE>() as u32) {
            log(&format!("raw input for the genie unavailable: {e}"));
        }
    }
}

/// The raw-input thread's window: turn presses, releases and pointer movement into posts to the overlay. The
/// release over an armed window's minimize button shows the pre-drawn frame itself, so the animation is up
/// before the window vanishes; movement lets the frame be drawn while the pointer still rests on the button.
unsafe extern "system" fn raw_proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_INPUT {
        let ov = hwnd_of(OVERLAY.load(Ordering::Relaxed));
        if let Some(b) = raw_buttons(l) {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            if b & RI_MOUSE_LEFT_BUTTON_DOWN as u16 != 0 {
                RAW_LEFT_DOWN.store(true, Ordering::Relaxed);
                DOWN_MS.store(now_ms(), Ordering::Relaxed);
                RAW_DOWN_MS.store(now_ms(), Ordering::Relaxed);
                DOWN_X.store(pt.x, Ordering::Relaxed);
                DOWN_Y.store(pt.y, Ordering::Relaxed);
                let _ = PostMessageW(ov, WM_RAW_DOWN, WPARAM(pt.x as u32 as usize), LPARAM(pt.y as isize));
            } else if b & RI_MOUSE_LEFT_BUTTON_UP as u16 != 0 {
                RAW_LEFT_DOWN.store(false, Ordering::Relaxed);
                let armed = ARMED_FOR.load(Ordering::Acquire);
                if armed != 0 {
                    // the armed frame went on screen on the press (on the UI thread), so the release only has
                    // to say how the click ended: still on the button, or dragged off it.
                    let near = (pt.x - ARM_X.load(Ordering::Relaxed)).abs() < 12 && (pt.y - ARM_Y.load(Ordering::Relaxed)).abs() < 12;
                    log(&format!("release armed={armed:#x} near={near} point={},{}", pt.x, pt.y));
                    let _ = PostMessageW(ov, WM_RAW_UP, WPARAM(near as usize), LPARAM(0));
                }
            }
        } else if !RAW_LEFT_DOWN.load(Ordering::Relaxed) {
            // movement: post only when the pointer is at a window's top-right corner, where the minimize button
            // lives, so a resting pointer is noticed without waking the dock for every pixel of every move.
            // (While the button is down nothing is posted: a caption drag passes over it without arming.)
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let h = GetAncestor(WindowFromPoint(pt), GA_ROOT);
            let armed = ARMED_FOR.load(Ordering::Relaxed) != 0;
            if !h.0.is_null() && (armed || (shell::window_pid(h) != std::process::id() && in_corner_zone(h, pt.x, pt.y))) {
                let _ = PostMessageW(ov, WM_RAW_MOVE, WPARAM(pt.x as u32 as usize), LPARAM(pt.y as isize));
            }
        }
    }
    DefWindowProcW(h, msg, w, l)
}

/// The raw sink delivers nothing while a higher-integrity window (an administrator app such as Clash Verge)
/// is being clicked: UIPI. GetAsyncKeyState is a plain snapshot of the physical button and is not blocked, so
/// the button is polled too; near a caption corner the pointer is polled as well, so the cover can still be
/// drawn while the pointer rests on the button. Presses the raw path already posted are left to it.
fn start_button_watch() {
    // one poller only, even if a pause and resume land inside one 8 ms sleep
    if POLLER_ALIVE.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new().name("genie-buttons".into()).spawn(|| unsafe {
        log("button poller started");
        // give this thread a message queue: GetAsyncKeyState is documented against a thread that reads messages
        let mut m = MSG::default();
        let _ = PeekMessageW(&mut m, HWND::default(), 0, 0, PM_NOREMOVE);
        let (mut was, mut last) = (false, POINT { x: -9999, y: -9999 });
        while RAW_RUNNING.load(Ordering::SeqCst) {
            let down = GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000 != 0;
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let ov = hwnd_of(OVERLAY.load(Ordering::Relaxed));
            let armed = ARMED_FOR.load(Ordering::Relaxed) != 0;
            if down != was {
                was = down;
                if down {
                    if now_ms().saturating_sub(RAW_DOWN_MS.load(Ordering::Relaxed)) > 30 {
                        RAW_LEFT_DOWN.store(true, Ordering::Relaxed);
                        DOWN_MS.store(now_ms(), Ordering::Relaxed);
                        DOWN_X.store(pt.x, Ordering::Relaxed);
                        DOWN_Y.store(pt.y, Ordering::Relaxed);
                        log(&format!("polled press {},{}", pt.x, pt.y));
                        let _ = PostMessageW(ov, WM_RAW_DOWN, WPARAM(pt.x as u32 as usize), LPARAM(pt.y as isize));
                    }
                } else if armed {
                    RAW_LEFT_DOWN.store(false, Ordering::Relaxed);
                    let near = (pt.x - ARM_X.load(Ordering::Relaxed)).abs() < 12 && (pt.y - ARM_Y.load(Ordering::Relaxed)).abs() < 12;
                    let _ = PostMessageW(ov, WM_RAW_UP, WPARAM(near as usize), LPARAM(0));
                }
            } else if !down && (pt.x - last.x).abs() + (pt.y - last.y).abs() >= 3 {
                last = pt;
                let h = GetAncestor(WindowFromPoint(pt), GA_ROOT);
                if !h.0.is_null() && (armed || (shell::window_pid(h) != std::process::id() && in_corner_zone(h, pt.x, pt.y))) {
                    let _ = PostMessageW(ov, WM_RAW_MOVE, WPARAM(pt.x as u32 as usize), LPARAM(pt.y as isize));
                }
            }
            std::thread::sleep(Duration::from_millis(8));
        }
        POLLER_ALIVE.store(false, Ordering::SeqCst);
    });
    if spawned.is_err() {
        POLLER_ALIVE.store(false, Ordering::SeqCst);
    }
}

fn start_raw_input() {
    if RAW_TID.load(Ordering::SeqCst) != 0 {
        return;
    }
    RAW_RUNNING.store(true, Ordering::SeqCst);
    let _ = std::thread::Builder::new().name("genie-input".into()).spawn(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(raw_proc), hInstance: hinst.into(), lpszClassName: w!("MacDockGenieInput"), ..Default::default() };
        RegisterClassW(&wc);
        // a plain window, never shown: message-only windows get no raw input, hidden ones do
        let Ok(h) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("MacDockGenieInput"), w!("MacDock Genie input"), WS_POPUP, 0, 0, 1, 1, HWND::default(), HMENU::default(), hinst, None) else {
            return;
        };
        RAW_HWND.store(h.0 as isize, Ordering::SeqCst);
        RAW_TID.store(GetCurrentThreadId(), Ordering::SeqCst);
        if RAW_RUNNING.load(Ordering::SeqCst) {
            register_raw_input(true);
            start_button_watch();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                DispatchMessageW(&msg);
            }
        }
        let _ = DestroyWindow(h);
        // a pause/resume may already have started the next thread: leave its globals alone
        let _ = RAW_HWND.compare_exchange(h.0 as isize, 0, Ordering::SeqCst, Ordering::SeqCst);
        let _ = RAW_TID.compare_exchange(GetCurrentThreadId(), 0, Ordering::SeqCst, Ordering::SeqCst);
    });
}

fn stop_raw_input() {
    RAW_RUNNING.store(false, Ordering::SeqCst);
    register_raw_input(false);
    let tid = RAW_TID.swap(0, Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe extern "system" fn overlay_proc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => return LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER => push(Ev::Genie(GenieEv::Timer(w.0))),
        WM_CAPTURED => push(Ev::Genie(GenieEv::Captured)),
        WM_RESTORE_READY => push(Ev::Genie(GenieEv::RestoreReady(w.0 as u64))),
        WM_RAW_DOWN => push(Ev::Genie(GenieEv::Down(w.0 as u32 as i32, l.0 as i32))),
        WM_RAW_UP => push(Ev::Genie(GenieEv::Up(w.0 != 0))),
        WM_RAW_MOVE => push(Ev::Genie(GenieEv::Hover(w.0 as u32 as i32, l.0 as i32))),
        WM_DISPLAYCHANGE => push(Ev::Genie(GenieEv::Display)),
        WM_DPICHANGED => return LRESULT(0), // we place ourselves in pixels
        _ => {}
    }
    DefWindowProcW(h, msg, w, l)
}

fn create_overlay() -> HWND {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW { lpfnWndProc: Some(overlay_proc), hInstance: hinst.into(), lpszClassName: w!("MacDockGenie"), ..Default::default() };
        RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            w!("MacDockGenie"), w!("MacDock Genie"), WS_POPUP, 0, 0, 1, 1, HWND::default(), HMENU::default(), hinst, None,
        )
        .unwrap()
    }
}

// ------------------------------------------------------------------ the genie

struct Anim {
    /// the windows animating together, back to front (the last one is the window in front)
    items: Vec<Item>,
    icon: R,
    restore: bool,
    duration: f64, // of one window; the whole set takes `duration` plus the last one's delay
    frame: u32,
    start: Instant,
    /// (first, last) refresh time of the motion on the DWM clock; None falls back to `start`
    vsync: Option<(f64, f64)>,
    started: Then,
    done: Then,
    finished: Option<Instant>,
    /// restore: when the windows were first seen out of the dock
    shown: Option<Instant>,
    stats: Stats,
}

/// One window in an animation: its snapshot, where it sits, and how long after the start it begins to move.
struct Item {
    h: isize,
    img: Arc<Pixmap>,
    win: R,
    delay: f64,
}

/// Several windows of an app minimizing or restoring together set off one after another by this much, so
/// they pour into the icon (or out of it) in a cascade instead of as one lump.
const STAGGER: f64 = 0.05;

/// Frame timing of one animation, written to genie.log when it ends.
#[derive(Default)]
struct Stats {
    last: Option<Instant>,
    frames: u32,
    gap_sum: f64,
    gap_max: f64,
    raster: f64,
    present: f64,
}

/// A restore waiting for its persisted snapshots to be read and decoded off the UI thread.
struct RestoreJob {
    id: u64,
    front: isize,
    order: Vec<isize>,
    icon: R,
    then: Then,
    /// snapshots already in memory when the click came
    have: Vec<(isize, Snap)>,
    /// the worker fills this and posts WM_RESTORE_READY with `id`
    slot: Arc<Mutex<Option<Vec<(isize, Snap)>>>>,
}

pub struct Genie {
    hwnd: HWND,
    snaps: HashMap<isize, Snap>,
    capture: Option<(isize, R, Arc<Mutex<Option<Pixmap>>>)>,
    pending: Vec<(Instant, isize)>,
    anim: Option<Anim>,
    restore_job: Option<RestoreJob>,
    restore_seq: u64,
    armed: Option<(isize, Arc<Pixmap>, R, Instant)>, // snapshot drawn into the hidden overlay, and when
    /// when the pointer was last checked for resting on a minimize button, and where it rested meanwhile
    hover_at: Option<Instant>,
    hover_wait: Option<(i32, i32)>,
    /// a learned min-button cell is waiting out its rest (and a fresh picture) before the cover goes up
    cell_wait: Option<Instant>,
    surface: Option<(Surface, R)>, // CPU path: pixels and where they map on screen
    gpu: Option<Gpu>,
    gpu_area: Option<R>, // GPU path: where the overlay sits on screen
    gpu_tried: bool,
    original_min_animate: Option<bool>,
    paused: bool,
    stores: u32,
    /// (minimize, restore) length in seconds, from the settings
    pub secs: (f64, f64),
    /// Stacking of minimized windows, from when they went into the dock: higher was further in front. A
    /// restore brings them back in this order, so the overlay and the real windows agree on what is on top.
    stack: HashMap<isize, u64>,
    stack_seq: u64,
    /// the windows of the last dock minimize, already placed in `stack` (their own minimize events follow)
    stack_batch: Vec<isize>,
    /// min-button cells learned from earlier minimizes, by process id (see cells_file)
    cells: HashMap<u32, (f64, f64)>,
}

impl Genie {
    pub fn new() -> Genie {
        let hwnd = create_overlay();
        OVERLAY.store(hwnd.0 as isize, Ordering::Relaxed);
        Genie {
            hwnd, snaps: HashMap::new(), capture: None, pending: Vec::new(), anim: None, restore_job: None, restore_seq: 0, armed: None, hover_at: None, hover_wait: None, cell_wait: None, surface: None,
            gpu: None, gpu_area: None, gpu_tried: false, original_min_animate: None, paused: false, stores: 0,
            secs: (0.56, 0.5), stack: HashMap::new(), stack_seq: 0, stack_batch: Vec::new(), cells: load_cells(),
        }
    }

    pub fn start(&mut self) {
        // Windows' own minimize animation would fight ours
        self.original_min_animate = Some(read_min_animate().unwrap_or(true));
        set_min_animate(false);
        self.clean_persisted();
        start_raw_input();
        // picture what is already in front: otherwise the first six seconds after launch have no snapshot, and
        // a minimize in them has nothing to animate (and the first hover would grab the screen on the UI thread)
        self.capture(unsafe { GetForegroundWindow() }, false);
        unsafe {
            SetTimer(self.hwnd, TIMER_CAPTURE, 6000, None);
        }
    }

    pub fn stop(&mut self) {
        stop_raw_input();
        if let Some(on) = self.original_min_animate.take() {
            set_min_animate(on);
        }
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }

    pub fn busy(&self) -> bool {
        self.anim.is_some()
    }

    /// A frame is drawn into the hidden overlay and may be on screen: the frame loop must keep running so the
    /// cover is taken down as soon as its window moves, closes or is minimized.
    pub fn covering(&self) -> bool {
        self.armed.is_some()
    }

    /// Game mode: no mouse hook in the input path, no screen captures, drop what can be captured again.
    pub fn pause(&mut self, on: bool) {
        if on == self.paused {
            return;
        }
        self.paused = on;
        unsafe {
            if on {
                stop_raw_input();
                let _ = KillTimer(self.hwnd, TIMER_CAPTURE);
                self.disarm();
                self.snaps.retain(|&k, _| IsIconic(hwnd_of(k)).as_bool());
                self.surface = None;
                self.gpu = None; // no GPU memory held while a game runs
                self.gpu_area = None;
                self.gpu_tried = false;
            } else {
                start_raw_input();
                SetTimer(self.hwnd, TIMER_CAPTURE, 6000, None);
            }
        }
    }

    // -------------------------------------------------------------- snapshots

    /// Off the UI thread unless `sync` (the dock or a minimize button is about to minimize it).
    fn capture(&mut self, h: HWND, sync: bool) {
        unsafe {
            if self.paused || h.0.is_null() || self.anim.is_some() || (self.capture.is_some() && !sync) || !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
                return;
            }
        }
        if shell::window_pid(h) == std::process::id() {
            return;
        }
        let Some(r) = window_rect(h) else { return };
        let rect = R { x: r.left as f64, y: r.top as f64, w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64 };
        if sync {
            if let Some(img) = grab(r, SNAP_W) {
                self.store(h.0 as isize, img, rect);
            }
            return;
        }
        let slot = Arc::new(Mutex::new(None));
        let out = slot.clone();
        let ov = self.hwnd.0 as isize;
        let rr = (r.left, r.top, r.right, r.bottom);
        if std::thread::Builder::new()
            .name("snapshot".into())
            .spawn(move || {
                let img = grab(RECT { left: rr.0, top: rr.1, right: rr.2, bottom: rr.3 }, SNAP_W);
                if let Ok(mut g) = out.lock() {
                    *g = img;
                }
                unsafe {
                    let _ = PostMessageW(hwnd_of(ov), WM_CAPTURED, WPARAM(0), LPARAM(0));
                }
            })
            .is_ok()
        {
            self.capture = Some((h.0 as isize, rect, slot));
        }
    }

    fn captured(&mut self) {
        let Some((h, rect, slot)) = self.capture.take() else { return };
        let Some(img) = slot.lock().ok().and_then(|mut g| g.take()) else { return };
        let img = Arc::new(img);
        if self.armed.as_ref().is_some_and(|a| a.0 == h && a.2 == rect) {
            // the armed frame got a fresher picture: swap it in where it stands (it may already be on screen)
            self.armed = Some((h, img.clone(), rect, Instant::now()));
            if !self.paused {
                self.snaps.insert(h, Snap { img: img.clone(), rect, at: Instant::now() });
                self.stores += 1;
                self.prune();
            }
            if self.anim.is_none() {
                self.draw(&img, rect, rect, 0.0);
            }
            return;
        }
        self.store_img(h, img, rect);
    }

    fn store(&mut self, h: isize, img: Pixmap, rect: R) {
        self.store_img(h, Arc::new(img), rect);
    }

    fn store_img(&mut self, h: isize, img: Arc<Pixmap>, rect: R) {
        if self.paused {
            return;
        }
        self.snaps.insert(h, Snap { img, rect, at: Instant::now() });
        self.stores += 1;
        self.prune();
    }

    /// A minimized window can't be captured again, so its snapshot is the only way to animate it back: keep
    /// those (the newest in memory, all on disk) and evict only snapshots of windows still on screen.
    fn prune(&mut self) {
        let gone: Vec<isize> = self.snaps.keys().copied().filter(|&k| !unsafe { IsWindow(hwnd_of(k)) }.as_bool()).collect();
        for k in gone {
            self.snaps.remove(&k);
            forget(k);
        }
        for want_iconic in [false, true] {
            let mut v: Vec<(isize, Instant)> = self
                .snaps
                .iter()
                .filter(|(&k, _)| unsafe { IsIconic(hwnd_of(k)) }.as_bool() == want_iconic)
                .map(|(&k, s)| (k, s.at))
                .collect();
            let (max, budget) = if want_iconic { (MAX_MINIMIZED, SNAP_BYTES_MINIMIZED) } else { (MAX_SNAPS, SNAP_BYTES_ON_SCREEN) };
            v.sort_by_key(|x| std::cmp::Reverse(x.1)); // newest first
            if !want_iconic {
                for (k, _) in v.iter().skip(1) {
                    if let Some(s) = self.snaps.get_mut(k).filter(|s| s.img.width() >= OLD_SNAP_W * 2) {
                        s.img = Arc::new(crate::gfx::shrink((*s.img).clone(), OLD_SNAP_W));
                    }
                }
            }
            let mut used = 0usize;
            for (i, (k, _)) in v.iter().enumerate() {
                used += self.snaps.get(k).map_or(0, |s| s.img.data().len());
                if i > 0 && (i >= max || used > budget) {
                    self.snaps.remove(k);
                }
            }
        }
    }

    // ---------- snapshots on disk, so minimized windows still animate back after a restart (same files as C#)

    fn persist(&self, h: HWND, s: &Snap) {
        let pid = shell::window_pid(h);
        let r = s.rect;
        let hv = h.0 as isize;
        let file = format!("{}\\{hv}_{pid}_{}_{}_{}_{}.png", snap_dir(), r.x as i32, r.y as i32, r.w as i32, r.h as i32);
        let img = s.img.clone();
        let _ = std::thread::Builder::new().name("persist".into()).spawn(move || {
            let _ = std::fs::create_dir_all(snap_dir());
            forget(hv);
            if !crate::gfx::save_png(&file, img.width(), img.height(), img.data()) {
                log(&format!("could not save {file}"));
            }
        });
    }

/// Snapshot of a minimized window from disk (the hwnd may have been reused: the pid must still match).
/// Runs on the snapshot-load worker: directory scan + WIC decode must not block the frame loop.
fn load_persisted(h: HWND) -> Option<Snap> {
        let hv = h.0 as isize;
        for f in snap_files(hv) {
            let name = f.file_stem()?.to_string_lossy().into_owned();
            let p: Vec<&str> = name.split('_').collect();
            if p.len() != 6 {
                continue;
            }
            let n: Vec<f64> = p[2..].iter().filter_map(|s| s.parse().ok()).collect();
            if n.len() != 4 || p[1].parse::<u32>().ok() != Some(shell::window_pid(h)) {
                continue;
            }
            let img = crate::gfx::image_file(&f.to_string_lossy(), 4096)?;
            return Some(Snap { img: Arc::new(img), rect: R { x: n[0], y: n[1], w: n[2], h: n[3] }, at: Instant::now() });
        }
        None
    }

    /// On start: delete snapshots of windows that are gone or no longer minimized.
    fn clean_persisted(&self) {
        let Ok(dir) = std::fs::read_dir(snap_dir()) else { return };
        for f in dir.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let p: Vec<&str> = name.trim_end_matches(".png").split('_').collect();
            let keep = p.len() == 6
                && match (p[0].parse::<isize>(), p[1].parse::<u32>()) {
                    (Ok(h), Ok(pid)) => {
                        let live = unsafe { IsWindow(hwnd_of(h)).as_bool() && IsIconic(hwnd_of(h)).as_bool() };
                        live && shell::window_pid(hwnd_of(h)) == pid
                    }
                    _ => false,
                };
            if !keep {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }

    // -------------------------------------------------------------- playing

    /// Make sure the surface covers `area` (screen pixels).
    fn ensure_surface(&mut self, area: R) {
        let area = area.grow(MARGIN_MAX); // room for the shadows
        if !self.gpu_tried {
            self.gpu_tried = true;
            match Gpu::new() {
                Ok(g) => self.gpu = Some(g),
                Err(e) => log(&format!("GPU genie unavailable, using the CPU: {e}")),
            }
        }
        if let Some(g) = self.gpu.as_mut() {
            if let Some(r) = &self.gpu_area {
                if r.x <= area.x && r.y <= area.y && r.right() >= area.right() && r.bottom() >= area.bottom() {
                    return;
                }
            }
            let a = R { x: area.x.floor(), y: area.y.floor(), w: area.w.ceil() + 2.0, h: area.h.ceil() + 2.0 };
            match g.set_area(a.x as i32, a.y as i32, a.w as u32, a.h as u32) {
                Ok(()) => {
                    self.gpu_area = Some(a);
                    return;
                }
                Err(e) => self.gpu_failed(&e),
            }
        }
        if let Some((_, r)) = &self.surface {
            if r.x <= area.x && r.y <= area.y && r.right() >= area.right() && r.bottom() >= area.bottom() {
                return;
            }
        }
        let a = R { x: area.x.floor(), y: area.y.floor(), w: area.w.ceil() + 2.0, h: area.h.ceil() + 2.0 };
        self.surface = Surface::new(a.w as u32, a.h as u32).map(|s| (s, a));
    }

    /// Render the mesh at progress p and push only its bounding box to the overlay.
    /// The GPU path broke (device lost, driver reset…): continue on the CPU from here on.
    fn gpu_failed(&mut self, e: &windows::core::Error) {
        log(&format!("GPU genie failed, falling back to the CPU: {e}"));
        let visible = self.gpu.as_ref().is_some_and(|g| unsafe { IsWindowVisible(g.hwnd).as_bool() });
        self.gpu = None;
        if let Some(a) = self.gpu_area.take() {
            self.surface = Surface::new(a.w as u32, a.h as u32).map(|s| (s, a));
        }
        if visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }

    /// The window that shows the animation: the GPU overlay when that path works, else the layered one.
    fn overlay(&self) -> HWND {
        self.gpu.as_ref().map_or(self.hwnd, |g| g.hwnd)
    }

    /// Returns (raster ms, present ms); on the GPU path both are CPU time spent submitting.
    fn draw(&mut self, img: &Arc<Pixmap>, win: R, icon: R, p: f64) -> (f64, f64) {
        self.draw_set(&[(img, win, p)], icon, 1.0)
    }

    /// Draw several windows at their own progress, back to front, all faded by `alpha`. The CPU fallback only
    /// draws the last (front) one: its rasterizer owns whole lines.
    fn draw_set(&mut self, set: &[(&Arc<Pixmap>, R, f64)], icon: R, alpha: f64) -> (f64, f64) {
        let Some(&(img, win, p)) = set.last() else { return (0.0, 0.0) };
        if let (Some(g), Some(a)) = (self.gpu.as_mut(), self.gpu_area) {
            let t0 = Instant::now();
            let looks: Vec<Look> = set.iter().map(|&(_, w, _)| look_of(w)).collect();
            let rows: Vec<Vec<(f64, f64, f64)>> =
                set.iter().zip(&looks).map(|(&(_, w, p), k)| shape(w.grow(k.margin as f64), icon, p)).collect();
            let meshes: Vec<(&Arc<Pixmap>, &[(f64, f64, f64)], Look)> =
                set.iter().zip(&rows).zip(&looks).map(|((&(i, _, _), r), &k)| (i, r.as_slice(), k)).collect();
            match g.draw_many(&meshes, (a.x, a.y), alpha as f32) {
                Ok(()) => return (0.0, t0.elapsed().as_secs_f64() * 1e3),
                Err(e) => self.gpu_failed(&e),
            }
        }
        let rows = shape(win, icon, p);
        let Some((sf, area)) = self.surface.as_mut() else { return (0.0, 0.0) };
        let (mut l, mut r) = (f64::MAX, f64::MIN);
        for &(a, b, _) in &rows {
            l = l.min(a);
            r = r.max(b);
        }
        let (t, b) = (rows[0].2, rows[ROWS].2);
        // bounding box in surface pixels, one pixel of slack for the antialiased edges
        let x0 = ((l - area.x).floor() as i32 - 1).clamp(0, sf.w as i32);
        let y0 = ((t - area.y).floor() as i32 - 1).clamp(0, sf.h as i32);
        let x1 = ((r - area.x).ceil() as i32 + 1).clamp(0, sf.w as i32);
        let y1 = ((b - area.y).ceil() as i32 + 1).clamp(0, sf.h as i32);
        let (bw, bh) = ((x1 - x0).max(1), (y1 - y0).max(1));
        let stride = sf.w as usize;
        let start = (y0 as usize * stride + x0 as usize) * 4;
        let bytes = sf.bytes();
        let t0 = Instant::now();
        if start < bytes.len() {
            raster(&mut bytes[start..], stride, area.x + x0 as f64, area.y + y0 as f64, bw as usize, bh as usize, &rows, img);
        }
        let t1 = Instant::now();
        let a8 = (alpha.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        sf.present_part_alpha(self.hwnd, ((area.x as i32) + x0, (area.y as i32) + y0), (x0, y0), bw, bh, a8);
        ((t1 - t0).as_secs_f64() * 1e3, t1.elapsed().as_secs_f64() * 1e3)
    }

    fn hide_overlay(&mut self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            if let Some(g) = self.gpu.as_mut() {
                let _ = ShowWindow(g.hwnd, SW_HIDE);
                g.release_texture();
                g.release_buffers();
            }
        }
        self.gpu_area = None; // set_area rebuilds the buffers for the next animation
        self.surface = None;
    }

    /// The left button went down. If it went down on a window's minimize button, this puts the snapshot that
    /// hovering already drew on screen at once: the click still lasts many frames, so the overlay is composed
    /// long before the release can minimize the window. Revealing it on the release instead raced the app's
    /// minimize and showed the desktop for a frame now and then.
    fn maybe_arm(&mut self, x: i32, y: i32) {
        if self.anim.is_some() || self.paused {
            return;
        }
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_DISARM); // this press supersedes an earlier one
            let pt = POINT { x, y };
            let h = GetAncestor(WindowFromPoint(pt), GA_ROOT);
            if h.0.is_null() {
                log(&format!("press {x},{y}: no window under the pointer"));
                self.disarm();
                return;
            }
            if shell::window_pid(h) == std::process::id() {
                self.disarm();
                return;
            }
            // the raw sink and the key poller can both report the same press; if the first one already put the
            // frame on screen this is it again, and there is nothing left to test
            if REVEALED.load(Ordering::Acquire) && self.armed.as_ref().is_some_and(|a| a.0 == h.0 as isize) {
                // the frame is already up; still remember where the press was, or a release a few pixels from
                // the hover point looks like a drag off the button and drops the cover
                ARM_X.store(x, Ordering::Relaxed);
                ARM_Y.store(y, Ordering::Relaxed);
                return;
            }
            let ht = hit_test(h, x, y);
            if class_of(h) == "Tauri Window" {
                let r = window_rect(h);
                log(&format!(
                    "tauri press ht={ht} {}x{} dx={} dy={} zone={}",
                    r.map_or(0, |r| r.right - r.left),
                    r.map_or(0, |r| r.bottom - r.top),
                    r.map_or(0, |r| r.right - x),
                    r.map_or(0, |r| y - r.top),
                    in_corner_zone(h, x, y),
                ));
            }
            // ht == 0: the window refused to answer (an elevated app under UIPI, or a hung one); in the caption
            // corner that is as good as a button there, and the frame guard drops a wrong cover at once
            let learned = ht != HTMINBUTTON && (cell_hit(&self.cells, h, x, y) || min_guess(h, x, y) || (ht == 0 && in_corner_zone(h, x, y)));
            if ht != HTMINBUTTON && !learned {
                // a press in the caption corner that is not a native minimize button: leave a trace, so apps
                // that draw their own title bar (Chromium, Electron) can be recognised from genie.log
                if in_corner_zone(h, x, y) {
                    let style = GetWindowLongW(h, GWL_STYLE) as u32;
                    let r = window_rect(h);
                    log(&format!(
                        "press corner ht={ht} caption={} pid={} {}x{} dx={} dy={}",
                        style & WS_CAPTION.0 != 0,
                        shell::window_pid(h),
                        r.map_or(0, |r| r.right - r.left),
                        r.map_or(0, |r| r.bottom - r.top),
                        r.map_or(0, |r| r.right - x),
                        r.map_or(0, |r| y - r.top),
                    ));
                }
                self.disarm();
                return;
            }
            self.arm(h, x, y, if learned { "cell-press" } else { "press" }, true, true);
        }
    }

    /// Arm `h` for the minimize button at (x, y): draw the window's picture into the hidden overlay, already
    /// covering the strip at the bottom of its monitor where the dock's icon sits, and — when the button just
    /// went down — show it at once. The click lasts many frames, so the overlay is composed long before the
    /// release can minimize the window; the animation never moves or resizes a visible overlay either (that
    /// showed the old picture shifted, with the desktop behind it, for a frame).
    fn arm(&mut self, h: HWND, x: i32, y: i32, why: &str, reveal: bool, eager: bool) {
        let key = h.0 as isize;
        let t0 = Instant::now();
        // the release is compared with the point the button went down at, however this arm ends
        ARM_X.store(x, Ordering::Relaxed);
        ARM_Y.store(y, Ordering::Relaxed);
        let Some(rect) = window_rect(h).map(|r| R { x: r.left as f64, y: r.top as f64, w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64 }) else { return };
        if self.armed.as_ref().is_some_and(|a| a.0 == key && a.2 == rect) {
            if reveal {
                // already drawn (the pointer rested on the button): the press only has to show it, never
                // re-grab — that would drop the cover for a few frames right when the window is about to go
                self.reveal(why);
            }
            return;
        }
        self.disarm();
        // a picture this fresh is used as it is. Otherwise the window itself is read (PrintWindow, ~20 ms); a
        // screen copy costs hundreds of ms on a maximized window, which a click does not have, so that one is
        // left to a worker that redraws into the overlay when it lands (captured()).
        let fresh = self.snaps.get(&key).is_some_and(|s| s.rect == rect && s.at.elapsed() < Duration::from_millis(1000));
        if !fresh {
            let have = self.snaps.get(&key).is_some_and(|s| s.rect == rect);
            let r = RECT { left: rect.x as i32, top: rect.y as i32, right: rect.right() as i32, bottom: rect.bottom() as i32 };
            match grab_window(h, r) {
                Some(img) => self.store(key, img, rect),
                None => {
                    self.capture(h, false);
                    if !have {
                        return; // nothing drawn yet: the minimize uses whatever the worker brings
                    }
                }
            }
        }
        let Some(s) = self.snaps.get(&key) else { return };
        let (img, srect) = (s.img.clone(), s.rect);
        let age = s.at.elapsed().as_secs_f64() * 1e3;
        if blank_picture(&img) {
            // the window has not painted (a just-started app, a white flash): covering it would make it look
            // blank for as long as the cover stays, so leave it alone and look again shortly
            log(&format!("arm ({why}): picture not painted yet"));
            self.capture(h, false);
            return;
        }
        self.ensure_surface(srect.union(&dock_band(srect)));
        self.draw(&img, srect, srect, 0.0);
        self.armed = Some((key, img, srect, Instant::now()));
        REVEALED.store(false, Ordering::Relaxed);
        // the order matters: the input thread reads ARMED_FOR, and must not see it before the frame is drawn
        ARMED_FOR.store(key, Ordering::Release);
        log(&format!("arm ({why}) {:.0}x{:.0} in {:.0} ms, snapshot {age:.0} ms old{}", srect.w, srect.h, t0.elapsed().as_secs_f64() * 1e3, if age < 1000.0 { "" } else { " (stale)" }));
        // a cover this stale would visibly jump the window while merely hovering it; the press still reveals it
        if reveal && (eager || age < 1200.0) {
            self.reveal(why);
        }
    }

    /// Put the armed frame on screen. This runs on the UI thread — the overlay's own thread — so the show takes
    /// effect now instead of queueing behind a frame of DwmFlush; the press leaves the compositor the whole
    /// click to pick the frame up before the window can minimize.
    fn reveal(&mut self, why: &str) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_DISARM); // this cover supersedes any earlier click's countdown
            // a window that is itself topmost (Task Manager, an always-on-top player) must not stay above the
            // cover, and set_area only raises when the surface has to grow
            let _ = SetWindowPos(self.overlay(), HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            let _ = ShowWindow(self.overlay(), SW_SHOWNOACTIVATE);
        }
        REVEALED.store(true, Ordering::Release);
        REVEAL_MS.store(now_ms(), Ordering::Release);
        log(&format!("reveal ({why})"));
    }

    /// The pointer moved (throttled): while it rests on a minimize button, arm at once, so even the fastest
    /// click finds the frame ready. Cheap checks first; the cross-process hit test runs a few times a second at
    /// most, and only near a caption's right end where the button lives.
    fn hover(&mut self, x: i32, y: i32) {
        if self.anim.is_some() || self.paused {
            return;
        }
        if self.hover_at.is_some_and(|t| t.elapsed() < Duration::from_millis(60)) {
            // too soon for another hit test: remember the point and run it once the throttle is over, so the
            // place the pointer came to rest is always looked at (no move follows a resting pointer)
            self.hover_wait = Some((x, y));
            unsafe {
                SetTimer(self.hwnd, TIMER_HOVER, 60, None);
            }
            return;
        }
        unsafe {
            let pt = POINT { x, y };
            let h = GetAncestor(WindowFromPoint(pt), GA_ROOT);
            if h.0.is_null() || IsIconic(h).as_bool() || shell::window_pid(h) == std::process::id() {
                if self.armed.is_some() && now_ms() >= HOLD_MS.load(Ordering::Relaxed) {
                    self.disarm(); // the pointer went somewhere else (our own dock, or nothing): drop the cover
                }
                return;
            }
            let key = h.0 as isize;
            let inside = in_corner_zone(h, x, y);
            let armed_key = self.armed.as_ref().map(|a| a.0);
            // a release on the button just happened: keep the cover until the app gets around to minimizing
            let holding = now_ms() < HOLD_MS.load(Ordering::Relaxed);
            if armed_key == Some(key) {
                // no hit test while the frame is ready: that would be a cross-process call on every move.
                // Leaving the whole corner, or pressing anywhere else, takes the cover away.
                if !inside && !holding {
                    self.disarm();
                }
                return;
            }
            if armed_key.is_some() {
                if !holding {
                    self.disarm(); // armed for another window: that cover is spent
                }
                return;
            }
            if !inside {
                return;
            }
            self.hover_at = Some(Instant::now());
            self.hover_wait = None;
            // a min button learned from an earlier minimize: the app minimized before our press reached it (or
            // draws its own title bar). The frame is drawn now; a short rest reveals it, so a pointer merely
            // passing over on its way to the maximize or close button does not freeze the window.
            let ht = hit_test(h, x, y);
            // a learned cell or a real caption button is exact, so a short rest is enough (a click usually comes
            // 100-300 ms after the pointer arrives); the standard-cell guess covers the whole third button and
            // waits longer so a pointer passing over it does not freeze the window
            let exact = cell_hit(&self.cells, h, x, y) || ht == HTMINBUTTON;
            let guess = min_guess(h, x, y) || ht == 0;
            if exact || guess {
                self.arm(h, x, y, if exact { "cell" } else { "guess" }, false, false);
                self.cell_wait = Some(Instant::now());
                SetTimer(self.hwnd, TIMER_CELL, if exact { 70 } else { 120 }, None);
            }
        }
    }

    fn disarm(&mut self) {
        ARMED_FOR.store(0, Ordering::Relaxed);
        REVEALED.store(false, Ordering::Relaxed);
        REVEAL_MS.store(0, Ordering::Relaxed);
        self.cell_wait = None;
        HOLD_MS.store(0, Ordering::Relaxed);
        if self.armed.take().is_some() && self.anim.is_none() {
            self.hide_overlay();
        }
    }

    /// One window; both rects in screen pixels. False if the overlay is busy.
    fn play(&mut self, img: Arc<Pixmap>, win: R, icon: R, restore: bool, started: Then, done: Then, immediate: bool) -> bool {
        self.play_set(vec![Item { h: 0, img, win, delay: 0.0 }], icon, restore, started, done, immediate)
    }

    /// Several windows, back to front. Minimizing, the front one leaves first; restoring, it arrives last, so
    /// it ends up on top. `immediate`: the window is already going (a title-bar minimize), so the motion starts
    /// at once instead of waiting for our first frame to be composed.
    fn play_set(&mut self, mut items: Vec<Item>, icon: R, restore: bool, started: Then, done: Then, immediate: bool) -> bool {
        if items.is_empty() {
            return false;
        }
        if self.anim.as_ref().is_some_and(|a| a.finished.is_some()) {
            // the last one is only dissolving into its window: cut that short rather than skip this one
            self.anim = None;
            self.hide_overlay();
        }
        if self.anim.is_some() {
            return false;
        }
        let n = items.len();
        for (i, it) in items.iter_mut().enumerate() {
            it.delay = STAGGER * if restore { i } else { n - 1 - i } as f64;
        }
        // the armed frame is already on screen (its release put it there): skip the frames that wait for our
        // first frame to be composed, so the motion starts at once. A dock minimize that merely shares the
        // snapshot with an armed frame was never revealed, so it still waits for its first frame.
        let front = items.last().unwrap();
        HOLD_MS.store(0, Ordering::Relaxed); // the minimize came: the countdown is over
        let revealed = REVEALED.swap(false, Ordering::Acquire);
        let reveal_ms = REVEAL_MS.swap(0, Ordering::Acquire);
        let prepared = n == 1 && revealed && self.armed.as_ref().is_some_and(|a| Arc::ptr_eq(&a.1, &front.img));
        self.armed = None;
        ARMED_FOR.store(0, Ordering::Relaxed);
        let area = items.iter().fold(icon, |a, it| a.union(&it.win));
        self.ensure_surface(area);
        let p0 = if restore { 1.0 } else { 0.0 };
        let set: Vec<(&Arc<Pixmap>, R, f64)> = items.iter().map(|it| (&it.img, it.win, p0)).collect();
        self.draw_set(&set, icon, 1.0);
        unsafe {
            let _ = SetWindowPos(self.overlay(), HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            let _ = ShowWindow(self.overlay(), SW_SHOWNOACTIVATE);
        }
        if prepared || immediate {
            let ahead = if reveal_ms == 0 { "never".to_string() } else { format!("{} ms", now_ms().saturating_sub(reveal_ms)) };
            log(&format!("{} {}x{:.0} starts at once (prepared={prepared} revealed={revealed}, armed frame {ahead} before)", if restore { "restore" } else { "minimize" }, area.w, area.h));
        }
        self.anim = Some(Anim {
            items, icon, restore, duration: if restore { self.secs.1 } else { self.secs.0 }, frame: if prepared || immediate { 2 } else { 0 },
            start: Instant::now(), vsync: None, started, done, finished: None, shown: None, stats: Stats::default(),
        });
        true
    }

    /// Called once per display frame while busy. Frame 1: our first frame is on screen; frame 3: it has been
    /// composed, so the real window may now vanish under it and the motion starts.
    pub fn frame(&mut self) {
        // a cover put up for a button that was only a guess (or a click that turned out to be a caption drag,
        // a maximize or a close) must go the moment the window moves, resizes or disappears
        // ...but only while the button is still down: a window that starts minimizing also changes its rect,
        // and dropping the cover then would expose exactly the frame this is all about hiding
        let stale = match &self.armed {
            Some((k, _, r, _)) => match window_rect(hwnd_of(*k)) {
                None => true, // gone (closed)
                Some(b) => {
                    // IsWindowVisible stays true for a window that is minimizing (WS_VISIBLE stays set), so the
                    // cover survives the frames between its MINIMIZESTART and our animation; a window hidden to
                    // the tray reports false and drops the cover at once
                    if !unsafe { IsWindowVisible(hwnd_of(*k)).as_bool() } {
                        true
                    } else {
                        let moved = R { x: b.left as f64, y: b.top as f64, w: (b.right - b.left) as f64, h: (b.bottom - b.top) as f64 } != *r;
                        moved && unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000 != 0 }
                    }
                }
            },
            None => false,
        };
        if stale && now_ms() >= HOLD_MS.load(Ordering::Relaxed) {
            self.disarm();
        }
        let Some(mut a) = self.anim.take() else { return };
        if let Some(f) = a.finished {
            if !a.restore {
                self.hide_overlay(); // already inside the icon
                return;
            }
            // wait (without blocking) until the window is out of the dock, let it paint, then dissolve
            if a.shown.is_none() {
                let out = a.items.iter().all(|it| it.h == 0 || unsafe { !IsIconic(hwnd_of(it.h)).as_bool() });
                if out || f.elapsed().as_secs_f64() > RESTORE_WAIT_MAX {
                    a.shown = Some(Instant::now());
                }
            }
            let fade = a.shown.map_or(-1.0, |s| s.elapsed().as_secs_f64() - RESTORE_PAINT);
            if fade >= RESTORE_FADE {
                self.hide_overlay();
                return;
            }
            if fade > 0.0 {
                let set: Vec<(&Arc<Pixmap>, R, f64)> = a.items.iter().map(|it| (&it.img, it.win, 0.0)).collect();
                self.draw_set(&set, a.icon, 1.0 - smooth(fade / RESTORE_FADE));
            }
            self.anim = Some(a);
            return;
        }
        a.frame += 1;
        if a.frame == 3 {
            LOOP.with(|c| c.set((0.0, 0.0, 0)));
            std::mem::replace(&mut a.started, Then::Nothing).run();
            a.start = Instant::now();
            a.vsync = next_vblank().map(|(v, _)| (v, v));
        }
        let elapsed = match (a.frame >= 3, a.vsync) {
            (false, _) => 0.0,
            (true, Some((first, last))) => match next_vblank() {
                Some((v, per)) => {
                    // never repeat or reverse a refresh step, even if DWM's clock hiccups
                    let v = if a.frame > 3 && v < last + per * 0.5 { last + per } else { v };
                    a.vsync = Some((first, v));
                    v - first
                }
                None => {
                    a.vsync = None;
                    a.start.elapsed().as_secs_f64()
                }
            },
            (true, None) => a.start.elapsed().as_secs_f64(),
        };
        let last = a.items.iter().map(|it| it.delay).fold(0.0, f64::max);
        let t = (elapsed / (a.duration + last)).min(1.0);
        let set: Vec<(&Arc<Pixmap>, R, f64)> = a
            .items
            .iter()
            .map(|it| {
                let ti = ((elapsed - it.delay) / a.duration).clamp(0.0, 1.0);
                (&it.img, it.win, if a.restore { 1.0 - ti } else { ti })
            })
            .collect();
        let (rt, pt) = self.draw_set(&set, a.icon, 1.0);
        if a.frame > 3 {
            let st = &mut a.stats;
            let now = Instant::now();
            if let Some(l) = st.last {
                let g = (now - l).as_secs_f64() * 1e3;
                st.frames += 1;
                st.gap_sum += g;
                st.gap_max = st.gap_max.max(g);
            }
            st.last = Some(now);
            st.raster += rt;
            st.present += pt;
        }
        if t >= 1.0 {
            std::mem::replace(&mut a.done, Then::Nothing).run();
            a.finished = Some(Instant::now());
            let st = &a.stats;
            if st.frames > 0 {
                let n = st.frames as f64;
                let avg = st.gap_sum / n;
                log(&format!(
                    "{} {}x {:.0}x{:.0}: {} frames, interval avg {avg:.1} ms max {:.1} ms, raster {:.2} ms, present {:.2} ms, dock {:.2} ms, flush {:.2} ms, on battery {}",
                    if a.restore { "restore" } else { "minimize" }, a.items.len(), a.items.last().map_or(0.0, |i| i.win.w), a.items.last().map_or(0.0, |i| i.win.h), st.frames, st.gap_max,
                    st.raster / (n + 1.0), st.present / (n + 1.0), LOOP.with(|c| { let (d, _, k) = c.get(); d / k.max(1) as f64 }), LOOP.with(|c| { let (_, f, k) = c.get(); f / k.max(1) as f64 }), on_battery()
                ));
            }
        }
        self.anim = Some(a);
    }

    /// A window started minimizing (title bar, keyboard, anything): fly its snapshot into the dock.
    pub fn on_minimize_start(&mut self, h: HWND, icon: R) {
        // how long after the press this started: ~0 ms means the app minimized on the press itself, which no
        // cover shown on the press can beat; a click's length means it waited for the release
        let since = now_ms().saturating_sub(DOWN_MS.load(Ordering::Acquire));
        unsafe {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let under = GetAncestor(WindowFromPoint(pt), GA_ROOT);
            log(&format!(
                "minimize start: {since} ms after the last left press, pid={} class={}, pointer {},{} over pid={} class={}",
                shell::window_pid(h),
                class_of(h),
                pt.x,
                pt.y,
                shell::window_pid(under),
                class_of(under),
            ));
        }
        ARMED_FOR.store(0, Ordering::Relaxed); // the press/release arm (if any) is spent either way
        let key = h.0 as isize;
        let in_batch = match self.stack_batch.iter().position(|&k| k == key) {
            Some(i) => {
                self.stack_batch.swap_remove(i);
                true
            }
            None => false,
        };
        if self.anim.as_ref().is_some_and(|a| a.items.iter().any(|it| it.h == key)) {
            return; // the dock minimized it as part of a set that is already flying (and saved)
        }
        // the picture must be the window as it is now: one taken before a resize would animate at the old size
        // and jump (a resized Clash Verge window did, on every minimize)
        if let Some(now) = window_rect(h).map(|r| R { x: r.left as f64, y: r.top as f64, w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64 }) {
            let matches = self.snaps.get(&key).is_some_and(|s| s.rect == now);
            if !matches {
                let rc = RECT { left: now.x as i32, top: now.y as i32, right: now.right() as i32, bottom: now.bottom() as i32 };
                if let Some(img) = grab_window(h, rc) {
                    self.snaps.insert(key, Snap { img: Arc::new(img), rect: now, at: Instant::now() });
                } else if self.snaps.contains_key(&key) {
                    log(&format!("minimize: picture is the wrong size and cannot be retaken: {}", describe(h)));
                    self.disarm();
                    return;
                }
            }
        }
        // a minimize our press path did not cover (the app acts on the press itself, or draws its own title
        // bar) teaches us where its min button is; from then on the cover goes up while the pointer rests there
        if !in_batch && !REVEALED.load(Ordering::Acquire) {
            let since = now_ms().saturating_sub(DOWN_MS.load(Ordering::Acquire));
            if DOWN_MS.load(Ordering::Relaxed) != 0 && since <= 400 {
                let r = self.snaps.get(&key).map(|s| s.rect).or_else(|| {
                    window_rect(h).map(|r| R { x: r.left as f64, y: r.top as f64, w: (r.right - r.left) as f64, h: (r.bottom - r.top) as f64 })
                });
                if let Some(r) = r {
                    let s = dpi_scale(h);
                    let dx = (r.right() - DOWN_X.load(Ordering::Relaxed) as f64) / s;
                    let dy = (DOWN_Y.load(Ordering::Relaxed) as f64 - r.y) / s;
                    if (6.0..400.0).contains(&dx) && (-4.0..120.0).contains(&dy) {
                        let pid = shell::window_pid(h);
                        self.cells.insert(pid, (dx, dy));
                        save_cells(&self.cells);
                        log(&format!("learned min button: pid={pid} dx={dx:.0} dy={dy:.0} ({since} ms after the press)"));
                    }
                }
            }
        }
        let snap = self.snaps.get_mut(&key).map(|s| {
            s.at = Instant::now();
            (s.img.clone(), s.rect)
        });
        let (img, rect) = match snap {
            Some(v) => v,
            // the frame drawn under the held button is a picture of this window: better a genie from it than
            // the window vanishing without one
            None => match self.armed.take() {
                Some(a) if a.0 == key => {
                    let (_, img, rect, _) = a;
                    self.snaps.insert(key, Snap { img: img.clone(), rect, at: Instant::now() });
                    (img, rect)
                }
                other => {
                    if other.is_some() && self.anim.is_none() {
                        self.hide_overlay(); // armed for another window: that cover is spent too
                    }
                    log(&format!("minimize without snapshot: {}", describe(h)));
                    self.disarm();
                    return;
                }
            },
        };
        if blank_picture(&img) {
            log(&format!("minimize: picture not painted, no genie: {}", describe(h)));
            self.disarm();
            return;
        }
        if let Some(s) = self.snaps.get(&key) {
            self.persist(h, s);
        }
        if !in_batch {
            self.stack_seq += 1;
            self.stack.insert(key, self.stack_seq);
        }
        if !self.play(img, rect, icon, false, Then::Nothing, Then::Nothing, true) {
            self.disarm();
        }
    }

    /// Minimize started by the dock: put the fresh snapshot on screen first, then minimize under it.
    /// Every open window of the app gets its own genie: the front one from the screen, the others (covered,
    /// at least in part) read from DWM with PrintWindow. A window that cannot be read just minimizes.
    pub fn minimize_from_dock(&mut self, h: HWND, wins: Vec<HWND>, icon: R) {
        self.capture(h, true);
        let open: Vec<HWND> = wins.iter().copied().filter(|&w| unsafe { IsWindowVisible(w).as_bool() && !IsIconic(w).as_bool() }).collect();
        let others: Vec<isize> = open.iter().filter(|&&w| w != h).map(|w| w.0 as isize).collect();
        let mut got: HashMap<isize, (Arc<Pixmap>, R)> = HashMap::new();
        if !self.paused {
            for (k, img, rect) in grab_windows(&others) {
                got.insert(k, (Arc::new(img), rect));
            }
        }
        if let Some(s) = self.snaps.get(&(h.0 as isize)) {
            got.insert(h.0 as isize, (s.img.clone(), s.rect));
        }
        // a window DWM could not give back (covered Chrome draws nothing): the snapshot from when it was last
        // in front, if it has not moved since
        for &k in &others {
            if got.contains_key(&k) {
                continue;
            }
            let Some(s) = self.snaps.get(&k) else { continue };
            let same = window_rect(hwnd_of(k)).is_some_and(|r| {
                (r.left as f64, r.top as f64, (r.right - r.left) as f64, (r.bottom - r.top) as f64) == (s.rect.x, s.rect.y, s.rect.w, s.rect.h)
            });
            if same {
                got.insert(k, (s.img.clone(), s.rect));
            }
        }
        // back to front, the window in front last
        let mut order = front_first(&open);
        order.retain(|&w| w != h);
        order.reverse();
        order.push(h);
        let mut items = Vec::new();
        for w in order {
            let k = w.0 as isize;
            if let Some((img, rect)) = got.remove(&k) {
                let snap = Snap { img: img.clone(), rect, at: Instant::now() };
                self.persist(w, &snap); // the restore reads it back if memory has let it go
                self.snaps.insert(k, snap);
                items.push(Item { h: k, img, win: rect, delay: 0.0 });
            }
        }
        self.stack_batch.clear();
        for w in front_first(&open).into_iter().rev() {
            self.stack_seq += 1;
            self.stack.insert(w.0 as isize, self.stack_seq);
            self.stack_batch.push(w.0 as isize);
        }
        self.prune();
        if !self.play_set(items, icon, false, Then::Minimize(wins.clone()), Then::Nothing, false) {
            minimize_all(&wins);
        }
    }

    /// Plays the window coming out of the dock, then restores it. Restores at once if there is no snapshot.
    /// Every minimized window of the app comes out with its own genie, the front one last (on top).
    pub fn restore(&mut self, front: HWND, minimized: Vec<HWND>, icon: R) {
        // back to front as they went into the dock (unknown ones at the back); the front one returns last and
        // gets the focus. restore_all brings them back in this same order, each on top of the one before.
        let mut order: Vec<HWND> = minimized.clone();
        if order.is_empty() {
            order.push(front);
        }
        order.sort_by_key(|w| self.stack.get(&(w.0 as isize)).copied().unwrap_or(0));
        for w in &order {
            self.stack.remove(&(w.0 as isize));
        }
        self.stack_batch.clear();
        let front = *order.last().unwrap();
        let then = Then::Restore(front, order.iter().rev().copied().collect());
        let keys: Vec<isize> = order.iter().map(|w| w.0 as isize).collect();

        // a previous restore still loading: give its memory snapshots back; its late result is ignored by id
        if let Some(old) = self.restore_job.take() {
            for (k, s) in old.have {
                self.snaps.entry(k).or_insert(s);
            }
        }

        let mut have = Vec::new();
        let mut missing = Vec::new();
        for &key in &keys {
            match self.snaps.remove(&key) {
                Some(s) => {
                    forget(key);
                    have.push((key, s));
                }
                None => missing.push(key),
            }
        }
        let id = self.restore_seq;
        self.restore_seq += 1;
        let slot = Arc::new(Mutex::new(None));
        let job = RestoreJob { id, front: front.0 as isize, order: keys, icon, then, have, slot: slot.clone() };
        if missing.is_empty() {
            self.finish_restore(job, Vec::new());
            return;
        }
        // The directory scan and PNG decode happen on this worker: restoring several windows after a restart
        // used to decode them all on the frame loop, freezing the dock for as long as the disk took.
        let out = slot;
        let ov = self.hwnd.0 as isize;
        let spawned = std::thread::Builder::new().name("snap-load".into()).spawn(move || {
            let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
            let mut got = Vec::new();
            for k in missing {
                if let Some(s) = Genie::load_persisted(hwnd_of(k)) {
                    got.push((k, s));
                }
                forget(k);
            }
            if let Ok(mut g) = out.lock() {
                *g = Some(got);
            }
            unsafe {
                let _ = PostMessageW(hwnd_of(ov), WM_RESTORE_READY, WPARAM(id as usize), LPARAM(0));
            }
        });
        self.restore_job = Some(job);
        if spawned.is_err() {
            // no worker to post the message (thread creation failed): load here, as the old path did
            let job = self.restore_job.take().unwrap();
            let have: std::collections::HashSet<isize> = job.have.iter().map(|(k, _)| *k).collect();
            let mut got = Vec::new();
            for &k in &job.order {
                if !have.contains(&k) {
                    if let Some(s) = Genie::load_persisted(hwnd_of(k)) {
                        got.push((k, s));
                    }
                    forget(k);
                }
            }
            self.finish_restore(job, got);
        }
    }

    /// Snapshots are in: build the items and play. Runs on the UI thread.
    fn finish_restore(&mut self, job: RestoreJob, loaded: Vec<(isize, Snap)>) {
        let mut got: HashMap<isize, Snap> = job.have.into_iter().collect();
        for (k, s) in loaded {
            got.insert(k, s);
        }
        let mut items = Vec::new();
        for k in &job.order {
            match got.remove(k) {
                Some(s) => items.push(Item { h: *k, img: s.img, win: s.rect, delay: 0.0 }),
                None => log(&format!("restore without snapshot: {}", describe(hwnd_of(*k)))),
            }
        }
        if items.is_empty() {
            job.then.run();
            return;
        }
        // keep the pictures: a window minimized again right after coming back has no fresh capture to take
        for it in &items {
            self.snaps.insert(it.h, Snap { img: it.img.clone(), rect: it.win, at: Instant::now() });
        }
        if !self.play_set(items, job.icon, true, Then::Nothing, job.then.clone(), false) {
            log(&format!("restore skipped, overlay busy: {}", describe(hwnd_of(job.front))));
            job.then.run();
        }
    }

    fn restore_ready(&mut self, id: u64) {
        let Some(job) = self.restore_job.take() else { return };
        if job.id != id {
            // a late worker for a restore a newer click superseded
            self.restore_job = Some(job);
            return;
        }
        let loaded = job.slot.lock().ok().and_then(|mut g| g.take()).unwrap_or_default();
        self.finish_restore(job, loaded);
    }

    pub fn on_foreground_or_moved(&mut self, h: HWND) {
        // let the window finish painting after it comes to front or stops moving
        self.pending.retain(|p| p.1 != h.0 as isize);
        self.pending.push((Instant::now() + Duration::from_millis(300), h.0 as isize));
        unsafe {
            SetTimer(self.hwnd, TIMER_PENDING, 100, None);
        }
    }

    pub fn handle(&mut self, e: GenieEv) {
        match e {
            GenieEv::Timer(TIMER_CAPTURE) => self.capture(unsafe { GetForegroundWindow() }, false),
            GenieEv::Timer(TIMER_PENDING) => {
                let now = Instant::now();
                let fg = unsafe { GetForegroundWindow() }.0 as isize;
                let due: Vec<isize> = self.pending.iter().filter(|p| p.0 <= now).map(|p| p.1).collect();
                self.pending.retain(|p| p.0 > now);
                for h in due {
                    if h == fg {
                        self.capture(hwnd_of(h), false);
                    }
                }
                if self.pending.is_empty() {
                    unsafe {
                        let _ = KillTimer(self.hwnd, TIMER_PENDING);
                    }
                }
            }
            GenieEv::Timer(TIMER_DISARM) => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_DISARM);
                }
                // no minimize after the release: take the cover away again
                if self.anim.is_none() {
                    self.disarm();
                }
            }
            GenieEv::Timer(TIMER_HOVER) => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_HOVER);
                }
                self.hover_at = None;
                if let Some((x, y)) = self.hover_wait.take() {
                    self.hover(x, y);
                }
            }
            GenieEv::Timer(TIMER_CELL) => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_CELL);
                }
                // the pointer rested on a learned button: put the frame up before any press can arrive
                if let Some(since) = self.cell_wait {
                    if self.anim.is_some() || self.paused || since.elapsed() > Duration::from_millis(3000) {
                        self.cell_wait = None;
                    } else {
                        unsafe {
                            let mut pt = POINT::default();
                            let _ = GetCursorPos(&mut pt);
                            let h = GetAncestor(WindowFromPoint(pt), GA_ROOT);
                            let ht = hit_test(h, pt.x, pt.y);
                            let ready = !h.0.is_null()
                                && self.armed.as_ref().is_some_and(|a| a.0 == h.0 as isize)
                                && (cell_hit(&self.cells, h, pt.x, pt.y) || min_guess(h, pt.x, pt.y) || ht == HTMINBUTTON || ht == 0);
                            if !ready {
                                self.cell_wait = None;
                            } else if self.snaps.get(&(h.0 as isize)).is_some_and(|s| s.at.elapsed() < Duration::from_millis(1200))
                                && self.armed.as_ref().is_some_and(|a| !blank_picture(&a.1))
                            {
                                self.cell_wait = None;
                                self.reveal("cell");
                            } else {
                                // the fresher picture is still on a worker: look again in a moment
                                self.capture(h, false);
                                SetTimer(self.hwnd, TIMER_CELL, 100, None);
                            }
                        }
                    }
                }
            }
            GenieEv::Timer(_) => {}
            GenieEv::Captured => self.captured(),
            GenieEv::RestoreReady(id) => self.restore_ready(id),
            GenieEv::Down(x, y) => self.maybe_arm(x, y),
            GenieEv::Hover(x, y) => self.hover(x, y),
            // released on the button: if no minimize follows (the app ignored it, or the pointer only rested
            // there), take the cover away again. Long enough for a busy app's MINIMIZESTART to arrive first.
            GenieEv::Up(true) => unsafe {
                HOLD_MS.store(now_ms() + 450, Ordering::Relaxed);
                SetTimer(self.hwnd, TIMER_DISARM, 450, None);
            },
            GenieEv::Up(false) => {
                HOLD_MS.store(0, Ordering::Relaxed);
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_DISARM);
                }
                if self.anim.is_none() {
                    self.disarm();
                }
            }
            GenieEv::Display => {
                self.surface = None;
                self.gpu = None; // the adapter may have changed with the displays
                self.gpu_area = None;
                self.gpu_tried = false;
            }
        }
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// the cells file is plain text, but one earlier build wrote a literal backslash-n between records
    #[test]
    fn cells_parse() {
        let good = "7940 91.0 26.0
10292 121.0 12.0
";
        let m = parse_cells(good);
        assert_eq!(m.get(&7940), Some(&(91.0, 26.0)));
        assert_eq!(m.get(&10292), Some(&(121.0, 12.0)));
        let literal = "7940 91.0 26.0\n10292 121.0 12.0\n";
        assert_eq!(parse_cells(literal), m);
        assert!(parse_cells("garbage 1 x
").is_empty());
    }

    /// How long the arm path takes for a maximized window: grab, allocate, upload. Plus whether growing the
    /// visible overlay to the animation's area blanks or shifts what is on screen.
    /// cargo test --release arm_probe -- --ignored --nocapture
    #[test]
    #[ignore]
    fn arm_probe() {
        let r = RECT { left: 0, top: 0, right: 2560, bottom: 1410 };
        let t = Instant::now();
        let first = grab(r, SNAP_W);
        println!("grab 2560x1410: {:.1} ms ({})", t.elapsed().as_secs_f64() * 1e3, if first.is_some() { "ok" } else { "failed" });
        let t = Instant::now();
        let n = 5;
        for _ in 0..n {
            let _ = grab(r, SNAP_W);
        }
        println!("grab again: {:.1} ms", t.elapsed().as_secs_f64() * 1e3 / n as f64);
        let Some(img) = first else { return };
        let img = Arc::new(img);
        let win = R { x: 0.0, y: 0.0, w: 2560.0, h: 1410.0 };
        let mut g = Gpu::new().expect("gpu");
        unsafe { let _ = windows::Win32::Graphics::Dwm::DwmFlush(); }
        let t = Instant::now();
        g.set_area(0, 0, 2562, 1512).expect("area");
        println!("set_area (from released 1x1): {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
        let rows = shape(win, win, 0.0);
        for i in 0..3 {
            let snap = Arc::new((*img).clone()); // a fresh snapshot every minimize: new texture, new mips
            let t = Instant::now();
            g.draw_many(&[(&snap, rows.as_slice(), Look::flat(2560.0, 1410.0))], (0.0, 0.0), 1.0).expect("draw");
            println!("draw {} (new texture: upload + mips + present): {:.1} ms", i + 1, t.elapsed().as_secs_f64() * 1e3);
        }
        let t = Instant::now();
        g.draw_many(&[(&img, rows.as_slice(), Look::flat(2560.0, 1410.0))], (0.0, 0.0), 1.0).expect("draw");
        println!("draw (cached texture): {:.1} ms", t.elapsed().as_secs_f64() * 1e3);
        unsafe { let _ = ShowWindow(g.hwnd, SW_SHOWNOACTIVATE); }
        unsafe { let _ = windows::Win32::Graphics::Dwm::DwmFlush(); }
        let px = |x: i32, y: i32| crate::gfx::capture_screen(x, y, 2, 2).map(|p| p.data()[..4].to_vec());
        let (mx, my) = (1200, 700);
        println!("after show: {:?}", px(mx, my));
        // the animation's area: the window plus the dock's strip at the bottom
        let area = win.union(&R { x: 0.0, y: 1250.0, w: 2560.0, h: 350.0 });
        let t = Instant::now();
        g.set_area(area.x as i32, area.y as i32, area.w as u32 + 2, area.h as u32 + 2).expect("area2");
        println!("grow while visible: {:.1} ms, now {:?}", t.elapsed().as_secs_f64() * 1e3, px(mx, my));
        unsafe { let _ = windows::Win32::Graphics::Dwm::DwmFlush(); }
        println!("grow + flush, before redraw: {:?}", px(mx, my));
        g.draw_many(&[(&img, rows.as_slice(), Look::flat(2560.0, 1410.0))], (area.x, area.y), 1.0).expect("draw2");
        unsafe { let _ = windows::Win32::Graphics::Dwm::DwmFlush(); }
        println!("after redraw: {:?}", px(mx, my));
        unsafe { let _ = ShowWindow(g.hwnd, SW_HIDE); }
    }

    /// Does growing the visible overlay with a moved origin shift the picture for a frame (as when the animation's
    /// area is the window plus an icon to its left)? And what does a 1:1 BitBlt save over StretchBlt HALFTONE?
    /// cargo test --release shift_probe -- --ignored --nocapture
    #[test]
    #[ignore]
    fn shift_probe() {
        let (w, h) = (500u32, 400u32);
        let mut tex = Pixmap::new(w, h).unwrap();
        for (i, px) in tex.data_mut().chunks_mut(4).enumerate() {
            let (x, y) = (i as u32 % w, i as u32 / w);
            px.copy_from_slice(&[255, (x * 255 / w) as u8, (y * 255 / h) as u8, 255]);
        }
        let img = Arc::new(tex);
        let win = R { x: 300.0, y: 300.0, w: w as f64, h: h as f64 };
        let mut g = Gpu::new().expect("gpu");
        g.set_area(300, 300, w, h).expect("area");
        let rows = shape(win, win, 0.0);
        g.draw_many(&[(&img, rows.as_slice(), Look::flat(w as f64, h as f64))], (win.x, win.y), 1.0).expect("draw");
        unsafe {
            let _ = ShowWindow(g.hwnd, SW_SHOWNOACTIVATE);
            let _ = windows::Win32::Graphics::Dwm::DwmFlush();
        }
        let px = |x: i32, y: i32| crate::gfx::capture_screen(x, y, 1, 1).map(|p| p.data()[..4].to_vec());
        println!("at rest: left {:?}, right edge {:?}", px(320, 500), px(780, 500));
        // grow to the window plus an icon area to the left: origin moves from 300 to 100
        let area = win.union(&R { x: 100.0, y: 500.0, w: 64.0, h: 64.0 });
        g.set_area(area.x as i32, area.y as i32, area.w as u32, area.h as u32).expect("area2");
        unsafe { let _ = windows::Win32::Graphics::Dwm::DwmFlush(); }
        println!("grow + flush, before redraw: left {:?}, right edge {:?}", px(320, 500), px(780, 500));
        g.draw_many(&[(&img, rows.as_slice(), Look::flat(w as f64, h as f64))], (area.x, area.y), 1.0).expect("draw2");
        unsafe { let _ = windows::Win32::Graphics::Dwm::DwmFlush(); }
        println!("after redraw: left {:?}, right edge {:?}", px(320, 500), px(780, 500));
        unsafe { let _ = ShowWindow(g.hwnd, SW_HIDE); }
        // 1:1 grab: StretchBlt HALFTONE vs BitBlt
        unsafe {
            let sdc = GetDC(HWND::default());
            let mdc = CreateCompatibleDC(sdc);
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER { biSize: 40, biWidth: 2560, biHeight: -1410, biPlanes: 1, biBitCount: 32, ..Default::default() },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            if let Ok(dib) = CreateDIBSection(sdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                let old = SelectObject(mdc, dib);
                let t = Instant::now();
                for _ in 0..5 {
                    SetStretchBltMode(mdc, HALFTONE);
                    let _ = StretchBlt(mdc, 0, 0, 2560, 1410, sdc, 0, 0, 2560, 1410, SRCCOPY);
                }
                let stretch = t.elapsed().as_secs_f64() * 1e3 / 5.0;
                let t = Instant::now();
                for _ in 0..5 {
                    let _ = BitBlt(mdc, 0, 0, 2560, 1410, sdc, 0, 0, SRCCOPY);
                }
                let blt = t.elapsed().as_secs_f64() * 1e3 / 5.0;
                println!("2560x1410 to a DIB: StretchBlt HALFTONE {stretch:.1} ms, BitBlt {blt:.1} ms");
                SelectObject(mdc, old);
                let _ = DeleteObject(dib);
            }
            let _ = DeleteDC(mdc);
            ReleaseDC(HWND::default(), sdc);
        }
    }

    /// cargo test --release genie_bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn genie_bench() {
        let tex = Pixmap::new(1024, 640).unwrap();
        let win = R { x: 200.0, y: 100.0, w: 1800.0, h: 1100.0 };
        let icon = R { x: 1200.0, y: 1500.0, w: 64.0, h: 64.0 };
        let area = win.union(&icon);
        let (w, h) = (area.w as usize + 2, area.h as usize + 2);
        let mut buf = vec![0u8; w * h * 4];
        let frames = 60;
        let mut worst = 0.0f64;
        let t0 = Instant::now();
        for f in 0..frames {
            let p = f as f64 / (frames - 1) as f64;
            let rows = shape(win, icon, p);
            let s = Instant::now();
            raster(&mut buf, w, area.x, area.y, w, h, &rows, &tex);
            worst = worst.max(s.elapsed().as_secs_f64() * 1000.0);
        }
        let avg = t0.elapsed().as_secs_f64() * 1000.0 / frames as f64;
        println!("raster avg {avg:.2} ms, worst {worst:.2} ms");
    }

    /// Cost of a shrunk and a full snapshot of a 1920x1040 area. cargo test --release grab_bench -- --ignored --nocapture
    #[test]
    #[ignore]
    fn grab_bench() {
        let r = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        for w in [1024, SNAP_W] {
            let _ = grab(r, w);
            let t = Instant::now();
            let n = 10;
            let mut px = 0;
            for _ in 0..n {
                px = grab(r, w).unwrap().width();
            }
            println!("max {w}: {px} px wide, {:.1} ms", t.elapsed().as_secs_f64() * 1e3 / n as f64);
        }
    }

    /// PrintWindow snapshots of every Windows Terminal window, covered or not; saves them to $OUT_DIR_SNAPS.
    /// cargo test --release window_grab -- --ignored --nocapture
    #[test]
    #[ignore]
    fn window_grab() {
        let out = std::env::var("OUT_DIR_SNAPS").unwrap_or(".".into());
        let mut wins: Vec<HWND> = Vec::new();
        unsafe extern "system" fn each(h: HWND, l: LPARAM) -> windows::Win32::Foundation::BOOL {
            let v = &mut *(l.0 as *mut Vec<HWND>);
            let mut c = [0u16; 64];
            let n = GetClassNameW(h, &mut c);
            if IsWindowVisible(h).as_bool() && String::from_utf16_lossy(&c[..n as usize]) == "CASCADIA_HOSTING_WINDOW_CLASS" {
                v.push(h);
            }
            true.into()
        }
        unsafe {
            let _ = EnumWindows(Some(each), LPARAM(&mut wins as *mut _ as isize));
        }
        for (i, h) in wins.iter().enumerate() {
            let Some(r) = window_rect(*h) else { continue };
            let t = Instant::now();
            let img = grab_window(*h, r);
            let ms = t.elapsed().as_secs_f64() * 1e3;
            match img {
                Some(p) => {
                    let f = format!("{out}/term{i}.png");
                    crate::gfx::save_png(&f, p.width(), p.height(), p.data());
                    println!("{i}: {}x{} in {ms:.1} ms -> {f}", p.width(), p.height());
                }
                None => println!("{i}: no image ({ms:.1} ms)"),
            }
        }
    }

    /// Several real Windows Terminal windows mid-genie in one GPU frame (as a dock minimize of the app draws
    /// them), shown for a moment and grabbed off the screen to $SHOT.
    /// cargo test --release multi_shot -- --ignored --nocapture
    #[test]
    #[ignore]
    fn multi_shot() {
        let mut wins: Vec<HWND> = Vec::new();
        unsafe extern "system" fn each(h: HWND, l: LPARAM) -> windows::Win32::Foundation::BOOL {
            let v = &mut *(l.0 as *mut Vec<HWND>);
            let mut c = [0u16; 64];
            let n = GetClassNameW(h, &mut c);
            if IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() && String::from_utf16_lossy(&c[..n as usize]) == "CASCADIA_HOSTING_WINDOW_CLASS" {
                v.push(h);
            }
            true.into()
        }
        unsafe {
            let _ = EnumWindows(Some(each), LPARAM(&mut wins as *mut _ as isize));
        }
        let order: Vec<isize> = front_first(&wins).iter().rev().map(|h| h.0 as isize).collect();
        let got = grab_windows(&order);
        let items: Vec<(Arc<Pixmap>, R)> = order
            .iter()
            .filter_map(|k| got.iter().find(|g| g.0 == *k).map(|g| (Arc::new(g.1.clone()), g.2)))
            .collect();
        println!("{} windows grabbed", items.len());
        let icon = R { x: 900.0, y: 1000.0, w: 64.0, h: 64.0 };
        let area = items.iter().fold(icon, |a, it| a.union(&it.1)).grow(MARGIN_MAX);
        let mut g = Gpu::new().expect("gpu");
        g.set_area(area.x as i32, area.y as i32, area.w as u32 + 2, area.h as u32 + 2).unwrap();
        let ps = [0.15, 0.4, 0.65];
        let ps = std::env::var("PS").ok().and_then(|v| v.parse::<f64>().ok()).map_or(ps, |v| [v; 3]);
        let looks: Vec<Look> = items.iter().map(|it| look_of(it.1)).collect();
        let rows: Vec<Vec<(f64, f64, f64)>> =
            items.iter().zip(&looks).enumerate().map(|(i, (it, k))| shape(it.1.grow(k.margin as f64), icon, ps[i % 3])).collect();
        let meshes: Vec<(&Arc<Pixmap>, &[(f64, f64, f64)], Look)> =
            items.iter().zip(&rows).zip(&looks).map(|((it, r), &k)| (&it.0, r.as_slice(), k)).collect();
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(400) {
            g.draw_many(&meshes, (area.x, area.y), 1.0).unwrap();
            unsafe {
                let _ = ShowWindow(g.hwnd, SW_SHOWNOACTIVATE);
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
            }
        }
        let rc = RECT { left: area.x as i32, top: area.y as i32, right: area.right() as i32, bottom: area.bottom() as i32 };
        let shot = grab(rc, 4096).unwrap();
        let out = std::env::var("SHOT").unwrap_or("multi_shot.png".into());
        crate::gfx::save_png(&out, shot.width(), shot.height(), shot.data());
        println!("{}x{} -> {out}", shot.width(), shot.height());
    }

    /// A white window with a grey 1 px border over a light backdrop, dressed (corners, shadow) at progress
    /// $PS, grabbed off the screen to $SHOT, to look at the corners and the shadow up close.
    #[test]
    #[ignore]
    fn look_shot() {
        let solid = |w: u32, h: u32, c: u8, border: bool| {
            let mut pm = Pixmap::new(w, h).unwrap();
            let d = pm.data_mut();
            for y in 0..h {
                for x in 0..w {
                    let e = border && (x == 0 || y == 0 || x == w - 1 || y == h - 1);
                    let v = if e { 150 } else { c };
                    let i = ((y * w + x) * 4) as usize;
                    d[i..i + 4].copy_from_slice(&[v, v, v, 255]);
                }
            }
            Arc::new(pm)
        };
        let win = R { x: 400.0, y: 200.0, w: 800.0, h: 500.0 };
        let icon = R { x: 760.0, y: 1000.0, w: 64.0, h: 64.0 };
        let area = win.union(&icon).grow(MARGIN_MAX);
        let (bg, img) = (solid(area.w as u32, area.h as u32, 225, false), solid(800, 500, 255, true));
        let p = std::env::var("PS").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        let k = look_of(win);
        println!("{k:?}");
        let back = vec![(area.x, area.right(), area.y), (area.x, area.right(), area.bottom())];
        let rows = shape(win.grow(k.margin as f64), icon, p);
        let mut g = Gpu::new().expect("gpu");
        g.set_area(area.x as i32, area.y as i32, area.w as u32, area.h as u32).unwrap();
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(400) {
            g.draw_many(&[(&bg, &back, Look::flat(area.w, area.h)), (&img, &rows, k)], (area.x, area.y), 1.0).unwrap();
            unsafe {
                let _ = ShowWindow(g.hwnd, SW_SHOWNOACTIVATE);
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
            }
        }
        let rc = RECT { left: area.x as i32, top: area.y as i32, right: area.right() as i32, bottom: area.bottom() as i32 };
        let shot = grab(rc, 4096).unwrap();
        let out = std::env::var("SHOT").unwrap_or("look_shot.png".into());
        crate::gfx::save_png(&out, shot.width(), shot.height(), shot.data());
        println!("{}x{} -> {out}", shot.width(), shot.height());
    }

    /// Frame steps of the DWM refresh clock against Instant::now(), both sampled after DwmFlush plus some
    /// uneven work, as the main loop does. cargo test --release vblank_steps -- --ignored --nocapture
    #[test]
    #[ignore]
    fn vblank_steps() {
        let (mut vs, mut is) = (Vec::new(), Vec::new());
        for i in 0..240 {
            unsafe {
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
            }
            let spin = Instant::now();
            while spin.elapsed() < Duration::from_micros((i * 7919 % 2500) as u64) {}
            vs.push(next_vblank().unwrap().0);
            is.push(Instant::now());
        }
        let per = next_vblank().unwrap().1 * 1e3;
        let dev = |d: Vec<f64>| {
            let m = d.iter().map(|x| (x - per).abs()).fold(0.0, f64::max);
            let skips = d.iter().filter(|x| **x > per * 1.5).count();
            (m, skips)
        };
        let v = dev(vs.windows(2).map(|w| (w[1] - w[0]) * 1e3).collect());
        let i = dev(is.windows(2).map(|w| (w[1] - w[0]).as_secs_f64() * 1e3).collect());
        println!("refresh {per:.3} ms; vblank clock: max step error {:.3} ms ({} skips); Instant: {:.3} ms ({} skips)", v.0, v.1, i.0, i.1);
    }

    /// Puts a GPU genie frame (p = 0.35) on screen for a moment and saves a screen grab of it.
    /// cargo test --release gpu_shot -- --ignored --nocapture
    #[test]
    #[ignore]
    fn gpu_shot() {
        let mut tex = Pixmap::new(512, 320).unwrap();
        for (i, px) in tex.data_mut().chunks_mut(4).enumerate() {
            let (x, y) = (i % 512, i / 512);
            let check = ((x / 32 + y / 32) % 2) as u8 * 120;
            px.copy_from_slice(&[(x / 2) as u8, check + 60, (y * 255 / 320) as u8, 255]);
        }
        let img = Arc::new(match std::env::var("SNAP") {
            Ok(f) => unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
                crate::gfx::image_file(&f, 4096).unwrap()
            },
            Err(_) => tex,
        });
        let win = R { x: 0.0, y: 29.0, w: 2560.0, h: 1473.0 };
        let icon = R { x: 1100.0, y: 1500.0, w: 80.0, h: 80.0 };
        let area = win.union(&icon);
        let mut g = Gpu::new().expect("gpu");
        g.set_area(area.x as i32, area.y as i32, area.w as u32 + 2, area.h as u32 + 2).unwrap();
        let t = Instant::now();
        let mut n = 0;
        while t.elapsed() < Duration::from_millis(400) {
            g.draw(&img, &shape(win, icon, 0.35), (area.x, area.y), 1.0).unwrap();
            unsafe {
                let _ = ShowWindow(g.hwnd, SW_SHOWNOACTIVATE);
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
            }
            n += 1;
        }
        println!("{n} frames in 400 ms");
        let rc = RECT { left: area.x as i32, top: area.y as i32, right: area.right() as i32, bottom: area.bottom() as i32 };
        let shot = grab(rc, 4096).unwrap();
        let out = std::env::var("SHOT").unwrap_or("gpu_shot.png".into());
        std::fs::write(&out, shot.data()).unwrap();
        println!("{}x{}", shot.width(), shot.height());
        println!("saved {out}");
    }

    /// At p = 0 the mesh is the window itself: output must match the texture scaled 1:1.
    #[test]
    fn identity_matches_texture() {
        let mut tex = Pixmap::new(64, 32).unwrap();
        for (i, px) in tex.data_mut().chunks_mut(4).enumerate() {
            px.copy_from_slice(&[(i % 64 * 4) as u8, (i / 64 * 8) as u8, 77, 255]);
        }
        let win = R { x: 10.0, y: 20.0, w: 64.0, h: 32.0 };
        let icon = R { x: 30.0, y: 200.0, w: 16.0, h: 16.0 };
        let rows = shape(win, icon, 0.0);
        let (w, h) = (100usize, 80usize);
        let mut buf = vec![0u8; w * h * 4];
        raster(&mut buf, w, 0.0, 0.0, w, h, &rows, &tex);
        for (x, y) in [(10usize, 20usize), (40, 30), (73, 51), (20, 45)] {
            let o = (y * w + x) * 4;
            let t = ((y - 20) * 64 + (x - 10)) * 4;
            for c in 0..4 {
                assert!((buf[o + c] as i32 - tex.data()[t + c] as i32).abs() <= 1, "({x},{y}) c{c}: {} vs {}", buf[o + c], tex.data()[t + c]);
            }
        }
        assert_eq!(&buf[(19 * w + 40) * 4..(19 * w + 40) * 4 + 4], &[0, 0, 0, 0]);
    }
}
