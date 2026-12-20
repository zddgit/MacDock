//! macOS-style menu bar (port of MenuBarWindow.cs): Windows logo menu, the active app's name, generic app
//! menus that send real shortcuts to it, then status items (tray chevron, battery, network, search, Control
//! Center) and the clock. One layered window across the top of the primary screen with an acrylic accent
//! behind it, reserved as an AppBar so maximized windows stop under it. Drawn only when something changes.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use tiny_skia::{Color, FillRule, LineCap, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Stroke, Transform};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{GetSystemPowerStatus, SetSuspendState, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, TrackMouseEvent, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::{ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font, Surface};
use crate::menu::{self, Entry};
use crate::shell::{self, Shell};
use crate::{push, Ev};

const H: f64 = 30.0;
const FONT_PX: f64 = 14.0;
const GLYPH_PX: f64 = 15.0;
const PAD_X: f64 = 9.0; // inside each button
const GAP: f64 = 1.0; // between buttons
const SIDE: f64 = 10.0; // from the screen edges
const CB_APPBAR: u32 = WM_APP + 21;
/// an update worker finished (update::take_install has its result)
const WM_UPDATE_DONE: u32 = WM_APP + 22;
/// a background worker resolved the foreground app's real name (BAR_NAME_DONE has it)
const WM_BAR_NAME: u32 = WM_APP + 23;
static BAR_NAME_DONE: LazyLock<Mutex<HashMap<u32, (String, bool)>>> = LazyLock::new(Default::default);
static BAR_NAME_BUSY: LazyLock<Mutex<HashSet<u32>>> = LazyLock::new(Default::default);
const TIMER_TICK: usize = 1;
const TIMER_DISPLAY: usize = 2;
/// a new wallpaper has faded in: read the desktop again
const TIMER_WALLPAPER: usize = 3;
/// the solid-menu-bar crossfade (about 150 ms of 16 ms steps)
const TIMER_SOLID: usize = 4;
/// repaint after the click that closed a flyout has been handled
const TIMER_RENDER: usize = 5;
const SOLID_STEP: f32 = 16.0 / 150.0;
const WM_MOUSELEAVE: u32 = 0x02A3;

const VK_CONTROL: u8 = 0x11;
const VK_SHIFT: u8 = 0x10;
const VK_LWIN: u8 = 0x5B;
const VK_F11: u8 = 0x7A;

pub enum BarEv {
    UpdateDone,
    /// pid whose real app name a worker just resolved
    NameReady(u32),
    Move(i32),
    Leave,
    Up(i32),
    RightUp(i32),
    Timer(usize),
    AppBar(usize, isize),
    Display,
    Wallpaper,
}

/// What the bar asks the app to do.
pub enum BarAct {
    Quit,
    /// an update was put in place: start it and quit
    Restart,
    ToggleAutoHide,
    Fullscreen,
    /// a menu bar setting was switched; the app saves it to config.json
    Option(BarOpt, bool),
    /// open (or close, if it is the open one) a menu bar extra under the item spanning these screen px
    Flyout(Extra, i32, i32),
    OpenSettings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BarOpt {
    BatteryPercent,
    AiUsage,
    TrayIcons,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Extra {
    Tray,
    Ai,
    Battery,
    Wifi,
    ControlCenter,
    Calendar,
    Settings,
    Launchpad,
    Spotlight,
}

impl Extra {
    /// A panel of its own in the middle of the screen, not a drop-down under its menu bar item.
    pub fn centred(self) -> bool {
        matches!(self, Extra::Settings | Extra::Launchpad | Extra::Spotlight)
    }

    /// A window of its own (traffic lights, stays open, can be dragged), not a drop-down.
    pub fn is_window(self) -> bool {
        self == Extra::Settings
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Item {
    Logo,
    App,
    Menu(&'static str),
    Chevron,
    Ai,
    Battery,
    Net,
    Apps,
    Search,
    Cc,
    Clock,
}

struct Slot {
    item: Item,
    x: f64, // DIPs, button left
    w: f64, // button width (with padding)
}

// ------------------------------------------------------------------ status sources

fn power() -> Option<(u8, bool, bool)> {
    let mut ps = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut ps).ok()? };
    if ps.BatteryFlag == 128 || ps.BatteryLifePercent > 100 {
        return None; // no battery
    }
    let on_ac = ps.ACLineStatus == 1;
    Some((ps.BatteryLifePercent, on_ac, on_ac && ps.BatteryFlag & 8 != 0))
}

/// What the network icon shows.
#[derive(Clone, Copy, PartialEq)]
pub enum Net {
    Wifi(u8), // bars 0-3
    Wired,
    /// connected, but no internet (local network only, or a captive portal not signed in yet)
    WifiLimited,
    WiredLimited,
    /// nothing connected
    Off,
}

pub mod net {
    use windows::Networking::Connectivity::{NetworkConnectivityLevel, NetworkInformation};

    /// Connected SSID and its signal bars (0-3). Cheap: no scan.
    pub fn current() -> Option<(String, u8)> {
        let p = NetworkInformation::GetInternetConnectionProfile().ok()?;
        if !p.IsWlanConnectionProfile().ok()? {
            return None;
        }
        let ssid = p.WlanConnectionProfileDetails().ok()?.GetConnectedSsid().ok()?.to_string();
        let bars = p.GetSignalBars().ok().and_then(|r| r.Value().ok()).map(bars).unwrap_or(3);
        (!ssid.is_empty()).then_some((ssid, bars))
    }

    /// The connected network wants a web sign-in before it passes traffic (hotel or campus Wi-Fi): Windows reports
    /// ConstrainedInternetAccess for it. Cheap, but the flyout calls it on its worker thread like the other reads.
    pub fn captive() -> bool {
        NetworkInformation::GetInternetConnectionProfile()
            .and_then(|p| p.GetNetworkConnectivityLevel())
            .is_ok_and(|l| l == NetworkConnectivityLevel::ConstrainedInternetAccess)
    }

    pub fn bars(signal: u8) -> u8 {
        match signal {
            4.. => 3,
            2 | 3 => 2,
            1 => 1,
            _ => 0,
        }
    }

    /// The best connected network right now as (is Wi-Fi, reaches the internet); None when nothing is connected.
    pub fn link() -> Option<(bool, bool)> {
        use windows::Networking::Connectivity::ConnectionProfile;
        let rate = |p: &ConnectionProfile| -> Option<(bool, bool, i32)> {
            let l = p.GetNetworkConnectivityLevel().ok()?;
            (l != NetworkConnectivityLevel::None).then(|| (p.IsWlanConnectionProfile().unwrap_or(false), l == NetworkConnectivityLevel::InternetAccess, l.0))
        };
        if let Some((w, i, _)) = NetworkInformation::GetInternetConnectionProfile().ok().and_then(|p| rate(&p)) {
            return Some((w, i));
        }
        // no internet profile: is anything connected at all (a LAN without internet, a Wi-Fi behind a portal)?
        let all = NetworkInformation::GetConnectionProfiles().ok()?;
        (0..all.Size().unwrap_or(0)).filter_map(|i| all.GetAt(i).ok()).filter_map(|p| rate(&p)).max_by_key(|r| (r.2, r.0)).map(|(w, i, _)| (w, i))
    }

    /// On a wired (or other non-Wi-Fi) connection.
    pub fn wired() -> bool {
        let Ok(p) = NetworkInformation::GetInternetConnectionProfile() else { return false };
        !p.IsWlanConnectionProfile().unwrap_or(true)
            && !p.IsWwanConnectionProfile().unwrap_or(true)
            && p.GetNetworkConnectivityLevel().map(|l| l != NetworkConnectivityLevel::None).unwrap_or(false)
    }
}

fn read_net() -> Net {
    match net::link() {
        None => Net::Off,
        Some((true, true)) => Net::Wifi(net::current().map_or(3, |c| c.1)),
        Some((false, true)) => Net::Wired,
        Some((true, false)) => Net::WifiLimited,
        Some((false, false)) => Net::WiredLimited,
    }
}

/// The network icon's state, read every 5 s on a thread of its own. The WinRT calls take ~7 ms on the UI
/// thread (measured 27 Nov 2026), which held up a dock frame every 5 s; here they hold up nothing.
static NET: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(u8::MAX);

fn watch_net() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("net-watch".into()).spawn(|| {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            loop {
                let c = match read_net() {
                    Net::Wifi(b) => b.min(3),
                    Net::Wired => 4,
                    Net::Off => 5,
                    Net::WifiLimited => 6,
                    Net::WiredLimited => 7,
                };
                NET.store(c, std::sync::atomic::Ordering::Relaxed);
                std::thread::sleep(Duration::from_secs(5));
            }
        });
    });
}

/// The last state the watcher read, or None before its first read.
fn net_now() -> Option<Net> {
    match NET.load(std::sync::atomic::Ordering::Relaxed) {
        b @ 0..=3 => Some(Net::Wifi(b)),
        4 => Some(Net::Wired),
        5 => Some(Net::Off),
        6 => Some(Net::WifiLimited),
        7 => Some(Net::WiredLimited),
        _ => None,
    }
}

fn clock_text() -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = unsafe { GetLocalTime() };
    if crate::i18n::lang() == crate::i18n::Lang::ZhCn {
        let day = ["日", "一", "二", "三", "四", "五", "六"][t.wDayOfWeek as usize % 7];
        return format!("{}月{}日 周{day}   {}", t.wMonth, t.wDay, crate::i18n::hm(t.wHour, t.wMinute));
    }
    format!(
        "{} {} {}   {}",
        DAYS[t.wDayOfWeek as usize % 7], t.wDay, MONTHS[(t.wMonth as usize + 11) % 12], crate::i18n::hm(t.wHour, t.wMinute)
    )
}

// ------------------------------------------------------------------ input and system helpers

/// Press the keys in order, release them in reverse.
pub fn key(vks: &[u8]) {
    unsafe {
        for &vk in vks {
            keybd_event(vk, 0, KEYBD_EVENT_FLAGS(0), 0);
        }
        for &vk in vks.iter().rev() {
            keybd_event(vk, 0, KEYEVENTF_KEYUP, 0);
        }
    }
}

fn confirm(owner: HWND, q: &str) -> bool {
    let t = shell::wide(q);
    unsafe {
        MessageBoxW(owner, windows::core::PCWSTR(t.as_ptr()), w!("MacDock"), MB_OKCANCEL | MB_ICONQUESTION | MB_TOPMOST) == IDOK
    }
}

fn inform(owner: HWND, msg: &str) {
    let t = shell::wide(msg);
    unsafe {
        MessageBoxW(owner, windows::core::PCWSTR(t.as_ptr()), w!("MacDock"), MB_OK | MB_ICONINFORMATION | MB_TOPMOST);
    }
}

const RUN_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

/// Where Task Manager's Startup apps page (and Settings > Apps > Startup) records an entry it turned off.
const STARTUP_APPROVED: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");

/// The command line in the Run key, if there is one.
fn run_value() -> Option<String> {
    unsafe {
        let mut buf = [0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, w!("MacDock"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len)).ok().ok()?;
        let n = (len as usize / 2).saturating_sub(1).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

/// Turned off in Task Manager's Startup apps: the Run value is still there, but Windows skips it (#25: the menu
/// said "Open MacDock at Login" was on while nothing started). The first byte is odd when it is off.
fn startup_disabled() -> bool {
    unsafe {
        let mut buf = [0u8; 16];
        let mut len = buf.len() as u32;
        RegGetValueW(HKEY_CURRENT_USER, STARTUP_APPROVED, w!("MacDock"), RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len)).is_ok()
            && len > 0
            && buf[0] & 1 == 1
    }
}

fn at_login() -> bool {
    run_value().is_some() && !startup_disabled()
}

fn set_run_value(k: HKEY) {
    if let Ok(exe) = std::env::current_exe() {
        let v = shell::wide(&format!("\"{}\"", exe.display()));
        unsafe {
            let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
            let _ = RegSetValueExW(k, w!("MacDock"), 0, REG_SZ, Some(bytes));
        }
    }
}

/// Clear Task Manager's "off" mark, so the Run value counts again.
fn clear_startup_disabled() {
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, STARTUP_APPROVED, 0, KEY_SET_VALUE, &mut k).is_ok() {
            let _ = RegDeleteValueW(k, w!("MacDock"));
            let _ = RegCloseKey(k);
        }
    }
}

fn toggle_login() {
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_SET_VALUE | KEY_QUERY_VALUE, &mut k).is_err() {
            return;
        }
        if at_login() {
            let _ = RegDeleteValueW(k, w!("MacDock"));
        } else {
            set_run_value(k);
            clear_startup_disabled();
        }
        let _ = RegCloseKey(k);
    }
}

/// At start: when "Open MacDock at Login" is on but its Run value points at an exe that is no longer there
/// (macdock.exe moved, or unzipped again somewhere else), point it at this one, so the next login starts it (#25).
pub fn heal_login() {
    let Some(cmd) = run_value() else { return };
    let path = cmd.trim().trim_matches('"');
    if path.is_empty() || std::path::Path::new(path).is_file() {
        return;
    }
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_SET_VALUE, &mut k).is_ok() {
            set_run_value(k);
            let _ = RegCloseKey(k);
        }
    }
}

/// A cheap, shell-free app name for the instant the foreground changes: the exe's own file stem
/// (capitalized), or the window title for the shared UWP host. The real name arrives from a worker.
fn quick_app_name(h: HWND, exe: Option<&str>) -> String {
    if let Some(e) = exe {
        let low = e.to_lowercase();
        if low.ends_with("\\explorer.exe") {
            return "File Explorer".into();
        }
        if !low.ends_with("applicationframehost.exe") {
            if let Some(stem) = std::path::Path::new(e).file_stem().map(|s| s.to_string_lossy().into_owned()) {
                if !stem.is_empty() {
                    return capitalize_first(stem);
                }
            }
        }
    }
    let mut buf = [0u16; 256];
    let n = unsafe { GetWindowTextW(h, &mut buf) };
    if n > 0 { String::from_utf16_lossy(&buf[..n as usize]) } else { "File Explorer".into() }
}

fn capitalize_first(name: String) -> String {
    let mut c = name.chars();
    match c.next() {
        Some(f) if f.is_lowercase() => f.to_uppercase().chain(c).collect(),
        _ => name,
    }
}

/// Resolve the real app name off the UI thread (the AppsFolder bind is slow) and post WM_BAR_NAME.
/// One worker per pid at a time; the result lands in BAR_NAME_DONE for `name_ready` to pick up.
fn resolve_bar_name(pid: u32, exe: Option<String>, aumid: Option<String>, hwnd: isize) {
    {
        let mut busy = BAR_NAME_BUSY.lock().unwrap_or_else(|e| e.into_inner());
        if busy.contains(&pid) {
            return;
        }
        busy.insert(pid);
    }
    std::thread::spawn(move || {
        let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED) };
        let is = |suffix: &str| exe.as_deref().is_some_and(|e| e.to_lowercase().ends_with(suffix));
        let name = if is("\\explorer.exe") {
            "File Explorer".to_string()
        } else {
            shell::friendly_name(exe.as_deref(), aumid.as_deref(), "File Explorer")
        };
        let name = capitalize_first(name);
        let cacheable = !is("applicationframehost.exe");
        BAR_NAME_DONE.lock().unwrap_or_else(|e| e.into_inner()).insert(pid, (name, cacheable));
        BAR_NAME_BUSY.lock().unwrap_or_else(|e| e.into_inner()).remove(&pid);
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut _), WM_BAR_NAME, WPARAM(pid as usize), LPARAM(0));
        }
    });
}

// ------------------------------------------------------------------ window

unsafe extern "system" fn wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let x = (l.0 & 0xFFFF) as i16 as i32;
    match msg {
        WM_MOUSEMOVE => push(Ev::Bar(BarEv::Move(x))),
        WM_MOUSELEAVE => push(Ev::Bar(BarEv::Leave)),
        WM_LBUTTONUP => push(Ev::Bar(BarEv::Up(x))),
        WM_RBUTTONUP => push(Ev::Bar(BarEv::RightUp(x))),
        WM_TIMER => push(Ev::Bar(BarEv::Timer(w.0))),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_DISPLAYCHANGE => push(Ev::Bar(BarEv::Display)),
        WM_SETTINGCHANGE if w.0 == SPI_SETDESKWALLPAPER.0 as usize => push(Ev::Bar(BarEv::Wallpaper)),
        WM_DPICHANGED => {
            push(Ev::Bar(BarEv::Display));
            return LRESULT(0); // we place ourselves
        }
        CB_APPBAR => push(Ev::Bar(BarEv::AppBar(w.0, l.0))),
        WM_UPDATE_DONE => push(Ev::Bar(BarEv::UpdateDone)),
        WM_BAR_NAME => push(Ev::Bar(BarEv::NameReady(w.0 as u32))),
        _ => {}
    }
    DefWindowProcW(h, msg, w, l)
}

pub fn create_window() -> HWND {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("MacDockMenuBar"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            w!("MacDockMenuBar"), w!("MacDock Menu Bar"), WS_POPUP, 0, 0, 1, 1, HWND::default(), HMENU::default(), hinst, None,
        )
        .unwrap()
    }
}

// ------------------------------------------------------------------ the bar

pub struct MenuBar {
    pub hwnd: HWND,
    shell: Shell,
    dpi: f64,
    screen_w: f64,
    screen_h: f64,
    appbar: bool,
    hidden: bool,
    /// up over a full-screen app: drawn on a dark strip of its own (see set_over_app)
    over_app: bool,
    tray: bool,
    ai: bool,
    battery_pct: bool,
    ai_gen: u64,
    ai_label: String,
    ai_pct: Option<f64>,
    ai_available: bool,
    ai_active: bool,
    surface: Option<Surface>,
    dark_text: bool, // the wallpaper behind the bar is bright, so the content is drawn black
    slots: Vec<Slot>,
    hover: Option<usize>,
    open: Option<usize>,  // its menu or flyout is up
    target: HWND,         // the last foreground window that isn't ours
    app_name: String,
    names: HashMap<u32, String>,
    clock: String,
    update: bool, // a newer release is out: dot on the logo, item in its menu
    battery: Option<(u8, bool, bool)>,
    net: Net,
    tracking: bool,
    dirty: bool,
    pub auto_hide_dock: bool,
    solid_opt: bool,      // Settings: go solid while a maximized window is under the bar
    covered: bool,        // such a window is under the bar now
    solid_mix: f32,       // 0 = the usual bar, 1 = solid; crossfades to `covered`
    solid_dark: bool,     // the colour the solid bar takes: dark in Windows dark mode
    reduce_motion: bool,  // snap instead of crossfading
}

impl MenuBar {
    pub fn new(hwnd: HWND, tray: bool, ai: bool, battery_pct: bool) -> MenuBar {
        let (sw, sh, dpi) = crate::dock::primary_screen();
        let b = power();
        let n = read_net();
        watch_net();
        MenuBar {
            hwnd, shell: Shell::default(), dpi, screen_w: sw, screen_h: sh, appbar: false, hidden: false, over_app: false, tray, battery_pct,
            ai, ai_gen: u64::MAX, ai_label: String::new(), ai_pct: None, ai_available: false, ai_active: false,
            surface: None, dark_text: false, slots: Vec::new(), hover: None, open: None, target: HWND::default(),
            app_name: "File Explorer".into(), names: HashMap::new(), clock: clock_text(), update: false, battery: b, net: n,
            tracking: false, dirty: true, auto_hide_dock: false,
            solid_opt: false, covered: false, solid_mix: 0.0, solid_dark: false, reduce_motion: false,
        }
    }

    pub fn start(&mut self) {
        self.load_frost();
        unsafe {
            SetTimer(self.hwnd, TIMER_TICK, 1000, None);
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        self.place();
        self.on_foreground(unsafe { GetForegroundWindow() });
        self.render();
    }

    pub fn shutdown(&mut self) {
        self.unreserve();
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }

    fn px(&self, v: f64) -> i32 {
        (v * self.dpi).round() as i32
    }

    /// Stretch across the primary screen and reserve the strip.
    fn place(&mut self) {
        let (sw, sh, dpi) = crate::dock::primary_screen();
        (self.screen_w, self.screen_h, self.dpi) = (sw, sh, dpi);
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, self.px(sw), self.px(H), SWP_NOACTIVATE);
        }
        self.surface = None;
        self.dirty = true;
        if !self.hidden {
            self.reserve();
        }
    }

    fn appbar_data(&self) -> APPBARDATA {
        APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            uCallbackMessage: CB_APPBAR,
            uEdge: ABE_TOP,
            ..Default::default()
        }
    }

    fn reserve(&mut self) {
        let mut d = self.appbar_data();
        unsafe {
            if !self.appbar {
                if crate::taskbar::appbar_message(ABM_NEW, &mut d) == 0 {
                    return; // refused (e.g. we run at low integrity); maximized windows will slide under us
                }
                self.appbar = true;
            }
            d.rc = RECT { left: 0, top: 0, right: self.px(self.screen_w), bottom: self.px(H) };
            crate::taskbar::appbar_message(ABM_QUERYPOS, &mut d);
            d.rc.bottom = d.rc.top + self.px(H);
            crate::taskbar::appbar_message(ABM_SETPOS, &mut d);
        }
    }

    /// Explorer owns AppBar registrations; a new shell starts with an empty list.
    pub fn shell_restarted(&mut self) {
        self.appbar = false;
        self.reserve();
    }

    pub fn ensure_reservation(&mut self) {
        if !self.appbar {
            self.reserve();
        }
    }

    fn unreserve(&mut self) {
        if self.appbar {
            let mut d = self.appbar_data();
            unsafe {
                crate::taskbar::appbar_message(ABM_REMOVE, &mut d);
            }
            self.appbar = false;
        }
    }

    /// The bar is up over a full-screen app (MenuBarFullscreen) instead of over the wallpaper. Its content normally
    /// sits straight on the wallpaper, black or white to suit it; over an app that would be black text on a dark
    /// video one moment and white on a bright page the next. So there it gets a dark strip of its own and white
    /// content, like the macOS menu bar over a full-screen app.
    pub fn set_over_app(&mut self, on: bool) {
        if on != self.over_app {
            self.over_app = on;
            self.dirty = true;
            self.render();
        }
    }

    /// Out of the way while a fullscreen app (a game, a video) is in front.
    pub fn set_hidden(&mut self, on: bool) {
        if on == self.hidden {
            return;
        }
        self.hidden = on;
        unsafe {
            if on {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = KillTimer(self.hwnd, TIMER_TICK);
            } else {
                SetTimer(self.hwnd, TIMER_TICK, 1000, None);
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.tick();
                self.dirty = true;
                self.render();
            }
        }
    }

    pub fn on_foreground(&mut self, h: HWND) {
        if h.0.is_null() {
            return;
        }
        let pid = shell::window_pid(h);
        if pid == std::process::id() {
            return;
        }
        self.target = h;
        let name = match self.names.get(&pid) {
            Some(n) => n.clone(),
            None => {
                let (exe, aumid) = self.shell.process_info(pid);
                let aumid = shell::window_aumid(h).or(aumid);
                let is_host = exe.as_deref().is_some_and(|e| e.to_lowercase().ends_with("applicationframehost.exe"));
                // friendly_name's AppsFolder bind stalls the UI thread for tens of ms (hang.log).
                // Show a cheap name now; a worker resolves the real one and posts it back.
                let name = quick_app_name(h, exe.as_deref());
                resolve_bar_name(pid, exe.clone(), aumid.clone(), self.hwnd.0 as isize);
                // ApplicationFrameHost hosts many UWP apps under one pid: don't cache those
                if !is_host {
                    self.names.insert(pid, name.clone());
                }
                name
            }
        };
        if name != self.app_name {
            self.app_name = name;
            self.dirty = true;
            self.render();
        }
    }

    /// A worker finished the real name for `pid`: cache it (unless it is the shared UWP host) and,
    /// if that app is still the foreground one, swap the provisional name for the real one.
    fn name_ready(&mut self, pid: u32) {
        let got = BAR_NAME_DONE.lock().unwrap_or_else(|e| e.into_inner()).remove(&pid);
        if let Some((name, cacheable)) = got {
            if cacheable {
                self.names.insert(pid, name.clone());
            }
            if shell::window_pid(self.target) == pid && name != self.app_name {
                self.app_name = name;
                self.dirty = true;
                self.render();
            }
        }
    }

    /// Clock every second; battery too; the network every 5 s.
    fn tick(&mut self) {
        let c = clock_text();
        if c != self.clock {
            self.clock = c;
            self.dirty = true;
        }
        let u = crate::update::available().is_some();
        if u != self.update {
            self.update = u;
            self.dirty = true;
        }
        let b = power();
        if b != self.battery {
            self.battery = b;
            self.dirty = true;
        }
        if self.ai {
            self.read_ai();
        }
        if let Some(n) = net_now().filter(|n| *n != self.net) {
            self.net = n;
            self.dirty = true;
        }
    }

    /// Pick up a new AI usage summary: ring = the limit closest to running out, text = burn rate while busy.
    fn read_ai(&mut self) {
        let g = crate::ai_usage::generation();
        if g == self.ai_gen {
            return;
        }
        self.ai_gen = g;
        let Some(s) = crate::ai_usage::summary() else { return };
        let rate = s.active_rate();
        let pct = s.worst_pct();
        let label = if let Some(r) = rate {
            crate::i18n::fmt!("{}/s", "{}/秒", crate::ai_usage::compact(r))
        } else {
            pct.map(|p| format!("{p:.0}%")).unwrap_or_default()
        };
        let available = s.providers().next().is_some();
        if label != self.ai_label || pct != self.ai_pct || available != self.ai_available || rate.is_some() != self.ai_active {
            self.ai_label = label;
            self.ai_pct = pct;
            self.ai_available = available;
            self.ai_active = rate.is_some();
            self.dirty = true;
        }
    }

    pub fn handle(&mut self, e: BarEv) -> Option<BarAct> {
        match e {
            BarEv::Move(x) => {
                if !self.tracking {
                    let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut t);
                    }
                    self.tracking = true;
                }
                let h = self.slot_at(x);
                if h != self.hover {
                    self.hover = h;
                    self.dirty = true;
                }
            }
            BarEv::Leave => {
                self.tracking = false;
                if self.hover.is_some() {
                    self.hover = None;
                    self.dirty = true;
                }
            }
            BarEv::Up(x) => {
                let i = self.slot_at(x)?;
                return self.click(i);
            }
            BarEv::RightUp(x) => {
                let i = self.slot_at(x)?;
                match self.slots[i].item {
                    Item::Battery => shell::launch("ms-settings:batterysaver"),
                    Item::Net => shell::launch("ms-settings:network-wifi"),
                    _ => {}
                }
            }
            BarEv::Timer(TIMER_TICK) => self.tick(),
            BarEv::Timer(TIMER_DISPLAY) => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_DISPLAY);
                }
                self.place();
            }
            BarEv::Timer(TIMER_WALLPAPER) => {
                unsafe { let _ = KillTimer(self.hwnd, TIMER_WALLPAPER); }
                crate::gfx::forget_desktop();
                crate::flyout::forget_backdrop();
                self.load_frost();
            }
            BarEv::Timer(TIMER_SOLID) => self.step_solid(),
            BarEv::Timer(TIMER_RENDER) => unsafe {
                let _ = KillTimer(self.hwnd, TIMER_RENDER);
            },
            BarEv::Timer(_) => {}
            BarEv::Display => unsafe {
                // let Windows settle (several messages arrive per change), then refit once
                SetTimer(self.hwnd, TIMER_DISPLAY, 400, None);
            },
            BarEv::AppBar(1 /* ABN_POSCHANGED */, _) => {
                if !self.hidden {
                    self.reserve();
                }
            }
            BarEv::AppBar(2 /* ABN_FULLSCREENAPP */, _) => return Some(BarAct::Fullscreen),
            BarEv::AppBar(..) => {}
            BarEv::UpdateDone => return self.update_done(),
            BarEv::NameReady(pid) => self.name_ready(pid),
            BarEv::Wallpaper => {
                crate::gfx::forget_desktop();
                crate::flyout::forget_backdrop();
                self.load_frost();
                unsafe { SetTimer(self.hwnd, TIMER_WALLPAPER, 3500, None) };
                self.render();
            }
        }
        self.render();
        None
    }

    /// Settings: the solid mode is on or off. Off, a bar that is solid right now goes back to the usual look.
    pub fn set_solid_option(&mut self, on: bool) {
        self.solid_opt = on;
        if !on {
            self.set_covered(false);
            self.render();
        }
    }

    /// Settings: Reduce motion snaps the solid bar instead of crossfading it.
    pub fn set_reduce_motion(&mut self, on: bool) {
        self.reduce_motion = on;
    }

    /// Once per refresh (main.rs, next to the fullscreen check): is a maximized window under the bar? Asks Windows
    /// only while the option is on (a walk over the top-level windows); no hooks, no timer of its own.
    pub fn poll_covered(&mut self) {
        if !self.solid_opt || self.hidden {
            return;
        }
        // a full-screen window covers the bar too, but there the bar has its dark strip instead (set_over_app)
        let covered = !self.over_app && unsafe { covers_bar(self.px(H)) };
        self.set_covered(covered);
        self.render();
    }

    fn set_covered(&mut self, on: bool) {
        if on == self.covered {
            return;
        }
        self.covered = on;
        if on {
            self.solid_dark = crate::sysctl::system_dark();
        }
        if self.reduce_motion {
            self.solid_mix = if on { 1.0 } else { 0.0 };
            self.dirty = true;
        } else {
            unsafe { SetTimer(self.hwnd, TIMER_SOLID, 16, None) };
        }
    }

    /// One frame of the crossfade; the timer stops once the bar has reached its state.
    fn step_solid(&mut self) {
        let target = if self.covered { 1.0 } else { 0.0 };
        self.solid_mix = if self.solid_mix < target { (self.solid_mix + SOLID_STEP).min(target) } else { (self.solid_mix - SOLID_STEP).max(target) };
        self.dirty = true;
        if self.solid_mix == target {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_SOLID);
            }
        }
    }

    /// Draw again from scratch (the interface language changed).
    pub fn redraw(&mut self) {
        self.dirty = true;
        self.render();
    }

    /// A menu bar option changed in the Settings panel.
    pub fn set_option(&mut self, o: BarOpt, on: bool) {
        let f = match o {
            BarOpt::BatteryPercent => &mut self.battery_pct,
            BarOpt::AiUsage => &mut self.ai,
            BarOpt::TrayIcons => &mut self.tray,
        };
        if *f == on {
            return;
        }
        *f = on;
        if o == BarOpt::AiUsage && on {
            self.ai_gen = u64::MAX;
        }
        self.dirty = true;
        self.render();
    }

    /// The extra under this item has closed (or opened): keep its button lit while it is up.
    pub fn set_open_extra(&mut self, e: Option<Extra>) {
        let want = e.and_then(|e| {
            self.slots.iter().position(|s| {
                matches!((s.item, e), (Item::Chevron, Extra::Tray) | (Item::Ai, Extra::Ai) | (Item::Battery, Extra::Battery) | (Item::Net, Extra::Wifi) | (Item::Cc, Extra::ControlCenter) | (Item::Clock, Extra::Calendar) | (Item::Apps, Extra::Launchpad) | (Item::Search, Extra::Spotlight))
            })
        });
        if want != self.open {
            self.open = want;
            self.dirty = true;
            if e.is_some() {
                self.render();
            } else {
                // Closing a flyout comes straight from its click handler. The full-width repaint took
                // ~6 ms before the next input was dispatched; let the next message-loop turn do it.
                unsafe {
                    SetTimer(self.hwnd, TIMER_RENDER, 1, None);
                }
            }
        }
    }

    /// Screen px span of an extra's button, for placing its flyout.
    pub fn extra_span(&self, e: Extra) -> Option<(i32, i32)> {
        let item = match e {
            Extra::Tray => Item::Chevron,
            Extra::Ai => Item::Ai,
            Extra::Battery => Item::Battery,
            Extra::Wifi => Item::Net,
            Extra::ControlCenter => Item::Cc,
            Extra::Calendar => Item::Clock,
            Extra::Settings => Item::Logo,
            Extra::Launchpad => Item::Apps,
            Extra::Spotlight => Item::Search,
        };
        self.slots.iter().find(|s| s.item == item).map(|s| (self.px(s.x), self.px(s.x + s.w)))
    }

    pub fn dpi(&self) -> f64 {
        self.dpi
    }

    pub fn bottom_px(&self) -> i32 {
        self.px(H)
    }

    fn slot_at(&self, x_px: i32) -> Option<usize> {
        let x = x_px as f64 / self.dpi;
        self.slots.iter().position(|s| x >= s.x - GAP && x < s.x + s.w + GAP)
    }

    fn click(&mut self, i: usize) -> Option<BarAct> {
        let s = &self.slots[i];
        let (l, r) = (self.px(s.x), self.px(s.x + s.w));
        match s.item {
            Item::Logo | Item::App | Item::Menu(_) => return self.show_menu(i),
            Item::Chevron => return Some(BarAct::Flyout(Extra::Tray, l, r)),
            Item::Ai => return Some(BarAct::Flyout(Extra::Ai, l, r)),
            Item::Battery => return Some(BarAct::Flyout(Extra::Battery, l, r)),
            Item::Net => return Some(BarAct::Flyout(Extra::Wifi, l, r)),
            Item::Cc => return Some(BarAct::Flyout(Extra::ControlCenter, l, r)),
            Item::Search => return Some(BarAct::Flyout(Extra::Spotlight, l, r)),
            Item::Apps => return Some(BarAct::Flyout(Extra::Launchpad, l, r)),
            Item::Clock => return Some(BarAct::Flyout(Extra::Calendar, l, r)),
        }
    }

    // -------------------------------------------------------------- menus

    fn show_menu(&mut self, mut i: usize) -> Option<BarAct> {
        loop {
            let (entries, acts) = self.menu_entries(self.slots[i].item);
            self.open = Some(i);
            self.dirty = true;
            self.render();
            let result = menu::bar_popup(self.hwnd, &entries, self.px(self.slots[i].x), self.px(H) + 1, self.dpi);
            self.open = None;
            self.hover = None;
            self.dirty = true;
            if let menu::MenuResult::BarClick(x) = result {
                if let Some(next) = self.slot_at(x).filter(|&next| next != i) {
                    if matches!(self.slots[next].item, Item::Logo | Item::App | Item::Menu(_)) {
                        i = next;
                        continue;
                    }
                    self.render();
                    return self.click(next);
                }
            }
            self.render();
            return match result {
                menu::MenuResult::Chosen(row) => self.run(acts.into_iter().nth(row)?),
                _ => None,
            };
        }
    }

    fn menu_entries(&self, item: Item) -> (Vec<Entry>, Vec<Do>) {
        let app = self.display_app_name().to_string();
        match item {
            Item::Logo => self.system_menu(),
            Item::App => split(vec![
                (Entry::item(crate::i18n::fill("Hide {}", &app)), Do::HideApp),
                (Entry::item("Hide Others"), Do::HideOthers),
                (Entry::Sep, Do::None),
                (Entry::item(crate::i18n::fill("Quit {}", &app)), Do::QuitApp),
            ]),
            Item::Menu("File") => split(vec![
                (Entry::item("New Window").gesture("Ctrl+N"), Do::Keys(&[VK_CONTROL, b'N'])),
                (Entry::item("New Tab").gesture("Ctrl+T"), Do::Keys(&[VK_CONTROL, b'T'])),
                (Entry::item("Open…").gesture("Ctrl+O"), Do::Keys(&[VK_CONTROL, b'O'])),
                (Entry::Sep, Do::None),
                (Entry::item("Save").gesture("Ctrl+S"), Do::Keys(&[VK_CONTROL, b'S'])),
                (Entry::item("Save As…").gesture("Ctrl+Shift+S"), Do::Keys(&[VK_CONTROL, VK_SHIFT, b'S'])),
                (Entry::item("Print…").gesture("Ctrl+P"), Do::Keys(&[VK_CONTROL, b'P'])),
                (Entry::Sep, Do::None),
                (Entry::item("Close Window").gesture("Alt+F4"), Do::CloseWindow),
            ]),
            Item::Menu("Edit") => split(vec![
                (Entry::item("Undo").gesture("Ctrl+Z"), Do::Keys(&[VK_CONTROL, b'Z'])),
                (Entry::item("Redo").gesture("Ctrl+Y"), Do::Keys(&[VK_CONTROL, b'Y'])),
                (Entry::Sep, Do::None),
                (Entry::item("Cut").gesture("Ctrl+X"), Do::Keys(&[VK_CONTROL, b'X'])),
                (Entry::item("Copy").gesture("Ctrl+C"), Do::Keys(&[VK_CONTROL, b'C'])),
                (Entry::item("Paste").gesture("Ctrl+V"), Do::Keys(&[VK_CONTROL, b'V'])),
                (Entry::item("Select All").gesture("Ctrl+A"), Do::Keys(&[VK_CONTROL, b'A'])),
                (Entry::Sep, Do::None),
                (Entry::item("Find…").gesture("Ctrl+F"), Do::Keys(&[VK_CONTROL, b'F'])),
                (Entry::Sep, Do::None),
                (Entry::item("Emoji & Symbols").gesture("Win+."), Do::Keys(&[VK_LWIN, 0xBE])),
            ]),
            Item::Menu("View") => split(vec![
                (Entry::item("Enter Full Screen").gesture("F11"), Do::Keys(&[VK_F11])),
                (Entry::Sep, Do::None),
                (Entry::item("Zoom In").gesture("Ctrl+="), Do::Keys(&[VK_CONTROL, 0xBB])),
                (Entry::item("Zoom Out").gesture("Ctrl+-"), Do::Keys(&[VK_CONTROL, 0xBD])),
                (Entry::item("Actual Size").gesture("Ctrl+0"), Do::Keys(&[VK_CONTROL, b'0'])),
            ]),
            Item::Menu("Window") => split(vec![
                (Entry::item("Minimize").gesture("Win+↓"), Do::Minimize),
                (Entry::item("Zoom"), Do::Zoom),
                (Entry::Sep, Do::None),
                (Entry::item("Move to Left Half").gesture("Win+←"), Do::Keys(&[VK_LWIN, 0x25])),
                (Entry::item("Move to Right Half").gesture("Win+→"), Do::Keys(&[VK_LWIN, 0x27])),
                (Entry::Sep, Do::None),
                (Entry::item("Mission Control").gesture("Win+Tab"), Do::KeysNow(&[VK_LWIN, 0x09])),
            ]),
            Item::Menu(_) => split(vec![
                (Entry::item(crate::i18n::fill("{} Help", &app)).gesture("F1"), Do::Keys(&[0x70])),
                (Entry::item("Windows Tips"), Do::Launch("ms-get-started:")),
            ]),
            _ => unreachable!("only menu titles have entries"),
        }
    }

    fn system_menu(&self) -> (Vec<Entry>, Vec<Do>) {
        split(vec![
            (Entry::item("About This PC"), Do::Launch("ms-settings:about")),
            match crate::update::available() {
                Some((v, _)) => (Entry::item(crate::i18n::fill("Update Available: MacDock {}…", &v.to_string())), Do::OpenUpdate),
                None => (Entry::item("Check for MacDock Updates…"), Do::CheckUpdate),
            },
            (Entry::Sep, Do::None),
            (Entry::item("System Settings…"), Do::Launch("ms-settings:")),
            (Entry::item("Microsoft Store…"), Do::Launch("ms-windows-store:")),
            (Entry::Sep, Do::None),
            (Entry::item("Force Quit…").gesture("Ctrl+Shift+Esc"), Do::Launch("taskmgr.exe")),
            (Entry::Sep, Do::None),
            (Entry::item("Sleep"), Do::Sleep),
            (Entry::item("Restart…"), Do::Restart),
            (Entry::item("Shut Down…"), Do::ShutDown),
            (Entry::Sep, Do::None),
            (Entry::item("Lock Screen").gesture("Win+L"), Do::Lock),
            (Entry::Sep, Do::None),
            (Entry::item("Show Battery Percentage").checked(self.battery_pct), Do::Opt(BarOpt::BatteryPercent)),
            (Entry::item("Show AI Usage").checked(self.ai), Do::Opt(BarOpt::AiUsage)),
            (Entry::item("Show Tray Icons").checked(self.tray), Do::Opt(BarOpt::TrayIcons)),
            (Entry::Sep, Do::None),
            (Entry::item("Automatically Hide Dock").checked(self.auto_hide_dock), Do::AutoHide),
            (Entry::item("Open MacDock at Login").checked(at_login()), Do::Login),
            (Entry::item("MacDock Settings…"), Do::Settings),
            (Entry::item("Quit MacDock"), Do::Quit),
        ])
    }

    fn target_ok(&self) -> bool {
        !self.target.0.is_null() && unsafe { IsWindow(self.target) }.as_bool()
    }

    fn run(&mut self, d: Do) -> Option<BarAct> {
        match d {
            Do::None => {}
            Do::Keys(k) => {
                // hand focus back to the app the user was in, then send it the shortcut
                if self.target_ok() {
                    shell::activate(self.target);
                    std::thread::sleep(Duration::from_millis(90));
                    key(k);
                }
            }
            Do::KeysNow(k) => key(k),
            Do::Launch(t) => shell::launch(t),
            Do::HideApp | Do::QuitApp | Do::HideOthers => {
                if self.target_ok() {
                    let pid = shell::window_pid(self.target);
                    for w in self.shell.app_windows() {
                        match d {
                            Do::HideApp if w.pid == pid => shell::minimize(w.hwnd),
                            Do::HideOthers if w.pid != pid => shell::minimize(w.hwnd),
                            Do::QuitApp if w.pid == pid => shell::close(w.hwnd),
                            _ => {}
                        }
                    }
                }
            }
            Do::CloseWindow => {
                if self.target_ok() {
                    shell::close(self.target);
                }
            }
            Do::Minimize => {
                if self.target_ok() {
                    shell::minimize(self.target);
                }
            }
            Do::Zoom => {
                if self.target_ok() {
                    let cmd = if unsafe { IsZoomed(self.target) }.as_bool() { SC_RESTORE } else { SC_MAXIMIZE };
                    unsafe {
                        let _ = PostMessageW(self.target, WM_SYSCOMMAND, WPARAM(cmd as usize), LPARAM(0));
                    }
                }
            }
            Do::Sleep => unsafe {
                let _ = SetSuspendState(false, false, false);
            },
            Do::Restart => {
                if confirm(self.hwnd, crate::i18n::t("Restart now?")) {
                    shell::run_hidden("shutdown.exe", "/r /t 0");
                }
            }
            Do::ShutDown => {
                if confirm(self.hwnd, crate::i18n::t("Shut down now?")) {
                    shell::run_hidden("shutdown.exe", "/s /t 0");
                }
            }
            Do::Lock => unsafe {
                let _ = LockWorkStation();
            },
            Do::AutoHide => return Some(BarAct::ToggleAutoHide),
            Do::Opt(o) => {
                let f = match o {
                    BarOpt::BatteryPercent => &mut self.battery_pct,
                    BarOpt::AiUsage => &mut self.ai,
                    BarOpt::TrayIcons => &mut self.tray,
                };
                *f = !*f;
                let on = *f;
                if o == BarOpt::AiUsage && on {
                    self.ai_gen = u64::MAX; // read the summary again on the next tick
                }
                self.dirty = true;
                self.render();
                return Some(BarAct::Option(o, on));
            }
            Do::Login => toggle_login(),
            Do::Settings => return Some(BarAct::OpenSettings),
            Do::OpenUpdate => {
                if let Some((v, url)) = crate::update::available() {
                    return self.offer_update(&v, &url);
                }
            }
            Do::CheckUpdate => {
                let cur = crate::update::CURRENT;
                match crate::update::check() {
                    Ok(Some((v, url))) => {
                        self.update = true;
                        return self.offer_update(&v, &url);
                    }
                    Ok(None) => inform(self.hwnd, &crate::i18n::fmt!("MacDock {cur} is the latest version.", "MacDock {cur} 已是最新版本。")),
                    Err(e) => inform(self.hwnd, &crate::i18n::fmt!("Could not check for updates: {e}.", "检查更新失败：{e}。")),
                }
                self.update = crate::update::available().is_some();
                self.dirty = true;
                self.render();
            }
            Do::Quit => return Some(BarAct::Quit),
        }
        None
    }

    /// "Install and restart" (the exe is swapped in place, see update::install), or the release page.
    fn offer_update(&mut self, v: &str, url: &str) -> Option<BarAct> {
        let cur = crate::update::CURRENT;
        let q = crate::i18n::fmt!("MacDock {v} is available (you have {cur}).

Install it now? MacDock downloads it, checks it and restarts.

Yes: install and restart
No: open the release page", "发现新版本 MacDock {v}，当前版本为 {cur}。

是否立即安装？MacDock 将下载并校验更新，然后重新启动。

是：安装并重启
否：打开发布页面");
        let t = shell::wide(&q);
        let answer = unsafe { MessageBoxW(self.hwnd, windows::core::PCWSTR(t.as_ptr()), w!("MacDock"), MB_YESNOCANCEL | MB_ICONQUESTION | MB_TOPMOST) };
        if answer == IDNO {
            shell::launch(url);
        }
        if answer != IDYES {
            return None;
        }
        // the download takes seconds: a worker does it and posts WM_UPDATE_DONE back, so the bar and dock keep going
        let (h, v, url) = (self.hwnd.0 as isize, v.to_string(), url.to_string());
        if !crate::update::begin_install() {
            return None; // one is already on its way
        }
        std::thread::spawn(move || {
            let r = crate::update::install(&v);
            crate::update::finish_install(r.map(|()| v.clone()).map_err(|e| (v, url, e)));
            unsafe {
                let _ = PostMessageW(HWND(h as *mut _), WM_UPDATE_DONE, WPARAM(0), LPARAM(0));
            }
        });
        None
    }

    fn update_done(&mut self) -> Option<BarAct> {
        match crate::update::take_install()? {
            Ok(_) => Some(BarAct::Restart),
            Err((v, url, e)) => {
                if confirm(self.hwnd, &crate::i18n::fmt!("Could not install MacDock {v}: {e}.

Open the release page to update by hand?", "安装 MacDock {v} 失败：{e}。

是否打开发布页面手动更新？")) {
                    shell::launch(&url);
                }
                None
            }
        }
    }

    // -------------------------------------------------------------- layout and drawing

    fn display_app_name(&self) -> &str {
        if self.app_name == "File Explorer" { crate::i18n::t("File Explorer") } else { &self.app_name }
    }

    fn font(&self, weight: i32) -> Font {
        Font { face: gfx::ui_face(), px: (FONT_PX * self.dpi).round() as i32, weight }
    }

    fn glyph_font(&self, px: f64) -> Font {
        Font { face: gfx::icon_face(), px: (px * self.dpi).round() as i32, weight: 400 }
    }

    fn text_w(&self, s: &str, f: Font) -> f64 {
        gfx::smooth_text_width(s, f) / self.dpi
    }

    fn battery_text(&self) -> String {
        match self.battery {
            // macOS hides the number by default; we still show it when the battery runs low
            Some((pct, ac, _)) if self.battery_pct || (pct <= 20 && !ac) => format!("{pct}%"),
            _ => String::new(),
        }
    }

    /// Content width (DIPs) of each item.
    fn content_w(&self, it: Item) -> f64 {
        match it {
            Item::Logo => 13.0,
            Item::App => self.text_w(self.display_app_name(), self.font(600)),
            Item::Menu(m) => self.text_w(crate::i18n::t(m), self.font(400)),
            Item::Chevron => self.text_w("\u{E70E}", self.glyph_font(11.0)),
            Item::Ai => 14.0 + if self.ai_label.is_empty() { 0.0 } else { 5.0 + self.text_w(&self.ai_label, self.font(400)) },
            Item::Battery => {
                let t = self.battery_text();
                if t.is_empty() { 26.0 } else { self.text_w(&t, self.font(400)) + 6.0 + 26.0 }
            }
            Item::Net => if matches!(self.net, Net::WifiLimited | Net::WiredLimited) { 17.0 + NET_BANG } else { 17.0 },
            Item::Search => self.text_w("\u{E721}", self.glyph_font(GLYPH_PX)),
            Item::Apps => self.text_w("\u{F0E2}", self.glyph_font(GLYPH_PX)),
            Item::Cc => 17.0,
            Item::Clock => self.text_w(&self.clock, self.font(400)),
        }
    }

    fn layout(&mut self) {
        let mut slots = Vec::new();
        let mut x = SIDE;
        for it in [Item::Logo, Item::App, Item::Menu("File"), Item::Menu("Edit"), Item::Menu("View"), Item::Menu("Window"), Item::Menu("Help")] {
            let w = self.content_w(it) + PAD_X * 2.0;
            slots.push(Slot { item: it, x: x + GAP, w });
            x += w + GAP * 2.0;
        }
        let mut right = vec![];
        if self.tray {
            right.push(Item::Chevron);
        }
        if self.ai && self.ai_available {
            right.push(Item::Ai);
        }
        if self.battery.is_some() {
            right.push(Item::Battery);
        }
        right.extend([Item::Net, Item::Apps, Item::Search, Item::Cc, Item::Clock]);
        let mut x = self.screen_w - SIDE;
        for it in right.into_iter().rev() {
            let w = self.content_w(it) + PAD_X * 2.0;
            x -= w + GAP;
            slots.push(Slot { item: it, x, w });
            x -= GAP;
        }
        self.slots = slots;
    }

    pub fn render(&mut self) {
        if !self.dirty || self.hidden {
            return;
        }
        self.dirty = false;
        self.layout();
        let (w, h) = (self.px(self.screen_w).max(1) as u32, self.px(H).max(1) as u32);
        if self.surface.as_ref().is_none_or(|s| s.w != w || s.h != h) {
            self.surface = Surface::new(w, h);
        }
        let dpi = self.dpi as f32;
        // the content colour: white over the wallpaper, or the opposite of the solid colour once it is mostly solid;
        // always white on the dark strip over a full-screen app
        let text_dark = !self.over_app && if self.solid_mix >= 0.5 { !self.solid_dark } else { self.dark_text };
        let mut pm = Pixmap::new(w, h).unwrap();
        // macOS 26: no bar at all, the content sits on the wallpaper. The bar's own pixels stay at alpha 1 so
        // the whole strip still takes clicks; hover / open highlights go on that layer, under the content.
        if self.over_app {
            // over a full-screen app: a dark strip of its own, so the content reads whatever the app shows under it
            // (it takes the place of the solid bar: poll_covered leaves that off there)
            pm.fill(Color::from_rgba8(0x1E, 0x1C, 0x1C, 0xEB));
        } else {
            pm.fill(Color::from_rgba8(0, 0, 0, 1));
            if self.solid_mix > 0.0 {
                // a maximized window under the bar: a solid bar fades in over it, dark or light by the system theme
                let v = if self.solid_dark { 30 } else { 246 };
                pm.fill(Color::from_rgba8(v, v, v, (self.solid_mix * 255.0).round().max(1.0) as u8));
            }
        }
        let mut content = Pixmap::new(w, h).unwrap();
        for (i, s) in self.slots.iter().enumerate() {
            let lit = if self.open == Some(i) { 0x40 } else if self.hover == Some(i) { 0x30 } else { 0 };
            if lit > 0 {
                if let Some(p) = gfx::rrect(s.x as f32 * dpi, 3.0 * dpi, s.w as f32 * dpi, (H as f32 - 6.0) * dpi, 5.0 * dpi) {
                    let mut paint = Paint::default();
                    if text_dark {
                        paint.set_color_rgba8(0, 0, 0, lit / 2);
                    } else {
                        paint.set_color_rgba8(255, 255, 255, lit);
                    }
                    paint.anti_alias = true;
                    pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
                }
            }
            let cx = (s.x + PAD_X) as f32 * dpi; // content left
            let mid = H as f32 / 2.0 * dpi;
            match s.item {
                Item::Logo => {
                    draw_logo(&mut content, cx, mid, dpi);
                    if self.update {
                        // update available: a small blue dot on the logo's top-right corner, like a badge
                        if let Some(p) = tiny_skia::PathBuilder::from_circle(cx + 13.0 * dpi, mid - 6.5 * dpi, 3.2 * dpi) {
                            let mut paint = Paint::default();
                            paint.set_color_rgba8(0xFF, 0x84, 0x0A, 0xFF); // BGRA: #0A84FF
                            paint.anti_alias = true;
                            content.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
                        }
                    }
                }
                Item::App => self.draw_text(&mut content, self.display_app_name(), self.font(600), cx, mid),
                Item::Menu(m) => self.draw_text(&mut content, crate::i18n::t(m), self.font(400), cx, mid),
                Item::Chevron => self.draw_text(&mut content, "\u{E70E}", self.glyph_font(11.0), cx, mid),
                Item::Ai => {
                    draw_ai_ring(&mut content, cx + 7.0 * dpi, mid, 6.0 * dpi, dpi, self.ai_pct, self.ai_active);
                    if !self.ai_label.is_empty() {
                        self.draw_text(&mut content, &self.ai_label, self.font(400), cx + 19.0 * dpi, mid);
                    }
                }
                Item::Battery => {
                    let t = self.battery_text();
                    self.draw_text(&mut content, &t, self.font(400), cx, mid);
                    let gx = if t.is_empty() { cx } else { cx + (self.text_w(&t, self.font(400)) as f32 + 6.0) * dpi };
                    if let Some((pct, ac, charging)) = self.battery {
                        draw_battery(&mut content, gx, mid - 6.25 * dpi + 1.0 * dpi, 26.0 * dpi, 12.5 * dpi, pct, ac, charging);
                    }
                }
                Item::Net => match self.net {
                    Net::Wired => self.draw_text(&mut content, "\u{E839}", self.glyph_font(GLYPH_PX), cx, mid),
                    Net::Wifi(b) => draw_wifi(&mut content, cx, mid - 6.25 * dpi, 17.0 * dpi, 12.5 * dpi, b, false),
                    Net::WifiLimited => {
                        draw_wifi(&mut content, cx, mid - 6.25 * dpi, 17.0 * dpi, 12.5 * dpi, 0, true);
                        draw_bang(&mut content, cx + (17.0 + NET_BANG as f32 * 0.55) * dpi, mid - 6.25 * dpi, 12.5 * dpi);
                    }
                    Net::WiredLimited => {
                        self.draw_text(&mut content, "\u{E839}", self.glyph_font(GLYPH_PX), cx, mid);
                        draw_bang(&mut content, cx + (17.0 + NET_BANG as f32 * 0.55) * dpi, mid - 6.25 * dpi, 12.5 * dpi);
                    }
                    Net::Off => draw_wifi_slashed(&mut content, cx, mid - 6.25 * dpi, 17.0 * dpi, 12.5 * dpi),
                },
                Item::Search => self.draw_text(&mut content, "\u{E721}", self.glyph_font(GLYPH_PX), cx, mid),
                Item::Apps => self.draw_text(&mut content, "\u{F0E2}", self.glyph_font(GLYPH_PX), cx, mid),
                Item::Cc => draw_cc(&mut content, cx, mid, dpi),
                Item::Clock => self.draw_text(&mut content, &self.clock, self.font(400), cx, mid),
            }
        }
        if text_dark {
            // bright wallpaper: the white glyphs turn black (coloured ones, like a charging battery, stay)
            for px in content.pixels_mut() {
                let (r, g, b) = (px.red(), px.green(), px.blue());
                if r.max(g).max(b) - r.min(g).min(b) < 24 {
                    *px = tiny_skia::PremultipliedColorU8::from_rgba(0, 0, 0, px.alpha()).unwrap();
                }
            }
        } else {
            // dark wallpaper: white content with a soft shadow, like macOS
            let mut shadow = content.clone();
            for px in shadow.pixels_mut() {
                *px = tiny_skia::PremultipliedColorU8::from_rgba(0, 0, 0, (px.alpha() as u16 * 110 / 255) as u8).unwrap();
            }
            gfx::blur(&mut shadow, 2.0 * dpi);
            pm.draw_pixmap(0, (0.5 * dpi).round() as i32, shadow.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
        pm.draw_pixmap(0, 0, content.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        if let Some(sf) = self.surface.as_mut() {
            // replace, not blend: the surface still holds the last frame
            let copy = PixmapPaint { blend_mode: tiny_skia::BlendMode::Source, ..Default::default() };
            sf.pixmap().draw_pixmap(0, 0, pm.as_ref(), &copy, Transform::identity(), None);
            sf.present(self.hwnd, 0, 0);
        }
    }

    /// Look at the wallpaper's top strip: bright means black content, as macOS does.
    fn load_frost(&mut self) {
        let fw = 128u32;
        let fh = (fw as f64 * self.screen_h / self.screen_w).round().max(1.0) as u32;
        if let Some(fr) = gfx::wallpaper(fw, fh) {
            let rows = ((fh as f64 * H / self.screen_h).ceil() as u32 + 1).min(fh);
            let d = fr.data();
            let n = (rows * fw) as usize;
            let sum: f64 = (0..n).map(|p| p * 4).map(|i| 0.0722 * d[i] as f64 + 0.7152 * d[i + 1] as f64 + 0.2126 * d[i + 2] as f64).sum();
            self.dark_text = n > 0 && sum / n as f64 / 255.0 > 0.62;
        }
        self.dirty = true;
    }

    fn draw_text(&self, pm: &mut Pixmap, s: &str, f: Font, x: f32, mid: f32) {
        if let Some(t) = gfx::smooth_text(s, f) {
            let y = (mid - t.height() as f32 / 2.0).round() as i32;
            pm.draw_pixmap(x.round() as i32, y, t.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
    }
}

enum Do {
    None,
    Keys(&'static [u8]),
    KeysNow(&'static [u8]),
    Launch(&'static str),
    HideApp,
    HideOthers,
    QuitApp,
    CloseWindow,
    Minimize,
    Zoom,
    Sleep,
    Restart,
    ShutDown,
    Lock,
    AutoHide,
    Opt(BarOpt),
    Login,
    Settings,
    OpenUpdate,
    CheckUpdate,
    Quit,
}

fn split(v: Vec<(Entry, Do)>) -> (Vec<Entry>, Vec<Do>) {
    v.into_iter().unzip()
}

// ------------------------------------------------------------------ glyphs (pixels)

fn white(a: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(255, 255, 255, a);
    p.anti_alias = true;
    p
}

/// A maximized window is under the bar: an app window on the primary monitor, of its width, reaching the bar's
/// bottom edge (Windows keeps a maximized window under the AppBar space). Any such window, not only the one in
/// front: a small dialog, a floating window or the Start menu over a maximized app leaves the bar over that app,
/// and asking only about the foreground window turned the bar clear for as long as one was open (#37).
unsafe fn covers_bar(bar_px: i32) -> bool {
    // the bar lives on the primary monitor only
    let primary = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if !GetMonitorInfoW(primary, &mut mi).as_bool() {
        return false;
    }
    let mut st = (mi.rcMonitor, bar_px, primary, std::process::id(), false);
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> windows::Win32::Foundation::BOOL {
        let st = &mut *(l.0 as *mut (RECT, i32, windows::Win32::Graphics::Gdi::HMONITOR, u32, bool));
        if covers(h, st.0, st.1, st.2, st.3) {
            st.4 = true;
            return false.into(); // found one: stop
        }
        true.into()
    }
    let _ = EnumWindows(Some(each), LPARAM(&mut st as *mut _ as isize));
    st.4
}

/// This window is an app's maximized window on the bar's monitor. GetWindowRect includes the invisible resize
/// border, hence the slack.
unsafe fn covers(h: HWND, m: RECT, bar_px: i32, primary: windows::Win32::Graphics::Gdi::HMONITOR, me: u32) -> bool {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() || shell::window_pid(h) == me {
        return false;
    }
    // tool windows, and click-through overlays the size of the screen (a GPU vendor's overlay) are no app
    let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
    if ex & (WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0) as isize != 0 {
        return false;
    }
    let mut r = RECT::default();
    if GetWindowRect(h, &mut r).is_err() {
        return false;
    }
    const SLACK: i32 = 16; // the invisible border of a maximized window
    if !(r.left <= m.left + SLACK && r.right >= m.right - SLACK && r.top <= m.top + bar_px + 2 && r.bottom > m.top + bar_px) {
        return false;
    }
    if MonitorFromWindow(h, MONITOR_DEFAULTTONULL) != primary {
        return false;
    }
    let mut cls = [0u16; 64];
    let n = GetClassNameW(h, &mut cls) as usize;
    let cls = String::from_utf16_lossy(&cls[..n]);
    if ["Progman", "WorkerW", "Shell_TrayWnd", "Windows.UI.Core.CoreWindow"].contains(&cls.as_str()) {
        return false;
    }
    // on another virtual desktop, or a suspended store app: there but not shown
    let mut cloaked = 0u32;
    let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
    cloaked == 0
}

fn draw_logo(pm: &mut Pixmap, x: f32, mid: f32, dpi: f32) {
    let s = 13.0 * dpi;
    let cell = s / 2.0;
    let m = 0.6 * dpi;
    for (i, j) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        if let Some(r) = Rect::from_xywh(x + i * cell + m, mid - s / 2.0 + j * cell + m, cell - 2.0 * m, cell - 2.0 * m) {
            pm.fill_rect(r, &white(255), Transform::identity(), None);
        }
    }
}

/// Two switch pills, knob left in the top one and right in the bottom one.
fn draw_cc(pm: &mut Pixmap, x: f32, mid: f32, dpi: f32) {
    let (w, h, gap) = (17.0 * dpi, 7.0 * dpi, 2.0 * dpi);
    let top = mid - (h * 2.0 + gap) / 2.0;
    let stroke = Stroke { width: 1.3 * dpi, ..Default::default() };
    for i in 0..2 {
        let y = top + i as f32 * (h + gap);
        let sw = stroke.width / 2.0;
        if let Some(p) = gfx::rrect(x + sw, y + sw, w - stroke.width, h - stroke.width, h / 2.0 - sw) {
            pm.stroke_path(&p, &white(255), &stroke, Transform::identity(), None);
        }
        let r = 1.8 * dpi;
        let cx = if i == 0 { x + 1.2 * dpi + stroke.width + r } else { x + w - 1.2 * dpi - stroke.width - r };
        if let Some(c) = PathBuilder::from_circle(cx, y + h / 2.0, r) {
            pm.fill_path(&c, &white(255), FillRule::Winding, Transform::identity(), None);
        }
    }
}

/// Wi-Fi as a dot and two arcs (macOS style); missing bars dimmed.
pub fn draw_wifi(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, bars: u8, off: bool) {
    let (cx, cy) = (x + w / 2.0, y + h * 0.95);
    let width = (h * 0.14).max(1.2);
    let stroke = Stroke { width, line_cap: LineCap::Round, ..Default::default() };
    let s45 = std::f32::consts::FRAC_1_SQRT_2;
    for i in 1..=2u8 {
        let r = h * (0.08 + 0.40 * i as f32);
        // a quarter circle from -45° to +45° around straight up, as one cubic
        let (x0, y0, x1) = (cx - r * s45, cy - r * s45, cx + r * s45);
        let k = 0.5523 * r;
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.cubic_to(x0 + k * s45, y0 - k * s45, x1 - k * s45, y0 - k * s45, x1, y0);
        let lit = !off && bars > i;
        if let Some(p) = pb.finish() {
            pm.stroke_path(&p, &white(if lit { 255 } else { 0x4D }), &stroke, Transform::identity(), None);
        }
    }
    let dot = (h * 0.12).max(1.2);
    if let Some(c) = PathBuilder::from_circle(cx, cy - dot, dot) {
        pm.fill_path(&c, &white(if !off && bars >= 1 { 255 } else { 0x4D }), FillRule::Winding, Transform::identity(), None);
    }
}

/// Room (DIPs) for the "!" after a network icon that has no internet.
const NET_BANG: f64 = 5.0;

/// A small "!" centred on x, top at y, h tall: connected, but no internet.
pub fn draw_bang(pm: &mut Pixmap, x: f32, y: f32, h: f32) {
    let width = (h * 0.16).max(1.4);
    let stroke = Stroke { width, line_cap: LineCap::Round, ..Default::default() };
    let mut pb = PathBuilder::new();
    pb.move_to(x, y + h * 0.12);
    pb.line_to(x, y + h * 0.58);
    if let Some(p) = pb.finish() {
        pm.stroke_path(&p, &white(255), &stroke, Transform::identity(), None);
    }
    if let Some(c) = PathBuilder::from_circle(x, y + h * 0.86, width * 0.62) {
        pm.fill_path(&c, &white(255), FillRule::Winding, Transform::identity(), None);
    }
}

/// Wi-Fi with nothing connected: the dimmed fan crossed out.
pub fn draw_wifi_slashed(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32) {
    draw_wifi(pm, x, y, w, h, 0, true);
    let width = (h * 0.14).max(1.2);
    let stroke = Stroke { width, line_cap: LineCap::Round, ..Default::default() };
    let (cx, s) = (x + w / 2.0, h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(cx - s, y + h * 0.02);
    pb.line_to(cx + s, y + h * 1.0);
    if let Some(p) = pb.finish() {
        pm.stroke_path(&p, &white(255), &stroke, Transform::identity(), None);
    }
}

/// AI usage: a ring filled to the worst limit's percentage (colour by level), a dot in the middle while tokens burn.
fn draw_ai_ring(pm: &mut Pixmap, cx: f32, cy: f32, r: f32, dpi: f32, pct: Option<f64>, live: bool) {
    let sw = 1.9 * dpi;
    let ring = |pm: &mut Pixmap, from: f32, to: f32, paint: &Paint| {
        let mut pb = PathBuilder::new();
        let n = ((to - from) / 0.12).ceil().max(2.0) as usize;
        for i in 0..=n {
            let t = from + (to - from) * i as f32 / n as f32;
            let (x, y) = (cx + r * t.sin(), cy - r * t.cos());
            if i == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        if let Some(p) = pb.finish() {
            let st = Stroke { width: sw, line_cap: tiny_skia::LineCap::Round, ..Default::default() };
            pm.stroke_path(&p, paint, &st, Transform::identity(), None);
        }
    };
    let tau = std::f32::consts::TAU;
    ring(pm, 0.0, tau, &white(0x55));
    if let Some(p) = pct.filter(|p| *p > 0.0) {
        let (r_, g, b) = crate::fly_ai::level(p);
        let mut paint = Paint::default();
        paint.set_color_rgba8(b, g, r_, 255); // surfaces are BGRA
        paint.anti_alias = true;
        ring(pm, 0.0, tau * (p.min(100.0) / 100.0) as f32, &paint);
    }
    if live {
        if let Some(c) = PathBuilder::from_circle(cx, cy, 2.2 * dpi) {
            pm.fill_path(&c, &white(0xF0), FillRule::Winding, Transform::identity(), None);
        }
    }
}

/// macOS battery: outline, fill by charge, terminal nub, bolt while plugged in.
pub fn draw_battery(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, pct: u8, plugged: bool, charging: bool) {
    let nub_w = (w * 0.07).max(1.5);
    let body_w = w - nub_w - w * 0.03;
    let stroke = (h * 0.085).max(1.0);
    let r = h * 0.3;
    if let Some(p) = gfx::rrect(x + stroke / 2.0, y + stroke / 2.0, body_w - stroke, h - stroke, r) {
        pm.stroke_path(&p, &white(0x8C), &Stroke { width: stroke, ..Default::default() }, Transform::identity(), None);
    }
    let nub_h = h * 0.36;
    if let Some(p) = gfx::rrect(x + w - nub_w, y + (h - nub_h) / 2.0, nub_w, nub_h, nub_w / 2.0) {
        pm.fill_path(&p, &white(0x8C), FillRule::Winding, Transform::identity(), None);
    }
    let inset = stroke + (h * 0.09).max(1.0);
    let (iw, ih) = (body_w - 2.0 * inset, h - 2.0 * inset);
    let fill_w = (iw * pct as f32 / 100.0).max(if pct > 0 { ih * 0.5 } else { 0.0 });
    let (cr, cg, cb) = if charging {
        (0x34, 0xC7, 0x59)
    } else if pct <= 10 && !plugged {
        (0xFF, 0x45, 0x3A)
    } else if pct <= 20 && !plugged {
        (0xFF, 0x9F, 0x0A)
    } else {
        (255, 255, 255)
    };
    let ir = (r - inset + stroke / 2.0).max(0.5);
    if fill_w > 0.0 {
        if let Some(p) = gfx::rrect(x + inset, y + inset, fill_w, ih, ir) {
            let mut paint = Paint::default();
            paint.set_color_rgba8(cb, cg, cr, 255);
            paint.anti_alias = true;
            pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
    if plugged {
        let (bh, bw) = (h * 0.86, h * 0.86 * 0.56);
        let (cx, cy) = (x + stroke / 2.0 + (body_w - stroke) / 2.0, y + h / 2.0);
        let mut pb = PathBuilder::new();
        pb.move_to(cx + bw * 0.12, cy - bh / 2.0);
        pb.line_to(cx - bw * 0.50, cy + bh * 0.08);
        pb.line_to(cx - bw * 0.02, cy + bh * 0.08);
        pb.line_to(cx - bw * 0.12, cy + bh / 2.0);
        pb.line_to(cx + bw * 0.50, cy - bh * 0.08);
        pb.line_to(cx + bw * 0.02, cy - bh * 0.08);
        pb.close();
        if let Some(p) = pb.finish() {
            let mut rim = Paint::default();
            rim.set_color_rgba8(0, 0, 0, 0xA0);
            rim.anti_alias = true;
            let s = Stroke { width: (h * 0.14).max(1.2), line_join: tiny_skia::LineJoin::Round, ..Default::default() };
            pm.stroke_path(&p, &rim, &s, Transform::identity(), None);
            pm.fill_path(&p, &white(255), FillRule::Winding, Transform::identity(), None);
        }
    }
}

#[cfg(test)]
mod net_icon_tests {
    use super::*;

    /// The network icon states side by side on a dark strip, to target/net_icons.png
    /// (cargo test net_icons_snapshot -- --ignored).
    #[test]
    #[ignore]
    fn net_icons_snapshot() {
        let s = 4.0f32; // big, to judge the shapes
        let (w, h) = ((5.0 * 30.0 * s) as u32, (24.0 * s) as u32);
        let mut pm = Pixmap::new(w, h).unwrap();
        pm.fill(Color::from_rgba8(40, 44, 52, 255));
        let (y, ih) = (6.0 * s, 12.5 * s);
        draw_wifi(&mut pm, 6.0 * s, y, 17.0 * s, ih, 3, false);
        draw_wifi(&mut pm, 36.0 * s, y, 17.0 * s, ih, 0, true);
        draw_bang(&mut pm, (36.0 + 17.0 + NET_BANG as f32 * 0.55) * s, y, ih);
        draw_wifi_slashed(&mut pm, 66.0 * s, y, 17.0 * s, ih);
        draw_wifi(&mut pm, 96.0 * s, y, 17.0 * s, ih, 1, false);
        let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
        let path = format!(r"{}/target/net_icons.png", env!("CARGO_MANIFEST_DIR"));
        assert!(crate::gfx::save_png(&path, w, h, pm.data()));
    }
}
