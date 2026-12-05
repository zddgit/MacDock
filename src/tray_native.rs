//! Opens Explorer's own notification-area overflow, the way muelle does it: Win+B focuses the taskbar's "^"
//! button, Space opens its flyout, and the flyout is moved under MacDock's tray button. Windows draws and
//! clicks the icons, so there is no second tray host, no TaskbarCreated broadcast, and no duplicated or
//! mismatched icon: this is exactly the panel the taskbar itself would show.
//!
//! Only used when there is no per-icon NotifyIconSettings store (Windows 10). Windows 11 keeps the native
//! per-icon reader.

use std::mem::size_of;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_B, VK_ESCAPE,
    VK_LWIN, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetForegroundWindow, GetSystemMetrics, GetWindowRect, IsWindowVisible, SetWindowPos, SWP_ASYNCWINDOWPOS,
    SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SM_CXSCREEN,
};

/// Windows 11's overflow first, then Windows 10's.
const OVERFLOW_CLASSES: [windows::core::PCWSTR; 2] =
    [w!("TopLevelWindowForOverflowXamlIsland"), w!("NotifyIconOverflowWindow")];

const GAP: i32 = 6;

fn overflow() -> Option<HWND> {
    OVERFLOW_CLASSES.iter().find_map(|&class| unsafe {
        FindWindowW(class, None)
            .ok()
            .filter(|&window| IsWindowVisible(window).as_bool())
    })
}

/// Presses the given keys together and releases them. The user has just clicked MacDock's menu bar, so input
/// is not aimed at an elevated app.
fn tap(keys: &[VIRTUAL_KEY]) {
    let key = |vk: VIRTUAL_KEY, flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, ..Default::default() } },
    };
    let inputs: Vec<INPUT> = keys
        .iter()
        .map(|&vk| key(vk, KEYBD_EVENT_FLAGS(0)))
        .chain(keys.iter().rev().map(|&vk| key(vk, KEYEVENTF_KEYUP)))
        .collect();
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

/// Move the flyout (keeping its size) so it hangs centred under the menu-bar button.
fn keep_under(flyout: HWND, (center, top): (i32, i32)) {
    let mut rect = RECT::default();
    unsafe {
        if GetWindowRect(flyout, &mut rect).is_err() {
            return;
        }
        let width = rect.right - rect.left;
        let screen_w = GetSystemMetrics(SM_CXSCREEN);
        let left = (center - width / 2).clamp(GAP, (screen_w - GAP - width).max(GAP));
        let top = top + GAP;
        if (rect.left, rect.top) == (left, top) {
            return;
        }
        let _ = SetWindowPos(flyout, None, left, top, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    }
}

/// Toggle the native hidden-icons flyout, anchored at the menu-bar tray button.
pub fn toggle(anchor: (i32, i32)) {
    if let Some(flyout) = overflow() {
        crate::shell::activate(flyout);
        tap(&[VK_ESCAPE]);
        crate::genie::log("tray native: closed overflow");
        return;
    }
    tap(&[VK_LWIN, VK_B]);
    let pressed = Instant::now();
    let spawned = std::thread::Builder::new().name("tray-native".into()).spawn(move || {
        // Win+B gives the hidden taskbar the focus. Send Space only once it really has it, or the key would
        // reach whatever app the user was working in.
        unsafe {
            while !crate::taskbar::is_taskbar(GetForegroundWindow()) {
                if pressed.elapsed() >= Duration::from_millis(800) {
                    crate::genie::log("tray native: taskbar never took focus");
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        std::thread::sleep(Duration::from_millis(250).saturating_sub(pressed.elapsed()));
        tap(&[VK_SPACE]);
        // Windows may position the flyout again during its opening animation; keep it under the button.
        let until = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < until {
            if let Some(flyout) = overflow() {
                keep_under(flyout, anchor);
                crate::genie::log(&format!("tray native: opened overflow hwnd=0x{:x}", flyout.0 as isize));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    if spawned.is_err() {
        crate::genie::log("tray native: could not start the opener thread");
    }
}
