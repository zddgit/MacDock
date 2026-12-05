//! Hides the Windows taskbar while the dock runs and puts it back exactly as it was.
//!
//! Ghosting, not `SW_HIDE`: the taskbar gets WS_EX_LAYERED | WS_EX_TRANSPARENT and alpha 0, so it neither draws
//! nor takes a click, but Explorer keeps laying it out. That matters to the tray reader — hidden windows report
//! empty UIA bounding rectangles, and `Shell_NotifyIconGetRect` then has nothing to bind against. Ghosting also
//! ends the Windows 11 fight where Explorer shows a `SW_HIDE`n taskbar again a moment later.

use std::cell::Cell;

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, WPARAM};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_GETSTATE, ABM_SETSTATE, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetAncestor, GetClassNameW, GetShellWindow, GetWindow, GetWindowLongPtrW, GetWindowThreadProcessId,
    IsWindowVisible, PostMessageW, SetLayeredWindowAttributes, SetWindowLongPtrW, ShowWindow, ShowWindowAsync, GA_ROOT,
    GWL_EXSTYLE, GW_OWNER, LWA_ALPHA, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, WS_EX_LAYERED, WS_EX_TRANSPARENT,
};

const ABS_AUTOHIDE: isize = 1;
const GHOST_STYLES: isize = (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize;

thread_local! {
    static HIDDEN: Cell<bool> = const { Cell::new(false) };
    static ORIGINAL: Cell<isize> = const { Cell::new(0) };
    /// the show-event hook on Explorer's process and that process id (Explorer restarts get a new one)
    static WATCH: Cell<(isize, u32)> = const { Cell::new((0, 0)) };
}

const EVENT_OBJECT_SHOW: u32 = 0x8002;
const WINEVENT_OUTOFCONTEXT: u32 = 0;

/// Whether a window belongs to a taskbar (possibly one of its child controls).
/// Win+B focuses the tray button, not always Shell_TrayWnd itself.
pub fn is_taskbar(h: HWND) -> bool {
    !h.0.is_null() && is_bar(unsafe { GetAncestor(h, GA_ROOT) })
}

fn is_bar(h: HWND) -> bool {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(h, &mut buf) } as usize;
    let c = String::from_utf16_lossy(&buf[..n]);
    c == "Shell_TrayWnd" || c == "Shell_SecondaryTrayWnd"
}

fn is_ghosted(h: HWND) -> bool {
    !h.0.is_null() && unsafe { GetWindowLongPtrW(h, GWL_EXSTYLE) & GHOST_STYLES == GHOST_STYLES }
}

/// Alpha 0 + click-through, or back to a normal window. Explorer may reset the style after a display change or
/// a restart, so keep_hidden repairs it.
fn ghost(h: HWND, on: bool) {
    if h.0.is_null() {
        return;
    }
    unsafe {
        let style = GetWindowLongPtrW(h, GWL_EXSTYLE);
        if on {
            if style & GHOST_STYLES != GHOST_STYLES {
                SetWindowLongPtrW(h, GWL_EXSTYLE, style | GHOST_STYLES);
            }
            // Apply alpha 0 before showing: an old build may have left the taskbar SW_HIDE, and a ghosted
            // window must still be shown or Win+B has nothing to focus.
            let _ = SetLayeredWindowAttributes(h, COLORREF(0), 0, LWA_ALPHA);
            if !IsWindowVisible(h).as_bool() {
                let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
            }
        } else {
            if style & GHOST_STYLES != 0 {
                let _ = SetLayeredWindowAttributes(h, COLORREF(0), 255, LWA_ALPHA);
                SetWindowLongPtrW(h, GWL_EXSTYLE, style & !GHOST_STYLES);
            }
        }
    }
}

/// Explorer shows the taskbar again on its own (leaving a fullscreen app, minimizing one, display changes):
/// ghost it the moment that happens instead of waiting for the next refresh tick, so it never flashes.
unsafe extern "system" fn on_show(_: HWINEVENTHOOK, _: u32, h: HWND, obj: i32, _: i32, _: u32, _: u32) {
    if obj == 0 && !h.0.is_null() && HIDDEN.get() && is_bar(h) {
        if crate::tray::ghost_taskbar() {
            ghost(h, true);
        } else {
            let _ = ShowWindowAsync(h, SW_HIDE);
        }
    }
}

fn watch(main: HWND) {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(main, Some(&mut pid)) };
    let (hook, cur) = WATCH.get();
    if pid == 0 || (pid == cur && hook != 0) {
        return;
    }
    unwatch();
    let h = unsafe { SetWinEventHook(EVENT_OBJECT_SHOW, EVENT_OBJECT_SHOW, None, Some(on_show), pid, 0, WINEVENT_OUTOFCONTEXT) };
    WATCH.set((h.0 as isize, pid));
}

fn unwatch() {
    let (hook, _) = WATCH.get();
    if hook != 0 {
        unsafe {
            let _ = UnhookWinEvent(HWINEVENTHOOK(hook as *mut _));
        }
    }
    WATCH.set((0, 0));
}

/// Explorer's taskbar must be owned by the process owning the OS shell window; class names alone are spoofable.
fn shell_identity() -> Option<(HWND, u32)> {
    unsafe {
        let shell = GetShellWindow();
        if shell.0.is_null() {
            return None;
        }
        let mut shell_pid = 0u32;
        if GetWindowThreadProcessId(shell, Some(&mut shell_pid)) == 0 || shell_pid == 0 {
            return None;
        }
        Some((shell, shell_pid))
    }
}

fn main_bar() -> Option<(HWND, u32)> {
    let (_, shell_pid) = shell_identity()?;
    unsafe {
        let mut h = HWND::default();
        loop {
            h = FindWindowExW(HWND::default(), h, w!("Shell_TrayWnd"), None).ok()?;
            if h.0.is_null() {
                return None;
            }
            let mut pid = 0u32;
            if GetWindowThreadProcessId(h, Some(&mut pid)) != 0 && pid == shell_pid {
                return Some((h, shell_pid));
            }
        }
    }
}

/// The validated Explorer taskbar and its shell-owner PID.
pub fn explorer_taskbar() -> Option<(HWND, u32)> {
    main_bar()
}

/// The real Explorer taskbar owner.
pub fn explorer_pid() -> Option<u32> {
    explorer_taskbar().map(|(_, pid)| pid)
}

/// SHAppBarMessage discovers its own receiver, independently of APPBARDATA.hWnd. Only call it if the first tray
/// window is Explorer's.
pub unsafe fn appbar_message(msg: u32, data: &mut APPBARDATA) -> usize {
    let Ok(receiver) = FindWindowExW(HWND::default(), HWND::default(), w!("Shell_TrayWnd"), None) else { return 0 };
    let Some((_, pid)) = shell_identity() else { return 0 };
    let mut owner = 0;
    if GetWindowThreadProcessId(receiver, Some(&mut owner)) == 0 {
        return 0;
    }
    // While the ^ flyout is open, our temporary Shell_TrayWnd is first; it forwards AppBar traffic.
    if owner != pid && !(owner == std::process::id() && crate::tray::owns_window(receiver)) {
        return 0;
    }
    SHAppBarMessage(msg, data)
}

fn bars() -> Vec<HWND> {
    let Some((main, shell_pid)) = explorer_taskbar() else { return Vec::new() };
    let mut v = vec![main];
    let mut h = HWND::default();
    while let Ok(n) = unsafe { FindWindowExW(HWND::default(), h, w!("Shell_SecondaryTrayWnd"), None) } {
        if n.0.is_null() {
            break;
        }
        let mut pid = 0u32;
        let tid = unsafe { GetWindowThreadProcessId(n, Some(&mut pid)) };
        if tid != 0 && pid == shell_pid {
            v.push(n);
        }
        h = n;
    }
    v
}

fn data(h: HWND, state: isize) -> APPBARDATA {
    APPBARDATA { cbSize: std::mem::size_of::<APPBARDATA>() as u32, hWnd: h, lParam: LPARAM(state), ..Default::default() }
}

pub fn hide() {
    let Some((main, _)) = main_bar() else { return };
    unsafe {
        let mut d = data(main, 0);
        let state = appbar_message(ABM_GETSTATE, &mut d) as isize;
        if !HIDDEN.get() {
            ORIGINAL.set(state);
        }
        // autohide so the taskbar stops reserving space. Only send the state when it differs: every
        // ABM_SETSTATE makes Explorer re-show the bar a moment later.
        if state & ABS_AUTOHIDE == 0 {
            let mut d = data(main, state | ABS_AUTOHIDE);
            appbar_message(ABM_SETSTATE, &mut d);
        }
        for b in bars() {
            // UIA needs the taskbar laid out; the Win10 host does not, so it keeps the original hard hide.
            if crate::tray::ghost_taskbar() {
                ghost(b, true);
            } else {
                let _ = ShowWindowAsync(b, SW_HIDE);
            }
        }
    }
    HIDDEN.set(true);
    watch(main);
}

/// Explorer re-shows the taskbar after restarts or display changes. The caller only invokes this while the
/// user's HideTaskbar setting is on; if the first hide ran before Explorer was ready, this retries it.
pub fn keep_hidden() {
    if !HIDDEN.get() {
        // The first hide can run before Explorer has created its taskbar; recover on the next refresh.
        hide();
        return;
    }
    let Some((main, pid)) = main_bar() else { return };
    // A new Explorer: its taskbar has a fresh style set and possibly the user's old autohide preference.
    if WATCH.get().1 != 0 && WATCH.get().1 != pid {
        hide();
        return;
    }
    watch(main);
    for b in bars() {
        if crate::tray::ghost_taskbar() {
            if !is_ghosted(b) {
                ghost(b, true);
            }
        } else if unsafe { IsWindowVisible(b).as_bool() } {
            unsafe {
                let _ = ShowWindowAsync(b, SW_HIDE);
            }
        }
    }
}

/// A ghosted taskbar is still a live window: when the last app closes, Windows can give it focus and its "^"
/// button then shows "Show hidden icons" in a native tooltip over the desktop. Pop only tooltips owned by the
/// ghosted taskbar; other apps' tooltips are left alone.
pub fn dismiss_tooltips() {
    if !HIDDEN.get() {
        return;
    }
    const TTM_POP: u32 = 0x041C;
    let bars = bars();
    if !bars.iter().any(|&b| is_ghosted(b)) {
        return;
    }
    unsafe {
        let mut previous = HWND::default();
        while let Ok(tip) = FindWindowExW(HWND::default(), previous, w!("tooltips_class32"), None) {
            previous = tip;
            let Some(owner) = GetWindow(tip, GW_OWNER).ok() else { continue };
            let root = GetAncestor(owner, GA_ROOT);
            if !bars.contains(&root) {
                continue;
            }
            let (mut bar_pid, mut tip_pid) = (0, 0);
            GetWindowThreadProcessId(root, Some(&mut bar_pid));
            GetWindowThreadProcessId(tip, Some(&mut tip_pid));
            if bar_pid != 0 && bar_pid == tip_pid {
                let _ = PostMessageW(tip, TTM_POP, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// `force` (the --restore escape hatch) puts the taskbar back even if this process never hid it.
pub fn restore(force: bool) {
    let hidden = HIDDEN.get();
    if !hidden && !force {
        return;
    }
    unwatch();
    let Some((main, _)) = main_bar() else { return };
    unsafe {
        // Only put back the autohide state this process changed. With --restore after a crash we no longer
        // know the original state; writing 0 here would turn the user's autohide taskbar into always-visible.
        if hidden {
            let mut d = data(main, ORIGINAL.get());
            appbar_message(ABM_SETSTATE, &mut d);
        }
        for b in bars() {
            if crate::tray::ghost_taskbar() {
                ghost(b, false);
            } else {
                let _ = ShowWindow(b, SW_SHOW);
            }
        }
    }
    HIDDEN.set(false);
}
