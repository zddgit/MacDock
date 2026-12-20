//! The notification area host (port of Tray.cs, which used ManagedShell). With the taskbar hidden the tray icons
//! (Discord, Steam, OneDrive…) would be unreachable, so while the ^ flyout is open we register our own
//! Shell_TrayWnd on top of Explorer's and broadcast TaskbarCreated: every app re-adds its icon to us through
//! Shell_NotifyIcon (WM_COPYDATA). AppBar messages that land on our window are passed on to Explorer.
//!
//! Only while the flyout is open: a foreign Shell_TrayWnd makes Windows App SDK report the shell as unsupported
//! (AppWindow.IsShownInSwitchers throws E_NOTIMPL) and WinUI apps that set it at startup crash. Stopping destroys
//! the window and broadcasts TaskbarCreated again, so every icon goes back to Explorer.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use windows::core::{w, GUID};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct Icon {
    pub hwnd: u32,
    pub uid: u32,
    pub guid: Option<GUID>,
    pub callback: u32,
    pub version: u32,
    pub hicon: u32,
    pub tip: String,
    /// the owning app's friendly name, for icons without a tooltip
    pub name: String,
    hidden: bool,
    deleted: bool,
    withdrawn_at: Option<Instant>,
    pub image: Option<Pixmap>,
    /// screen rect of its cell, for apps that anchor popups to the icon
    pub place: RECT,
}

// Keep the old cell during short hide/show and delete/add bursts.
const WITHDRAW_GRACE: Duration = Duration::from_secs(1);

impl Icon {
    pub fn visible(&self, now: Instant) -> bool {
        self.image.is_some() && (self.active() || self.withdrawn_at.is_some_and(|at| now.duration_since(at) < WITHDRAW_GRACE))
    }

    pub fn active(&self) -> bool {
        !self.hidden && !self.deleted
    }

    fn update_withdrawal(&mut self, was_visible: bool, now: Instant) {
        if self.active() {
            self.withdrawn_at = None;
        } else if was_visible && self.withdrawn_at.is_none() {
            self.withdrawn_at = Some(now);
        }
    }
}

struct Host {
    hwnd: HWND,
    icons: Vec<Icon>,
    notify: isize, // the flyout to wake on changes
}

thread_local! {
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
}

const TIMER_TOP: usize = 1;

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

/// Ask every app to (re-)add its icons to whichever Shell_TrayWnd is on top now. The same top-level windows
/// HWND_BROADCAST reaches, minus DONT_TELL's.
fn broadcast() {
    struct S {
        shell: crate::shell::Shell,
        msg: u32,
    }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> windows::Win32::Foundation::BOOL {
        let s = &mut *(lp.0 as *mut S);
        let pid = crate::shell::window_pid(h);
        if pid != 0 && told(s.shell.process_info(pid).0.as_deref()) {
            let _ = SendNotifyMessageW(h, s.msg, WPARAM(0), LPARAM(0));
        }
        true.into()
    }
    let mut s = S { shell: crate::shell::Shell::default(), msg: taskbar_created() };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut s as *mut S as isize));
    }
}

pub fn running() -> bool {
    HOST.with(|h| h.try_borrow().map(|h| h.is_some()).unwrap_or(true))
}

/// Start hosting; `notify` gets WM_FLY_DATA whenever the icons change.
pub fn owns_window(hwnd: HWND) -> bool {
    HOST.with(|cell| cell.try_borrow().ok().is_some_and(|h| h.as_ref().is_some_and(|h| h.hwnd == hwnd)))
}

pub fn start(notify: isize) -> bool {
    if running() {
        HOST.with(|h| {
            if let Ok(mut h) = h.try_borrow_mut() {
                if let Some(h) = h.as_mut() {
                    h.notify = notify;
                }
            }
        });
        return true;
    }
    unsafe {
        if crate::taskbar::explorer_taskbar().is_none() { return false; }
        let hinst = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst.into(), lpszClassName: w!("Shell_TrayWnd"), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW, w!("Shell_TrayWnd"), w!(""), WS_POPUP, 0, 0, 0, 0, HWND::default(), HMENU::default(), hinst, None,
        ) else {
            return false;
        };
        HOST.with(|h| *h.borrow_mut() = Some(Host { hwnd, icons: Vec::new(), notify }));
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        SetTimer(hwnd, TIMER_TOP, 500, None);
        broadcast();
    }
    true
}

pub fn stop() {
    let host = HOST.with(|h| h.borrow_mut().take());
    if let Some(h) = host {
        unsafe {
            let _ = DestroyWindow(h.hwnd);
        }
        // Everything goes back to Explorer. Telling every top-level window takes ~13 ms; doing it on the
        // click that closed the flyout made the cursor wait for all 189 windows first.
        std::thread::spawn(broadcast);
    }
}

/// Run `f` over the visible icons (with images).
pub fn with_icons<R>(f: impl FnOnce(Option<&mut Vec<Icon>>) -> R) -> R {
    HOST.with(|h| match h.try_borrow_mut() {
        Ok(mut h) => f(h.as_mut().map(|h| &mut h.icons)),
        Err(_) => f(None),
    })
}

fn wstr(b: &[u8], off: usize, chars: usize) -> String {
    let end = (off + chars * 2).min(b.len());
    let v: Vec<u16> = b[off.min(end)..end].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&c| c != 0).collect();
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

fn app_name(hwnd: u32) -> String {
    let pid = crate::shell::window_pid(HWND(hwnd as usize as *mut _));
    let exe = crate::shell::Shell::default().process_info(pid).0;
    exe.map(|e| crate::shell::friendly_name(Some(&e), None, "")).unwrap_or_default()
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
    let now = Instant::now();
    match msg {
        0 | 1 => {
            // NIM_ADD / NIM_MODIFY
            let i = match pos {
                Some(p) => p,
                None => {
                    host.icons.push(Icon {
                        hwnd, uid, guid, callback: 0, version: 0, hicon: 0, tip: String::new(), name: app_name(hwnd), hidden: false, deleted: false, withdrawn_at: None, image: None, place: RECT::default(),
                    });
                    host.icons.len() - 1
                }
            };
            let ic = &mut host.icons[i];
            let was_visible = ic.visible(now);
            if ic.deleted {
                if msg != 0 { return false; }
                ic.deleted = false;
                ic.hidden = false;
                ic.callback = 0;
                ic.version = 0;
                ic.tip.clear();
            }
            if msg == 0 {
                ic.hwnd = hwnd;
                ic.uid = uid;
                ic.guid = guid;
            }
            if flags & 1 != 0 {
                ic.callback = u32_at(n, 16);
            }
            if flags & 2 != 0 {
                let hicon = u32_at(n, 20);
                if hicon != ic.hicon || ic.image.is_none() {
                    if let Some(image) = crate::gfx::icon_pixmap(HICON(hicon as usize as *mut _), 32) {
                        ic.hicon = hicon;
                        ic.image = Some(image);
                    }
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
            ic.update_withdrawal(was_visible, now);
            true
        }
        2 => {
            // NIM_DELETE
            if let Some(p) = pos {
                let ic = &mut host.icons[p];
                let was_visible = ic.visible(now);
                ic.deleted = true;
                ic.hicon = 0;
                ic.update_withdrawal(was_visible, now);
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

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COPYDATA => {
            let cds = &*(lp.0 as *const COPYDATASTRUCT);
            let bytes = if cds.lpData.is_null() { &[][..] } else { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
            let r = HOST.with(|host| {
                let Ok(mut g) = host.try_borrow_mut() else { return None };
                let host = g.as_mut()?;
                match cds.dwData {
                    1 => {
                        let ok = on_notify(host, bytes);
                        if ok {
                            let _ = PostMessageW(HWND(host.notify as *mut _), crate::flyout::WM_FLY_DATA, WPARAM(0), LPARAM(0));
                        }
                        Some(LRESULT(ok as isize))
                    }
                    3 => Some(LRESULT(on_identify(host, bytes))),
                    _ => {
                        // AppBar and anything else: Explorer's business
                        drop(g);
                        let Some((ex, _)) = crate::taskbar::explorer_taskbar() else {
                            return Some(LRESULT(0));
                        };
                        let mut result = 0usize;
                        if SendMessageTimeoutW(ex, WM_COPYDATA, wp, lp, SMTO_ABORTIFHUNG, 200, Some(&mut result)).0 == 0 {
                            Some(LRESULT(0))
                        } else {
                            Some(LRESULT(result as isize))
                        }
                    }
                }
            });
            return r.unwrap_or(LRESULT(0));
        }
        WM_TIMER => {
            let now = Instant::now();
            HOST.with(|cell| {
                if let Ok(mut host) = cell.try_borrow_mut() {
                    if let Some(host) = host.as_mut() {
                        host.icons.retain(|ic| !ic.deleted || ic.visible(now));
                    }
                }
            });
            // stay above Explorer's Shell_TrayWnd so Shell_NotifyIcon keeps finding us first
            let _ = SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

/// Mouse input for an icon, the way Explorer delivers it (NOTIFYICON_VERSION_4 packs the cursor into wParam).
pub fn send_mouse(ic: &Icon, mouse_msg: u32) {
    if ic.callback == 0 {
        return;
    }
    let mut p = windows::Win32::Foundation::POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
        let target = HWND(ic.hwnd as usize as *mut _);
        let mut pid = 0u32;
        GetWindowThreadProcessId(target, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        let (wp, lp) = if ic.version >= 4 {
            (((p.x & 0xFFFF) | ((p.y & 0xFFFF) << 16)) as usize, ((mouse_msg & 0xFFFF) | ((ic.uid & 0xFFFF) << 16)) as isize)
        } else {
            (ic.uid as usize, mouse_msg as isize)
        };
        let _ = SendNotifyMessageW(target, ic.callback, WPARAM(wp), LPARAM(lp));
    }
}

fn hidden_icons_pane() -> Option<HWND> {
    unsafe {
        let h = FindWindowW(w!("NotifyIconOverflowWindow"), None).ok()?;
        IsWindowVisible(h).as_bool().then_some(h)
    }
}

/// Explorer's hidden-icons button on the Windows 10 tray. The taskbar may be hidden; the button still
/// takes BM_CLICK and opens the same overflow pane as Win+B.
fn hidden_icons_button() -> Option<HWND> {
    unsafe {
        let (tray, _) = crate::taskbar::explorer_taskbar()?;
        let notify = FindWindowExW(tray, None, w!("TrayNotifyWnd"), None).ok()?;
        FindWindowExW(notify, None, w!("Button"), None).ok()
    }
}

fn hidden_icons_place(anchor_center: i32, width: i32, screen_w: i32) -> i32 {
    (anchor_center - width / 2).clamp(0, (screen_w - width).max(0))
}

pub fn hidden_icons_open() -> bool {
    hidden_icons_pane().is_some()
}

/// Is this window Explorer's Windows 10 notification-area overflow pane?
pub fn is_hidden_icons_window(h: HWND) -> bool {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(h, &mut buf) } as usize;
    n > 0 && String::from_utf16_lossy(&buf[..n]) == "NotifyIconOverflowWindow"
}

pub fn close_hidden_icons() {
    if let Some(pane) = hidden_icons_pane() {
        unsafe { let _ = PostMessageW(pane, WM_CLOSE, WPARAM(0), LPARAM(0)); }
    }
}

/// Windows 10: open Explorer's own hidden-icons pane under our menu bar chevron. Windows 11 has no
/// classic pane (its tray is XAML and has no Button child), so only Windows 10 calls this.
pub fn open_hidden_icons(anchor_center: i32, top: i32) -> bool {
    let Some(button) = hidden_icons_button() else { return false };
    unsafe {
        let _ = SendMessageTimeoutW(button, BM_CLICK, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 500, None);
    }
    let Some(pane) = hidden_icons_pane() else { return false };
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(pane, &mut r).is_ok() {
            let x = hidden_icons_place(anchor_center, r.right - r.left, GetSystemMetrics(SM_CXSCREEN));
            let _ = SetWindowPos(pane, HWND_TOPMOST, x, top + 6, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        // Explorer's button opens the pane without always handing it the foreground, so the pane
        // would stay open when an outside click comes in. Our click is the last input; take focus
        // for the pane here.
        let _ = SetForegroundWindow(pane);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_updates_keep_the_icon_cell() {
        let mut host = Host { hwnd: HWND::default(), icons: Vec::new(), notify: 0 };
        let mut packet = [0u8; 296];
        assert!(on_notify(&mut host, &packet)); // add
        host.icons[0].image = Pixmap::new(1, 1);
        packet[4] = 1; // modify with an unusable HICON
        packet[20] = 2;
        assert!(on_notify(&mut host, &packet));
        assert!(host.icons[0].visible(Instant::now()));

        packet[20] = 8; // NIF_STATE
        packet[288] = 1; // NIS_HIDDEN
        packet[292] = 1; // state mask
        assert!(on_notify(&mut host, &packet));
        let hidden = host.icons[0].withdrawn_at.unwrap();
        assert!(host.icons[0].visible(hidden));
        assert!(!host.icons[0].active());
        assert!(!host.icons[0].visible(hidden + WITHDRAW_GRACE));
        packet[288] = 0;
        assert!(on_notify(&mut host, &packet));
        assert!(host.icons[0].active());

        packet[4] = 2; // delete then re-add the same cell
        assert!(on_notify(&mut host, &packet));
        assert!(host.icons[0].visible(Instant::now()));
        packet[4] = 0;
        assert!(on_notify(&mut host, &packet));
        assert_eq!(host.icons.len(), 1);
        assert!(host.icons[0].visible(Instant::now() + WITHDRAW_GRACE));
    }

    #[test]
    fn lively_is_not_told() {
        assert!(!super::told(Some(r"C:\Program Files\Lively Wallpaper\Lively.exe")));
        assert!(!super::told(Some("livelywpf.exe")));
        assert!(super::told(Some(r"C:\Program Files\Steam\steam.exe")));
        assert!(super::told(None));
    }

    #[test]
    fn hidden_icons_sit_under_the_chevron_and_clamp_to_the_screen() {
        assert_eq!(hidden_icons_place(3342, 180, 3840), 3252);
        assert_eq!(hidden_icons_place(10, 180, 3840), 0);
        assert_eq!(hidden_icons_place(3839, 180, 3840), 3660);
    }
}
