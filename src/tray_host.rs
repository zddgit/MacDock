//! The Windows 10 notification-area host: the original fake `Shell_TrayWnd`, but owned by its own thread.
//!
//! Windows 10 has no `Control Panel\NotifyIconSettings`, so the UIA/registry reader used on Windows 11 has
//! nothing to bind. The only complete source of icons is `Shell_NotifyIcon` itself: create a `Shell_TrayWnd`
//! above Explorer's, broadcast `TaskbarCreated`, and let every app re-add its icon to us through
//! `WM_COPYDATA`.
//!
//! That used to run on the dock's UI thread and made the ^ panel crawl. Here the window, the broadcast, the
//! GDI icon decoding, the process lookups and the click forwarding all live on one worker thread; the UI only
//! draws an immutable snapshot of `Arc<Pixmap>`s and posts short commands.
//!
//! The window still exists only while the flyout is open: a foreign `Shell_TrayWnd` at startup makes Windows
//! App SDK report the shell as unsupported and WinUI apps crash. Stopping destroys it and broadcasts
//! `TaskbarCreated` again, so every icon goes back to Explorer.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tiny_skia::{IntSize, Pixmap};
use windows::core::{w, GUID};
use windows::Win32::Foundation::{BOOL, CloseHandle, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::WindowsAndMessaging::*;

const WM_HOST_START: u32 = WM_APP + 1;
const WM_HOST_STOP: u32 = WM_APP + 2;
const WM_HOST_CLICK: u32 = WM_APP + 3;
const WM_HOST_PLACE: u32 = WM_APP + 4;
const WM_HOST_QUIT: u32 = WM_APP + 5;

const TIMER_TOP: usize = 1;
const TIMER_BCAST: usize = 2;
const TIMER_PUSH: usize = 3;

static CTL: AtomicIsize = AtomicIsize::new(0);
static HOST_WND: AtomicIsize = AtomicIsize::new(0);
static THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static PLACES: Mutex<Vec<(u64, RECT)>> = Mutex::new(Vec::new());

struct HIcon {
    hwnd: u32,
    uid: u32,
    guid: Option<GUID>,
    callback: u32,
    version: u32,
    hicon: u32,
    tip: String,
    /// the owning executable's file stem, for icons without a tooltip
    name: String,
    /// owned by explorer.exe: a Windows system icon (volume, network, battery)
    system: bool,
    /// the owning process's executable, to start a tray-only app
    exe: String,
    hidden: bool,
    image: Option<Arc<Pixmap>>,
    /// screen rect of its cell, for apps that anchor popups to the icon
    place: RECT,
}

struct Host {
    hwnd: HWND,
    icons: Vec<HIcon>,
    notify: isize,
    last_post: Option<Instant>,
    dirty: bool,
    logged: usize,
    dump: String,
}

thread_local! {
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
}

/// pid -> exe path, shared across scans. A process keeps its path for life; a reused pid serves a stale path
/// until the cache rolls over, the same trade the rest of the app makes.
static EXES: Mutex<Option<HashMap<u32, Option<String>>>> = Mutex::new(None);

pub(crate) fn exe_of(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let mut g = EXES.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if let Some(c) = m.get(&pid) {
        return c.clone();
    }
    let path = unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok().and_then(|h| {
            let mut buf = [0u16; 1024];
            let mut n = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
            let _ = CloseHandle(h);
            ok.then(|| String::from_utf16_lossy(&buf[..n as usize]))
        })
    };
    if m.len() > 512 {
        m.clear();
    }
    m.insert(pid, path.clone());
    path
}

fn stem(exe: &str) -> String {
    let name = exe.rsplit(['\\', '/']).next().unwrap_or(exe);
    let suffix = name.get(name.len().saturating_sub(4)..);
    if suffix.is_some_and(|s| s.eq_ignore_ascii_case(".exe")) {
        name[..name.len() - 4].to_string()
    } else {
        name.to_string()
    }
}

fn taskbar_created() -> u32 {
    unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) }
}

/// Apps that read TaskbarCreated as "Explorer restarted" and act on it. Lively Wallpaper counts them and quits
/// with "Windows Explorer restarted twice in the last 30 seconds" once the flyout has opened and closed
/// (issue #11). They never hear our TaskbarCreated, so their icons stay with Explorer.
const DONT_TELL: &[&str] = &["lively.exe", "livelywpf.exe"];

fn told(exe: Option<&str>) -> bool {
    let Some(exe) = exe else { return true };
    let name = exe.rsplit(['\\', '/']).next().unwrap_or(exe).to_ascii_lowercase();
    !DONT_TELL.contains(&name.as_str())
}

unsafe extern "system" fn bcast_each(h: HWND, lp: LPARAM) -> BOOL {
    let msg = *(lp.0 as *const u32);
    let pid = crate::shell::window_pid(h);
    if pid != 0 && told(exe_of(pid).as_deref()) {
        let _ = SendNotifyMessageW(h, msg, WPARAM(0), LPARAM(0));
    }
    true.into()
}

/// Ask every app to (re-)add its icons to whichever Shell_TrayWnd is on top now.
fn broadcast_now() {
    let msg = taskbar_created();
    unsafe {
        let _ = EnumWindows(Some(bcast_each), LPARAM(&msg as *const u32 as isize));
    }
}

/// Create the worker thread and its control window, without creating the fake shell window yet.
pub fn prewarm() {
    ensure_thread();
}

pub fn start(notify: isize) -> bool {
    ensure_thread();
    let ctl = CTL.load(Ordering::Acquire);
    if ctl == 0 {
        return false;
    }
    unsafe { PostMessageW(HWND(ctl as *mut _), WM_HOST_START, WPARAM(notify as usize), LPARAM(0)).is_ok() }
}

pub fn stop() {
    let ctl = CTL.load(Ordering::Acquire);
    if ctl != 0 {
        unsafe {
            let _ = PostMessageW(HWND(ctl as *mut _), WM_HOST_STOP, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn invoke(id: u64, context: bool) {
    let ctl = CTL.load(Ordering::Acquire);
    if ctl != 0 {
        unsafe {
            let _ = PostMessageW(HWND(ctl as *mut _), WM_HOST_CLICK, WPARAM(id as usize), LPARAM(context as isize));
        }
    }
}

pub fn place(id: u64, rect: RECT) {
    let ctl = CTL.load(Ordering::Acquire);
    if ctl == 0 {
        return;
    }
    let wake = if let Ok(mut p) = PLACES.lock() {
        if p.len() >= 256 {
            false
        } else {
            let empty = p.is_empty();
            p.push((id, rect));
            empty
        }
    } else {
        false
    };
    if wake {
        unsafe {
            let _ = PostMessageW(HWND(ctl as *mut _), WM_HOST_PLACE, WPARAM(0), LPARAM(0));
        }
    }
}

pub fn owns_window(hwnd: HWND) -> bool {
    HOST_WND.load(Ordering::Acquire) == hwnd.0 as isize && !hwnd.0.is_null()
}

pub fn shutdown() {
    let ctl = CTL.load(Ordering::Acquire);
    if ctl != 0 {
        unsafe {
            let _ = PostMessageW(HWND(ctl as *mut _), WM_HOST_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    if let Some(handle) = THREAD.lock().unwrap().take() {
        let _ = handle.join();
    }
}

fn ensure_thread() {
    let mut t = THREAD.lock().unwrap();
    if let Some(handle) = t.as_ref() {
        if !handle.is_finished() {
            return;
        }
    }
    if let Some(handle) = t.take() {
        let _ = handle.join();
    }
    let (tx, rx) = mpsc::sync_channel(1);
    if let Ok(handle) = std::thread::Builder::new().name("tray-host".into()).spawn(move || run(tx)) {
        *t = Some(handle);
        // Creating a window on a fresh thread is sub-millisecond; a short wait keeps the first Start from
        // racing an uninitialised thread without ever stalling startup.
        let _ = rx.recv_timeout(Duration::from_millis(500));
    }
}

fn run(ready: mpsc::SyncSender<isize>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let ctl = unsafe { create_ctl() };
    CTL.store(ctl.0 as isize, Ordering::Release);
    let _ = ready.send(ctl.0 as isize);
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        CoUninitialize();
    }
}

unsafe fn create_ctl() -> HWND {
    let hinst = GetModuleHandleW(None).unwrap();
    let wc = WNDCLASSW { lpfnWndProc: Some(ctl_proc), hInstance: hinst.into(), lpszClassName: w!("MacDockTrayCtl"), ..Default::default() };
    RegisterClassW(&wc);
    CreateWindowExW(WS_EX_TOOLWINDOW, w!("MacDockTrayCtl"), w!(""), WS_POPUP, 0, 0, 0, 0, HWND::default(), HMENU::default(), hinst, None).unwrap_or_default()
}

unsafe extern "system" fn ctl_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_HOST_START => LRESULT(host_start(wp.0 as isize) as isize),
        WM_HOST_STOP => {
            host_stop(h, false);
            LRESULT(0)
        }
        WM_HOST_CLICK => {
            host_click(wp.0 as u64, lp.0 != 0);
            LRESULT(0)
        }
        WM_HOST_PLACE => {
            host_place();
            LRESULT(0)
        }
        WM_HOST_QUIT => {
            // Destroy first, then broadcast even if the flyout had already stopped hosting: an icon must never
            // stay registered to a window that is about to disappear.
            host_stop(h, false);
            broadcast_now();
            PostQuitMessage(0);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TIMER_BCAST => {
            let _ = KillTimer(h, TIMER_BCAST);
            broadcast_now();
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

fn host_start(notify: isize) -> bool {
    let existing = HOST.with(|cell| {
        let mut g = cell.borrow_mut();
        if let Some(host) = g.as_mut() {
            host.notify = notify;
            host.last_post = None;
            host.dirty = false;
            true
        } else {
            false
        }
    });
    if existing {
        HOST.with(|cell| {
            if let Some(host) = cell.borrow_mut().as_mut() {
                push_snapshot(host, true);
            }
        });
        return true;
    }
    unsafe {
        if crate::taskbar::explorer_taskbar().is_none() {
            return false;
        }
        let hinst = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW { lpfnWndProc: Some(host_proc), hInstance: hinst.into(), lpszClassName: w!("Shell_TrayWnd"), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("Shell_TrayWnd"),
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        ) else {
            return false;
        };
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        SetTimer(hwnd, TIMER_TOP, 500, None);
        HOST_WND.store(hwnd.0 as isize, Ordering::Release);
        HOST.with(|cell| {
            *cell.borrow_mut() = Some(Host { hwnd, icons: Vec::new(), notify, last_post: None, dirty: false, logged: 0, dump: String::new() });
        });
        // Clear any snapshot left from the previous open before the new icons arrive.
        HOST.with(|cell| {
            if let Some(host) = cell.borrow_mut().as_mut() {
                push_snapshot(host, true);
            }
        });
        // A close/reopen inside the 250 ms grace must not get two TaskbarCreated broadcasts.
        let ctl = CTL.load(Ordering::Acquire);
        if ctl != 0 {
            let _ = KillTimer(HWND(ctl as *mut _), TIMER_BCAST);
        }
        broadcast_now();
        crate::genie::log("tray host: started, broadcast TaskbarCreated");
        true
    }
}

fn host_stop(ctl: HWND, final_broadcast: bool) {
    let host = HOST.with(|cell| cell.borrow_mut().take());
    if let Some(host) = host {
        unsafe {
            let _ = KillTimer(host.hwnd, TIMER_TOP);
            let _ = KillTimer(host.hwnd, TIMER_PUSH);
            let _ = DestroyWindow(host.hwnd);
        }
        HOST_WND.store(0, Ordering::Release);
        crate::genie::log("tray host: stopped, shell window destroyed");
        if final_broadcast {
            broadcast_now();
        } else {
            unsafe {
                let _ = SetTimer(ctl, TIMER_BCAST, 250, None);
            }
        }
    }
}

fn host_place() {
    let places = std::mem::take(&mut *PLACES.lock().unwrap());
    if places.is_empty() {
        return;
    }
    HOST.with(|cell| {
        if let Some(host) = cell.borrow_mut().as_mut() {
            for (id, rect) in places {
                if let Some(ic) = host.icons.iter_mut().find(|i| key(i) == id) {
                    ic.place = rect;
                }
            }
        }
    });
}

fn host_click(id: u64, context: bool) {
    let info = HOST.with(|cell| {
        let g = cell.borrow();
        let host = g.as_ref()?;
        let i = host.icons.iter().find(|i| key(i) == id)?;
        Some((i.hwnd, i.uid, i.callback, i.version, i.exe.clone()))
    });
    let Some((hwnd, uid, callback, version, exe)) = info else { return };
    if context {
        if callback != 0 {
            // One button pair only. Apps that also handle WM_CONTEXTMENU opened their menu twice and kept
            // the mouse captured, which looked like a frozen desktop.
            send_mouse(hwnd, uid, callback, version, WM_RBUTTONDOWN);
            send_mouse(hwnd, uid, callback, version, WM_RBUTTONUP);
        }
    } else if callback != 0 {
        // The tray callback is the action Explorer itself performs. It runs here on the host thread, so a slow
        // app cannot stall the UI; if the app is elevated and UIPI drops the message, the window activation
        // below still brings it up.
        const NIN_SELECT: u32 = 0x400;
        send_mouse(hwnd, uid, callback, version, WM_LBUTTONUP);
        if version >= 3 {
            send_mouse(hwnd, uid, callback, version, NIN_SELECT);
        }
        let pid = crate::shell::window_pid(HWND(hwnd as usize as *mut _));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let fg = unsafe { GetForegroundWindow() };
            if crate::shell::window_pid(fg) == pid {
                return;
            }
            let found = crate::shell::activate_pid(pid);
            crate::genie::log(&format!("tray host: fallback activate pid={pid} activate={found} exe={exe}"));
            if !found && !exe.is_empty() {
                crate::shell::launch(&exe);
            }
        });
    } else {
        let pid = crate::shell::window_pid(HWND(hwnd as usize as *mut _));
        let found = crate::shell::activate_pid(pid);
        crate::genie::log(&format!("tray host: click pid={pid} activate={found} exe={exe}"));
        if !found && !exe.is_empty() {
            crate::shell::launch(&exe);
        }
    }
}

fn pm_hash(pm: &Pixmap) -> u32 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in pm.data() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h as u32
}

fn push_snapshot(host: &mut Host, force: bool) {
    let mut seen = std::collections::HashSet::new();
    let mut owner = HashMap::<u32, String>::new(); // image hash -> exe that owns it
    let mut v: Vec<crate::tray::Icon> = Vec::new();
    for i in &host.icons {
        if i.hidden {
            continue;
        }
        let mut image = match i.image.clone() {
            Some(image) => image,
            // A destroyed/rejected HICON must not remove the whole cell; the exe icon still identifies the app.
            None => match crate::tray::exe_icon(Some(std::path::Path::new(&i.exe))) {
                Some(image) => image,
                None => continue,
            },
        };
        let exe_key = i.exe.to_ascii_lowercase();
        let tip = i.tip.lines().next().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).unwrap_or_else(|| i.name.clone());
        // Different apps sometimes carry the same cached HICON; and an app that re-adds after TaskbarCreated
        // with a fresh uid leaves two identical cells. Keep one cell per (exe, tooltip, picture), and when two
        // different exes share one picture, give the later one its own exe icon.
        let mut hash = pm_hash(&image);
        let shared = owner.get(&hash).is_some_and(|e| e != &exe_key);
        if (shared || !crate::tray::visible(&image)) && !exe_key.ends_with("\\explorer.exe") {
            if let Some(fallback) = crate::tray::exe_icon(Some(std::path::Path::new(&i.exe))) {
                image = fallback;
                hash = pm_hash(&image);
            }
        } else {
            owner.entry(hash).or_insert_with(|| exe_key.clone());
        }
        if !seen.insert((exe_key, tip.clone(), hash)) {
            continue;
        }
        v.push(crate::tray::icon(key(i), tip, image, i.system));
    }
    if crate::tray::publish(v) {
        host.dirty = true;
    }
    if force {
        let mut dump = String::new();
        for i in &host.icons {
            let hash = i.image.as_ref().map(|p| pm_hash(p)).unwrap_or(0);
            let tip = i.tip.lines().next().unwrap_or("").trim();
            dump.push_str(&format!("{}:{}:{}:{}:0x{:x}:{:08x};", i.hwnd, i.uid, i.name, tip, i.hicon, hash));
        }
        if dump != host.dump {
            host.dump = dump.clone();
            crate::genie::log(&format!("tray host icons: {dump}"));
        }
    }
    if host.icons.len() != host.logged {
        host.logged = host.icons.len();
        crate::genie::log(&format!("tray host: {} icons", host.logged));
    }
    if host.notify == 0 || !host.dirty {
        return;
    }
    let due = host.last_post.is_none_or(|t| t.elapsed() >= Duration::from_millis(100));
    if force || due {
        host.dirty = false;
        host.last_post = Some(Instant::now());
        crate::tray::post_data(host.notify);
    } else {
        // The burst is still arriving; a short timer repaints once it settles instead of once per icon.
        unsafe {
            SetTimer(host.hwnd, TIMER_PUSH, 50, None);
        }
    }
}

fn key(i: &HIcon) -> u64 {
    if i.hwnd != 0 || i.uid != 0 {
        ((i.hwnd as u64) << 32) | i.uid as u64
    } else if let Some(g) = i.guid {
        let mut h = g.data1 as u64;
        h = h.wrapping_mul(31) ^ g.data2 as u64;
        h = h.wrapping_mul(31) ^ g.data3 as u64;
        for b in g.data4 {
            h = h.wrapping_mul(31) ^ b as u64;
        }
        h | 1
    } else {
        0
    }
}

fn wstr(b: &[u8], off: usize, chars: usize) -> String {
    let end = (off + chars * 2).min(b.len());
    let v: Vec<u16> = b[off.min(end)..end].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&v)
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).unwrap_or(0)
}

fn guid_at(b: &[u8], o: usize) -> Option<GUID> {
    let s = b.get(o..o + 16)?;
    let g = GUID::from_values(
        u32::from_le_bytes(s[0..4].try_into().unwrap()),
        u16::from_le_bytes(s[4..6].try_into().unwrap()),
        u16::from_le_bytes(s[6..8].try_into().unwrap()),
        s[8..16].try_into().unwrap(),
    );
    (g != GUID::zeroed()).then_some(g)
}

/// An HICON as premultiplied BGRA: drawn on black and on white, alpha from the difference (works for 32-bit
/// icons and for old masked ones alike).
pub(crate) fn icon_pixmap(hicon: usize, px: u32) -> Option<Pixmap> {
    if hicon == 0 {
        return None;
    }
    let h = HICON(hicon as *mut _);
    let draw = |bg: u8| -> Option<Vec<u8>> {
        unsafe {
            let dc = CreateCompatibleDC(HDC::default());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: px as i32,
                    biHeight: -(px as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            let old = SelectObject(dc, bmp);
            std::ptr::write_bytes(bits as *mut u8, bg, (px * px * 4) as usize);
            let ok = DrawIconEx(dc, 0, 0, h, px as i32, px as i32, 0, HBRUSH::default(), DI_NORMAL).is_ok();
            let _ = GdiFlush();
            let v = std::slice::from_raw_parts(bits as *const u8, (px * px * 4) as usize).to_vec();
            SelectObject(dc, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(dc);
            ok.then_some(v)
        }
    };
    let (b, wh) = (draw(0)?, draw(255)?);
    let mut out = vec![0u8; b.len()];
    for i in (0..b.len()).step_by(4) {
        // on black: c*a; on white: c*a + (1-a)*255 -> a = 255 - (white - black)
        let d = (0..3).map(|k| wh[i + k] as i32 - b[i + k] as i32).max().unwrap_or(0);
        let a = (255 - d).clamp(0, 255) as u8;
        for k in 0..3 {
            out[i + k] = b[i + k].min(a);
        }
        out[i + 3] = a;
    }
    Pixmap::from_vec(out, IntSize::from_wh(px, px)?)
}

fn owner(hwnd: u32) -> (String, bool, String) {
    let exe = exe_of(crate::shell::window_pid(HWND(hwnd as usize as *mut _))).unwrap_or_default();
    let system = exe.rsplit(['\\', '/']).next().is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe"));
    (stem(&exe), system, exe)
}

/// Shell_NotifyIcon arriving as WM_COPYDATA (dwData 1): SHELLTRAYDATA { signature, message, NOTIFYICONDATA32 }.
fn on_notify(host: &mut Host, b: &[u8]) -> bool {
    if b.len() < 8 + 24 {
        return false;
    }
    let msg = u32_at(b, 4);
    let n = &b[8..];
    let (hwnd, uid, flags) = (u32_at(n, 4), u32_at(n, 8), u32_at(n, 12));
    let guid = if flags & 0x20 != 0 { guid_at(n, 936) } else { None };
    let pos = host.icons.iter().position(|i| match (guid, i.guid) {
        (Some(g), Some(ig)) => g == ig,
        _ => i.hwnd == hwnd && i.uid == uid,
    });
    match msg {
        0 | 1 => {
            // NIM_ADD / NIM_MODIFY
            let i = match pos {
                Some(p) => p,
                None if msg == 0 || msg == 1 => {
                    let (name, system, exe) = owner(hwnd);
                    host.icons.push(HIcon {
                        hwnd,
                        uid,
                        guid,
                        callback: 0,
                        version: 0,
                        hicon: 0,
                        tip: String::new(),
                        name,
                        system,
                        exe,
                        hidden: false,
                        image: None,
                        place: RECT::default(),
                    });
                    host.icons.len() - 1
                }
                None => return false,
            };
            let ic = &mut host.icons[i];
            if flags & 1 != 0 {
                ic.callback = u32_at(n, 16);
            }
            if flags & 2 != 0 {
                let hicon = u32_at(n, 20);
                if hicon != ic.hicon || ic.image.is_none() {
                    ic.hicon = hicon;
                    ic.image = icon_pixmap(hicon as usize, 32).map(Arc::new);
                }
            }
            if flags & 4 != 0 {
                ic.tip = wstr(n, 24, 128);
            }
            if flags & 8 != 0 {
                let (state, mask) = (u32_at(n, 280), u32_at(n, 284));
                if mask & 1 != 0 {
                    ic.hidden = state & 1 != 0;
                }
            }
            true
        }
        2 => {
            // NIM_DELETE
            if let Some(p) = pos {
                host.icons.remove(p);
                true
            } else {
                false
            }
        }
        4 => {
            // NIM_SETVERSION
            if let Some(p) = pos {
                host.icons[p].version = u32_at(n, 800);
                true
            } else {
                false
            }
        }
        _ => pos.is_some(),
    }
}

/// Shell_NotifyIconGetRect (dwData 3): WINNOTIFYICONIDENTIFIER { magic, message, cbSize, pad, hWnd, uID, guid }.
fn on_identify(host: &Host, b: &[u8]) -> isize {
    let (msg, hwnd, uid, guid) = (u32_at(b, 4), u32_at(b, 16), u32_at(b, 20), guid_at(b, 24));
    let Some(ic) = host.icons.iter().find(|i| match (guid, i.guid) {
        (Some(g), Some(ig)) => g == ig,
        _ => i.hwnd == hwnd && i.uid == uid,
    }) else {
        return 0;
    };
    let r = ic.place;
    let mk = |x: i32, y: i32| ((x & 0xFFFF) | ((y & 0xFFFF) << 16)) as isize;
    match msg {
        1 => mk(r.left, r.top),
        2 => mk(r.right, r.bottom),
        _ => 0,
    }
}

fn send_mouse(hwnd: u32, uid: u32, callback: u32, version: u32, mouse_msg: u32) {
    if callback == 0 {
        return;
    }
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
        let target = HWND(hwnd as usize as *mut _);
        let mut pid = 0u32;
        GetWindowThreadProcessId(target, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        let (wp, lp) = if version >= 4 {
            (((p.x & 0xFFFF) | ((p.y & 0xFFFF) << 16)) as usize, ((mouse_msg & 0xFFFF) | ((uid & 0xFFFF) << 16)) as isize)
        } else {
            (uid as usize, mouse_msg as isize)
        };
        let _ = SendNotifyMessageW(target, callback, WPARAM(wp), LPARAM(lp));
    }
}

fn forward_to_explorer(wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some((ex, _)) = crate::taskbar::explorer_taskbar() else { return LRESULT(0) };
    let mut result = 0usize;
    if unsafe { SendMessageTimeoutW(ex, WM_COPYDATA, wp, lp, SMTO_ABORTIFHUNG, 200, Some(&mut result)) }.0 == 0 {
        LRESULT(0)
    } else {
        LRESULT(result as isize)
    }
}

unsafe extern "system" fn host_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COPYDATA => {
            let cds = &*(lp.0 as *const COPYDATASTRUCT);
            let bytes = if cds.lpData.is_null() {
                &[][..]
            } else {
                std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize)
            };
            let r = HOST.with(|cell| {
                let Ok(mut g) = cell.try_borrow_mut() else { return None };
                let host = g.as_mut()?;
                match cds.dwData {
                    1 => {
                        let ok = on_notify(host, bytes);
                        if ok {
                            push_snapshot(host, false);
                        }
                        Some(LRESULT(ok as isize))
                    }
                    3 => Some(LRESULT(on_identify(host, bytes))),
                    _ => {
                        // AppBar and anything else: Explorer's business
                        drop(g);
                        Some(forward_to_explorer(wp, lp))
                    }
                }
            });
            return r.unwrap_or(LRESULT(0));
        }
        WM_TIMER if wp.0 == TIMER_TOP => {
            // Stay above Explorer's Shell_TrayWnd so Shell_NotifyIcon keeps finding us first.
            let _ = SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        WM_TIMER if wp.0 == TIMER_PUSH => {
            let _ = KillTimer(h, TIMER_PUSH);
            HOST.with(|cell| {
                if let Some(host) = cell.borrow_mut().as_mut() {
                    push_snapshot(host, true);
                }
            });
        }
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stem_drops_the_exe_suffix() {
        assert_eq!(stem(r"C:\Program Files\Steam\steam.exe"), "steam");
        assert_eq!(stem("Discord.EXE"), "Discord");
        assert_eq!(stem(""), "");
    }
}
