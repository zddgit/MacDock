//! The dock (port of DockWindow.cs): frosted plate, cosine magnification, launch and attention bounces,
//! running dots, unread badges, hover label, Trash, drag to reorder or remove, context menus, auto-hide and
//! an AppBar so maximized windows stop above it. One layered window that tiny-skia paints straight into.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, Pattern, PathBuilder, Pixmap, PixmapPaint,
    Point, Rect, SpreadMode, Stroke, Transform,
};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use crate::display::Display;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::{SHEmptyRecycleBinW, ABE_BOTTOM, ABE_LEFT, ABE_RIGHT, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA};

use crate::config::DockEdge;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::badges;
use crate::config::{Config, APPS_ITEM};
use crate::gfx::{self, Font, Surface};
use crate::menu::{self, Anchor, Entry};
use crate::shell::{self, eq_ic, AppWindow, Shell};
use crate::{push, taskbar, tile, Ev};

// macOS: the glass above and below a tile is ~35% of the tile (tiles fill ~88% of their box)
const PAD: f64 = 13.0;
const RADIUS: f64 = 24.0;
const PAD_X: f64 = 8.0;
const CB_APPBAR: u32 = WM_APP + 1;
const TIMER_REFRESH: usize = 1;
const TIMER_DISPLAY: usize = 2;
const TIMER_EDGE: usize = 3;
const TIMER_TOASTS: usize = 4;
const TIMER_BACKDROP: usize = 5;
const TIMER_BACKDROP_RECHECK: usize = 6;
/// slideshows, Spotlight and live wallpapers change the desktop without telling anyone
const TIMER_WALLPAPER: usize = 7;
/// after a wallpaper change: look again while the new one fades in
const TIMER_WALLPAPER_SETTLE: usize = 8;
/// Christmas: a step of the brushed-off snow growing back
const TIMER_SNOW: usize = 9;
/// changes behind the plate (video, a window dragged) repaint at most this often; hover and magnify stay at full rate
const BACKDROP_FPS: f64 = 30.0;
const ABN_POSCHANGED: usize = 1;
const ABN_FULLSCREENAPP: usize = 2;
const HSHELL_FLASH: usize = 0x8006;
const SPI_SETDESKWALLPAPER: usize = 0x14;
const TRASH: &str = "shell:RecycleBinFolder";
const WM_MOUSELEAVE: u32 = 0x02A3;
const ATTENTION_HOP: f64 = 0.5;
const ATTENTION_CYCLE: f64 = 1.1;
const LAUNCH_PERIOD: f64 = 0.62;
/// seconds the pointer rests on an app with several windows before they fan out
const FAN_DWELL: f64 = 0.4;
/// Files held over a running app's icon this long bring its window up, to drop them into it (#34).
const SPRING_DWELL: f64 = 0.8;
/// how often the bottom edge is looked at while the dock is slid away, in ms
const EDGE_MS: u32 = 60;
/// seconds the pointer has to rest on the bottom edge before the dock comes up over a full-screen app: long
/// enough that reaching for a video's seek bar or a game's bottom row does not bring it up by accident
const FS_DWELL: f64 = 0.25;
/// the most running dots an app gets (one per window up to this)
const MAX_DOTS: usize = 3;
/// centre to centre of two running dots, DIPs
const DOT_STEP: f64 = 6.5;

// ------------------------------------------------------------------ window messages → events
// The window procedure only queues events; the main loop handles them. That keeps re-entrant calls
// (UpdateLayeredWindow, ShowWindow… send messages synchronously) away from the dock's state.

pub enum DockEv {
    Wake,
    Down,
    Up,
    RightUp,
    /// the wheel button was let go: another window of the app under it
    MiddleUp,
    Refresh,
    DisplayChanged,
    DisplaySettled,
    Edge,
    Toasts,
    Wallpaper,
    WallpaperCheck,
    WallpaperSettle,
    Flash(isize),
    AppBar(usize, isize),
    /// something behind the plate changed (true: windows moved; false: a window drew)
    Backdrop(bool),
    BackdropTick,
    BackdropReady, // the capture worker finished new strips
    /// look again shortly after windows changed: a window opening is still cloaked during its animation
    BackdropRecheck,
    /// files are being dragged over the dock (true) or left / were dropped (false)
    DragFiles(bool),
    /// files dropped at screen px (x, y)
    DropFiles(Vec<String>, i32, i32),
    /// a card of the window fan was clicked: bring this window up
    FanPick(isize),
}

/// What the dock wants done by the app around it.
pub enum Act {
    Quit,
    Fullscreen,
    /// minimize these windows (the genie animates `fg` into its icon first)
    Minimize { fg: HWND, wins: Vec<HWND> },
    /// restore these minimized windows (back to front) and bring `front` forward
    Restore { front: HWND, minimized: Vec<HWND> },
    OpenSettings,
    OpenLaunchpad,
}

thread_local! {
    static TRACKING: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static PRIMARY_HWND: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static SHELLHOOK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn fresh_used(layer: &Option<([u32; 6], Pixmap, i32, i32)>, key: &[u32; 6]) -> bool {
    layer.as_ref().is_some_and(|l| &l.0 == key)
}

/// Quantize a glass-cache coordinate. `as u32` turns every negative into 0, so a left dock's slide
/// (the plate moves to negative x) reused one layer and the glass stayed while the icons left.
fn glass_key_px(v: f32) -> u32 {
    (v * 16.0).round() as i32 as u32
}


fn ev(h: HWND, e: DockEv) {
    push(Ev::Dock(h, e));
}

/// Close All Windows asks first from this many windows on. The item is only there for an app with two or more,
/// so asking at two would mean always asking, and two windows are quickly opened again; from three on, a slip onto
/// the item would close a whole set of windows.
const CONFIRM_CLOSE_ALL: usize = 3;

fn close_all_asks(windows: usize) -> bool {
    windows >= CONFIRM_CLOSE_ALL
}

/// "Close all 4 windows of Chrome?", OK / Cancel. Each window still gets a plain WM_CLOSE after an OK, so an app
/// with unsaved work asks about it as usual.
fn confirm_close_all(owner: HWND, app: &str, windows: usize) -> bool {
    let q = crate::i18n::t("Close all {n} windows of {app}?").replace("{n}", &windows.to_string()).replace("{app}", app);
    let q = shell::wide(&q);
    unsafe { MessageBoxW(owner, PCWSTR(q.as_ptr()), w!("MacDock"), MB_OKCANCEL | MB_ICONQUESTION | MB_TOPMOST) == IDOK }
}

/// An app's windows are up above its icon: the picker's previews, or the fan of cards.
fn previews_open() -> bool {
    crate::picker::is_open() || crate::fan::is_open()
}

fn previews_hide() {
    crate::picker::hide();
    crate::fan::hide();
}

/// The pointer is the user's to point with: no button held, not hidden and not confined by the app in front.
fn pointer_free() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
    unsafe {
        if [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|k| GetAsyncKeyState(k.0 as i32) < 0) {
            return false;
        }
        let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        if GetCursorInfo(&mut ci).is_ok() && (ci.flags.0 & CURSOR_SHOWING.0 == 0 || ci.hCursor.is_invalid()) {
            return false;
        }
        let mut clip = windows::Win32::Foundation::RECT::default();
        if GetClipCursor(&mut clip).is_ok() {
            let (x, y) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
            let (w, h) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
            if clip.left > x || clip.top > y || clip.right < x + w || clip.bottom < y + h {
                return false;
            }
        }
        true
    }
}

fn shift_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
    unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) < 0 }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEMOVE => {
            if TRACKING.get() != h.0 as isize {
                let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut t);
                TRACKING.set(h.0 as isize);
            }
            ev(h, DockEv::Wake);
        }
        WM_MOUSELEAVE => {
            if TRACKING.get() == h.0 as isize { TRACKING.set(0); }
            ev(h, DockEv::Wake);
        }
        WM_LBUTTONDOWN => ev(h, DockEv::Down),
        WM_LBUTTONUP => ev(h, DockEv::Up),
        WM_RBUTTONUP => ev(h, DockEv::RightUp),
        WM_MBUTTONUP => ev(h, DockEv::MiddleUp),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER => match w.0 {
            TIMER_REFRESH => ev(h, DockEv::Refresh),
            TIMER_DISPLAY => ev(h, DockEv::DisplaySettled),
            TIMER_EDGE => ev(h, DockEv::Edge),
            TIMER_TOASTS => ev(h, DockEv::Toasts),
            TIMER_WALLPAPER => ev(h, DockEv::WallpaperCheck),
            TIMER_WALLPAPER_SETTLE => ev(h, DockEv::WallpaperSettle),
            TIMER_SNOW => ev(h, DockEv::Wake),
            TIMER_BACKDROP_RECHECK => {
                let _ = KillTimer(h, TIMER_BACKDROP_RECHECK);
                ev(h, DockEv::BackdropRecheck);
            }
            TIMER_BACKDROP => {
                let _ = KillTimer(h, TIMER_BACKDROP);
                ev(h, DockEv::BackdropTick);
            }
            _ => {}
        },
        WM_DISPLAYCHANGE => ev(h, DockEv::DisplayChanged),
        // we size the window ourselves on every frame; don't let Windows apply its suggested rect
        WM_DPICHANGED => {
            ev(h, DockEv::DisplayChanged);
            return LRESULT(0);
        }
        WM_SETTINGCHANGE if w.0 == SPI_SETDESKWALLPAPER => ev(h, DockEv::Wallpaper),
        CB_APPBAR => ev(h, DockEv::AppBar(w.0, l.0)),
        crate::backdrop::WM_BACKDROP if w.0 == 2 => ev(h, DockEv::BackdropReady),
        crate::backdrop::WM_BACKDROP => ev(h, DockEv::Backdrop(w.0 == 1)),
        crate::fan::WM_FAN_PICK => ev(h, DockEv::FanPick(w.0 as isize)),
        // the window picker closed a window: look at the windows again now, not at the next refresh
        crate::picker::WM_DOCK_REFRESH => ev(h, DockEv::Refresh),
        // the session is ending and we may not get another chance: put the taskbar back now
        WM_ENDSESSION if w.0 != 0 => {
            taskbar::restore(false);
            crate::genie::restore_system_animation();
        }
        WM_DESTROY if PRIMARY_HWND.get() == h.0 as isize => PostQuitMessage(0),
        // HSHELL_FLASH: an app flashes its taskbar button (FlashWindowEx) asking for attention. It is
        // HSHELL_REDRAW (6, the title changed) plus the high bit, so compare it whole: masked, every title change
        // of a window in the background bounced its icon (a terminal with a spinner in its title: forever).
        m if m != 0 && m == SHELLHOOK.get() => {
            if w.0 == HSHELL_FLASH {
                ev(h, DockEv::Flash(l.0));
            }
        }
        _ => {}
    }
    DefWindowProcW(h, msg, w, l)
}

pub fn create_window() -> HWND {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let class = w!("MacDockRs");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            class, w!("MacDock"), WS_POPUP, 0, 0, 1, 1, HWND::default(), HMENU::default(), hinst, None,
        )
        .unwrap()
    }
}

// ------------------------------------------------------------------ dock items

struct Item {
    key: String,
    name: String,
    launch: Option<String>,
    aumid: Option<String>,
    profile_directory: Option<String>,
    exe: Option<String>,
    trash: bool,
    stack: bool,       // the Downloads stack
    batteries: bool,   // the wireless batteries tile (wireless.rs)
    /// a pinned folder (Documents): a click opens it in Explorer; it has no windows of its own
    folder: bool,
    /// width in icon widths: 1 for an icon, more for a dock widget (which does not magnify)
    wide: f64,
    sep_before: bool,  // a divider goes before this item
    icon: Option<Rc<Pixmap>>,
    wins: Vec<AppWindow>,
    /// the app's windows in the order they turned up, which stays put (wins is by z-order and reshuffles with
    /// every focus change): what a click steps through and the order the picker shows them in
    ring: Vec<isize>,
    // animation state, DIPs
    scale: f64,
    presence: f64,
    leaving: bool,
    x: f64,
    size: f64,
    bounce_t: f64,
    launching: bool,
    launch_started: Instant,
    wins_at_launch: usize,
    attention: bool,
    attention_bounce: bool,
    attention_started: Instant,
    /// the last flash of this app's request; a flash soon after its bounces ended is the same request
    attention_last: Option<Instant>,
    dot: f64,
    /// how many running dots are drawn, eased towards the window count (1.0 ..= MAX_DOTS)
    dots: f64,
    /// the running dot is drawn dark: the glass right under it is light
    dot_dark: bool,
    badge: u32,
    badge_text: Option<(u32, Pixmap)>,
}

impl Item {
    fn new(key: String, name: String, icon: Option<Rc<Pixmap>>, presence: f64) -> Item {
        Item {
            key, name, launch: None, aumid: None, profile_directory: None, exe: None, trash: false, stack: false, batteries: false, folder: false, wide: 1.0, sep_before: false, icon, wins: Vec::new(), ring: Vec::new(),
            scale: 1.0, presence, leaving: false, x: 0.0, size: 0.0, bounce_t: 0.0,
            launching: false, launch_started: Instant::now(), wins_at_launch: 0,
            attention: false, attention_bounce: false, attention_started: Instant::now(), attention_last: None,
            dot: 0.0, dots: 1.0, dot_dark: false, badge: 0, badge_text: None,
        }
    }

    /// A real app (not the Trash, a stack, the batteries tile or the Apps item).
    fn is_app(&self) -> bool {
        !self.trash && !self.stack && !self.batteries && self.launch.as_deref() != Some(APPS_ITEM)
    }

    fn running(&self) -> bool {
        !self.wins.is_empty()
    }

    fn pinned(&self) -> bool {
        self.key.starts_with("pin:")
    }

    fn match_score(&self, w: &AppWindow) -> Option<u8> {
        let same_exe = self.exe.as_deref().zip(w.exe.as_deref())
            .is_some_and(|(a, b)| eq_ic(a, b) || launcher_of(a, b));
        if let Some(profile) = &self.profile_directory {
            if !same_exe { return None; }
            if let Some(actual) = &w.profile_directory {
                return eq_ic(profile, actual).then_some(4);
            }
            // Chromium also uses normalized profile directory names in window AppIDs.
            if let Some((_, suffix)) = w.window_aumid.as_deref().and_then(|s| s.rsplit_once('.')) {
                if eq_ic(&profile.replace(' ', ""), suffix) { return Some(4); }
            }
        }
        if let Some(pin) = &self.aumid {
            if w.window_aumid.as_deref().is_some_and(|id| eq_ic(pin, id)) { return Some(3); }
            if w.window_aumid.is_none() && w.aumid.as_deref().is_some_and(|id| eq_ic(pin, id)) { return Some(2); }
        }
        if self.profile_directory.is_some() && (w.window_aumid.is_some() || w.profile_directory.is_some()) { return None; }
        if same_exe { return Some(1); }
        None
    }

}

/// The Apps icon, drawn: nine coloured squares on a light tile, the way macOS 26 draws it. A full square at
/// 256 px, which `tile::make` shapes and shadows like every other icon.
fn apps_icon() -> Option<Pixmap> {
    let n = 256.0;
    let mut pm = Pixmap::new(256, 256)?;
    let mut bg = Paint::default();
    bg.shader = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(0.0, n),
        vec![GradientStop::new(0.0, Color::from_rgba8(0xFD, 0xFD, 0xFE, 255)), GradientStop::new(1.0, Color::from_rgba8(0xD6, 0xDA, 0xE2, 255))],
        SpreadMode::Pad,
        Transform::identity(),
    )?;
    pm.fill_rect(Rect::from_xywh(0.0, 0.0, n, n)?, &bg, Transform::identity(), None);
    const COLOURS: [(u8, u8, u8); 9] = [
        (0xFF, 0x45, 0x3A), (0xFF, 0x9F, 0x0A), (0xFF, 0xD6, 0x0A),
        (0x30, 0xD1, 0x58), (0x40, 0xC8, 0xE0), (0x0A, 0x84, 0xFF),
        (0x5E, 0x5C, 0xE6), (0xBF, 0x5A, 0xF2), (0xFF, 0x37, 0x5F),
    ];
    let (size, gap) = (50.0, 17.0);
    let start = (n - (3.0 * size + 2.0 * gap)) / 2.0;
    for (k, &(r, g, b)) in COLOURS.iter().enumerate() {
        let (x, y) = (start + (k % 3) as f32 * (size + gap), start + (k / 3) as f32 * (size + gap));
        let Some(path) = gfx::rrect(x, y, size, size, 14.0) else { continue };
        let mut p = Paint::default();
        p.anti_alias = true;
        // a little lighter at the top, like a lit glass chip (pixels are BGRA here, as Windows hands icons over)
        let lift = |c: u8| c.saturating_add(((255 - c) as f32 * 0.22) as u8);
        p.shader = LinearGradient::new(
            Point::from_xy(0.0, y),
            Point::from_xy(0.0, y + size),
            vec![GradientStop::new(0.0, Color::from_rgba8(lift(b), lift(g), lift(r), 255)), GradientStop::new(1.0, Color::from_rgba8(b, g, r, 255))],
            SpreadMode::Pad,
            Transform::identity(),
        )?;
        pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
    Some(pm)
}

/// Squirrel apps are pinned through …\App\Update.exe while their windows belong to …\App\app-1.2.3\App.exe:
/// the launcher's folder owns everything below it (same rule as DockItem.LauncherOf).
fn best_pinned_match(items: &[Item], w: &AppWindow) -> Option<usize> {
    let (mut high, mut owner) = (0, None);
    for (i, it) in items.iter().enumerate().filter(|(_, it)| it.pinned()) {
        if let Some(score) = it.match_score(w) {
            if score > high { high = score; owner = Some(i); }
            else if score == high { owner = None; }
        }
    }
    owner
}

fn running_identity(w: &AppWindow) -> String {
    if let Some(profile) = &w.profile_directory {
        let app = w.aumid.as_deref().or(w.exe.as_deref()).unwrap_or("unknown");
        return format!("{}#profile:{}", app, profile).to_lowercase();
    }
    w.aumid.clone().or(w.exe.clone()).unwrap_or_else(|| w.pid.to_string()).to_lowercase()
}

fn launcher_of(pinned: &str, running: &str) -> bool {
    let p = std::path::Path::new(pinned);
    let (Some(dir), Some(file)) = (p.parent(), p.file_name()) else { return false };
    let prefix = format!("{}\\", dir.to_string_lossy());
    if running.len() <= prefix.len() || !running.is_char_boundary(prefix.len()) || !eq_ic(&running[..prefix.len()], &prefix) {
        return false;
    }
    let file = file.to_string_lossy();
    let run_file = std::path::Path::new(running).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    eq_ic(&file, "Update.exe") || eq_ic(&file, &run_file)
}

/// The window a click goes to from `cur`: the next one in the ring that is still there, round and round.
/// None when `cur` is not in the ring or no other window is left.
fn next_in_ring(ring: &[isize], cur: isize, alive: impl Fn(isize) -> bool) -> Option<isize> {
    let at = ring.iter().position(|&h| h == cur)?;
    (1..ring.len()).map(|k| ring[(at + k) % ring.len()]).find(|&h| alive(h))
}

/// Keep `ring` to the windows that are still there, in the order it has them, with new ones at the end.
fn update_ring(ring: &mut Vec<isize>, now: &[isize]) {
    ring.retain(|h| now.contains(h));
    for h in now {
        if !ring.contains(h) {
            ring.push(*h);
        }
    }
}

pub fn approach(v: f64, target: f64, k: f64) -> f64 {
    let v = v + (target - v) * k;
    if (target - v).abs() < 0.002 { target } else { v }
}

/// Primary screen size in DIPs and its scale. Read fresh each time: monitors come and go.
pub fn primary_screen() -> (f64, f64, f64) {
    Display::primary().dimensions()
}

fn now_secs(t: Instant, base: Instant) -> f64 {
    t.saturating_duration_since(base).as_secs_f64()
}

/// With auto-hide on, the plate comes out while no app is in front (the desktop), while the pointer
/// peeks it out, or during the leave delay. Otherwise it stays in.
fn auto_hide_show(desktop: bool, peeking: bool, since_near: f64, hide_delay_ms: f64) -> bool {
    desktop || peeking || since_near < hide_delay_ms / 1000.0
}

/// The auto-hidden dock may rest at its hidden end only while an app is in front, the pointer is not
/// peeking, and the leave delay has passed. On the desktop it stays out instead of sleeping off screen.
fn auto_hide_rests_hidden(desktop: bool, peeking: bool, since_near: f64) -> bool {
    !desktop && !peeking && since_near >= 0.35
}

// ------------------------------------------------------------------ the dock

pub struct Dock {
    pub hwnd: HWND,
    pub cfg: Config,
    pub display: Display,
    pub config_dirty: bool,
    shell: Shell,
    pub dpi: f64,
    screen_w: f64,
    screen_h: f64,
    fit_b: f64,
    win_w: f64,
    win_h: f64,
    items: Vec<Item>,
    icons: HashMap<String, (String, Option<Rc<Pixmap>>)>, // name + icon per item key, kept across app restarts
    surface: Option<Surface>,
    drawn: Vec<u64>, // everything the last rendered frame depended on; same again = skip the frame
    frost: Option<Pixmap>,
    glass: Option<Pixmap>, // the wallpaper at half the screen's pixels, lightly blurred: what Liquid Glass shows
    system_dark: bool,
    wall_settle: u8, // looks left while a new wallpaper fades in
    wall_sig: (u64, u8), // gfx::wallpaper_sig at the last desktop render, and quiet checks since then
    backdrop: Option<crate::backdrop::Backdrop>, // live captures of the windows behind the plate
    backdrop_gen: u64,
    bd_due: (bool, bool), // backdrop events waiting for the next allowed repaint: (frames, layout)
    bd_last: f64,
    bd_timer: bool,
    wall_strip: Option<(windows::Win32::Foundation::RECT, usize, Pixmap)>, // the wallpaper under the plate, scaled once
    over: Option<Pixmap>, // icons, rim, labels: everything drawn over the glass
    glass_layer: Option<([u32; 6], Pixmap, i32, i32)>, // the finished glass, kept while the plate and what is behind stay put
    behind: Option<(windows::Win32::Foundation::RECT, u64, usize, Pixmap)>, // the composed backdrop, kept while nothing behind changes
    label: Option<(String, Pixmap)>,
    label_alpha: f64,
    menu_up: bool, // a dock menu is open: no hover label over it
    drag_files: bool, // files are dragged over the dock: publish drop zones
    label_at: (f64, f64, f64, f64),
    hovered: Option<usize>,
    plate_left: f64,
    plate_w: f64,
    seps: Vec<f64>,
    running_now: HashMap<String, serde_json::Value>, // unpinned apps running at the last refresh
    clock: Instant,
    last_t: f64,
    pub awake: bool,
    /// the window is off screen and nothing is drawn: a full-screen app is in front and the dock is not peeking
    hidden: bool,
    /// a full-screen app is in front on this screen: the dock stays away, and (FullscreenReveal) comes up over
    /// it while the pointer rests on the bottom edge
    fullscreen: bool,
    /// since when the pointer has been resting on the bottom edge under a full-screen app
    fs_edge_since: Option<Instant>,
    sig: String,
    refreshes: u32,
    appbar: bool,
    reserved: Option<windows::Win32::Foundation::RECT>,
    // auto-hide
    hide: f64,
    peek_until: Instant,
    last_near: Instant,
    // press / drag
    pressed: Option<String>,
    press_pt: (f64, f64),
    dragging: bool,
    drag_out: bool,
    drag_x: f64,
    // the last foreground window that isn't ours
    pub last_app: HWND,
    // badges
    seen: Option<badges::Seen>,
    /// icon size / magnification / tiles changed while a slider was dragged: cut the icons again on release
    look_pending: bool,
    toasts: Vec<(String, i64)>,
    toast_job: Option<Arc<Mutex<Option<Vec<(String, i64)>>>>>,
    /// the item the pointer rests on, since when, and whether its window fan was opened this time
    fan_hover: Option<(String, Instant, bool)>,
    /// files dragged over a running app's icon: which app, since when, and whether its window came up already
    spring: Option<(String, Instant, bool)>,
    /// Christmas: the snow lying on the plate, brushed off by the pointer
    snow: crate::dock_snow::Pile,
    /// the device list generation, icon px, and whether the tile was the side-dock square
    batt_drawn: (u64, u32, bool),
    /// The Trash and Downloads tiles as the shell worker last resolved them (see shell_tiles), and its generation.
    tiles_seen: u64,
    dl_dir: Option<String>,
    dl_icon: Option<Rc<Pixmap>>,
    trash_icon: Option<Rc<Pixmap>>,
}

/// No app is in front: the desktop (or Show Desktop) has the foreground, or a window of ours does
/// (menus and Settings must not put the dock away). Auto-hide shows the dock in the first case and
/// lets it slide out in the second.
fn desktop_in_front() -> bool {
    let fg = unsafe { GetForegroundWindow() };
    fg.0.is_null() || crate::is_desktop(fg) || shell::window_pid(fg) == std::process::id()
}

impl Dock {
    fn b(&self) -> f64 {
        self.cfg.icon_size.min(self.fit_b)
    }
    /// Distance from the plate to the bottom of the screen (Settings: Distance from the screen edge). The window,
    /// the AppBar strip and everything drawn on the plate are placed from it, so they all move together.
    fn bottom_gap(&self) -> f64 {
        self.cfg.dock_gap
    }

    /// The batteries tile follows the edge: a wide chip on the bottom, one square on the sides.
    fn repaint_batteries(&mut self) {
        let Some(i) = self.items.iter().position(|it| it.batteries) else { return };
        let (devs, gen) = crate::wireless::devices();
        if devs.is_empty() {
            return;
        }
        let px = self.icon_px();
        let square = self.edge().vertical();
        self.items[i].wide = if square { 1.0 } else { crate::wireless::card_wide(&devs) };
        self.items[i].icon = if square { crate::wireless::square(px, &devs) } else { crate::wireless::card(px, &devs) }.map(Rc::new);
        self.items[i].name = crate::wireless::label(&devs);
        self.batt_drawn = (gen, px, square);
    }

    /// The dock created for the primary monitor. It keeps the taskbar hidden and records recent apps
    /// even after a side position moves its window onto another screen.
    fn main_dock(&self) -> bool {
        PRIMARY_HWND.get() == self.hwnd.0 as isize
    }

    fn edge(&self) -> DockEdge {
        DockEdge::parse(&self.cfg.dock_position)
    }

    pub fn pour(&self) -> crate::genie::Pour {
        match self.edge() {
            DockEdge::Left => crate::genie::Pour::Left,
            DockEdge::Right => crate::genie::Pour::Right,
            DockEdge::Bottom => crate::genie::Pour::Down,
        }
    }

    /// Screen length the icons are stacked along, in DIPs. A side dock on the primary monitor
    /// leaves the menu bar's strip clear.
    fn along_limit(&self) -> f64 {
        if self.edge().vertical() {
            let inset = if self.display.primary && self.cfg.menu_bar { 30.0 } else { 0.0 };
            (self.screen_h - inset).max(1.0)
        } else {
            self.screen_w
        }
    }

    fn along(&self, mx: f64, my: f64) -> f64 {
        if self.edge().vertical() { my } else { mx }
    }

    /// How far the plate has slid off its edge, in window DIPs (x, y).
    fn slide_offset(&self) -> (f64, f64) {
        let s = self.slide();
        match self.edge() {
            DockEdge::Bottom => (0.0, s),
            DockEdge::Left => (-s, 0.0),
            DockEdge::Right => (s, 0.0),
        }
    }

    /// The plate in window DIPs: x, y, width, height. `plate_left` / `plate_w` run along the edge.
    fn plate_box(&self) -> (f64, f64, f64, f64) {
        let g = self.bottom_gap();
        let thick = self.plate_h();
        match self.edge() {
            DockEdge::Bottom => (self.plate_left, self.win_h - g - thick, self.plate_w, thick),
            DockEdge::Left => (g, self.plate_left, thick, self.plate_w),
            DockEdge::Right => (self.win_w - g - thick, self.plate_left, thick, self.plate_w),
        }
    }

    /// Icon top-left in window DIPs. `along` is the icon's position along the edge.
    fn icon_xy(&self, along: f64, size: f64, bounce: f64) -> (f64, f64) {
        let (px, py, pw, ph) = self.plate_box();
        let cross = crate::config::icon_cross(self.edge(), match self.edge() {
            DockEdge::Bottom => py + ph,
            DockEdge::Left => px,
            DockEdge::Right => px + pw,
        }, PAD, size, bounce);
        match self.edge() {
            DockEdge::Bottom => (along, cross),
            DockEdge::Left | DockEdge::Right => (cross, along),
        }
    }

    /// Context menu opens inward from this icon.
    fn menu_anchor(&self, i: usize) -> Anchor {
        let it = &self.items[i];
        let (sx, sy, _, h) = self.icon_screen(it.x, it.size);
        let (ox, oy) = self.slide_offset();
        let dpi = self.dpi;
        match self.edge() {
            DockEdge::Bottom => {
                let cx = sx + it.size * it.wide / 2.0 + ox;
                Anchor::Above((cx * dpi).round() as i32, ((sy + oy - 6.0) * dpi).round() as i32)
            }
            DockEdge::Left => Anchor::Beside {
                x: ((sx + it.size + ox + 6.0) * dpi).round() as i32,
                y: ((sy + h / 2.0 + oy) * dpi).round() as i32,
                rightward: true,
            },
            DockEdge::Right => Anchor::Beside {
                x: ((sx + ox - 6.0) * dpi).round() as i32,
                y: ((sy + h / 2.0 + oy) * dpi).round() as i32,
                rightward: false,
            },
        }
    }

    /// Icon box in screen DIPs (x, y, w, h), unslid.
    fn icon_screen(&self, along: f64, size: f64) -> (f64, f64, f64, f64) {
        let (x, y) = self.icon_xy(along, size, 0.0);
        (self.win_x() + x, self.win_y() + y, size, size)
    }
    fn gap(&self) -> f64 {
        (self.b() * 0.14).round()
    }

    /// Space before the first icon and after the last. A side plate's end caps are round, so the inset
    /// is the corner radius; otherwise an icon near the end draws past the glass.
    fn along_pad(&self) -> f64 {
        if self.edge().vertical() { RADIUS } else { PAD_X }
    }
    fn plate_h(&self) -> f64 {
        self.b() + PAD * 2.0
    }
    fn win_x(&self) -> f64 {
        let left = self.display.rect.left as f64 / self.dpi;
        match self.edge() {
            DockEdge::Bottom => left + (self.screen_w - self.win_w) / 2.0,
            DockEdge::Left => left,
            DockEdge::Right => left + self.screen_w - self.win_w,
        }
    }
    fn win_y(&self) -> f64 {
        match self.edge() {
            DockEdge::Bottom => self.reserved.unwrap_or(self.display.rect).bottom as f64 / self.dpi - self.win_h,
            DockEdge::Left | DockEdge::Right => {
                let top = self.display.rect.top as f64 / self.dpi;
                let inset = if self.display.primary && self.cfg.menu_bar { 30.0 } else { 0.0 };
                let span = (self.screen_h - inset).max(self.win_h);
                top + inset + (span - self.win_h) / 2.0
            }
        }
    }
    fn icon_px(&self) -> u32 {
        (self.cfg.icon_size * self.cfg.magnify * self.dpi).ceil() as u32
    }

    pub fn new(hwnd: HWND, cfg: Config, display: Display) -> Dock {
        if display.primary { PRIMARY_HWND.set(hwnd.0 as isize); }
        let (screen_w, screen_h, dpi) = display.dimensions();
        let now = Instant::now();
        Dock {
            hwnd, cfg, display, config_dirty: false, shell: Shell::default(), dpi, screen_w, screen_h, fit_b: f64::MAX,
            win_w: 1.0, win_h: 1.0, items: Vec::new(), icons: HashMap::new(), surface: None, drawn: Vec::new(), frost: None, glass: None, system_dark: crate::sysctl::system_dark(), wall_settle: 0, wall_sig: (0, 0), backdrop: crate::backdrop::Backdrop::new(hwnd, display.primary), backdrop_gen: 0, bd_due: (false, false), bd_last: 0.0, bd_timer: false, behind: None, glass_layer: None, over: None, wall_strip: None,
            label: None, label_alpha: 0.0, menu_up: false, drag_files: false, label_at: (0.0, 0.0, 0.0, 0.0), hovered: None, plate_left: 0.0,
            plate_w: 0.0, seps: Vec::new(), running_now: HashMap::new(), clock: now, last_t: 0.0, awake: false, hidden: false,
            fullscreen: false, fs_edge_since: None,
            sig: String::new(), refreshes: 0, appbar: false, reserved: None,
            hide: 0.0, peek_until: now, last_near: now,
            pressed: None, press_pt: (0.0, 0.0), dragging: false, drag_out: false, drag_x: 0.0,
            last_app: unsafe { GetForegroundWindow() },
            seen: None, toasts: Vec::new(), toast_job: None, look_pending: false, fan_hover: None, spring: None, snow: crate::dock_snow::Pile::new(), batt_drawn: (u64::MAX, 0, false), tiles_seen: 0, dl_dir: None, dl_icon: None, trash_icon: None,
        }
    }

    pub fn start(&mut self) {
        self.load_frost();
        if self.cfg.badges {
            self.seen = Some(badges::Seen::load());
        }
        self.refresh(true);
        unsafe {
            SetTimer(self.hwnd, TIMER_REFRESH, 700, None);
            SetTimer(self.hwnd, TIMER_WALLPAPER, 5_000, None);
            self.sync_edge_timer();
            if self.cfg.badges {
                SetTimer(self.hwnd, TIMER_TOASTS, 3000, None);
            }
            let m = RegisterWindowMessageW(w!("SHELLHOOK"));
            SHELLHOOK.set(m);
            let _ = RegisterShellHookWindow(self.hwnd);
        }
        self.wake();
        self.frame();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        if !self.cfg.auto_hide {
            self.reserve();
        }
    }

    pub fn shutdown(&mut self) {
        self.unreserve();
        unsafe {
            let _ = DeregisterShellHookWindow(self.hwnd);
        }
    }

    pub fn wake(&mut self) {
        if !self.awake {
            self.awake = true;
            self.last_t = self.clock.elapsed().as_secs_f64();
        }
    }

    // -------------------------------------------------------------- AppBar

    fn appbar_data(&self) -> APPBARDATA {
        let edge = match self.edge() {
            DockEdge::Left => ABE_LEFT,
            DockEdge::Right => ABE_RIGHT,
            DockEdge::Bottom => ABE_BOTTOM,
        };
        APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            uCallbackMessage: CB_APPBAR,
            uEdge: edge,
            ..Default::default()
        }
    }

    /// Reserve the strip on the dock's edge so maximized windows stop short of it.
    fn reserve(&mut self) {
        let t = ((self.plate_h() + self.bottom_gap() * 2.0) * self.dpi).round() as i32;
        let mut d = self.appbar_data();
        unsafe {
            if !self.appbar {
                if crate::taskbar::appbar_message(ABM_NEW, &mut d) == 0 {
                    return;
                }
                self.appbar = true;
            }
            d.rc = match self.edge() {
                DockEdge::Left => self.display.left_strip(t),
                DockEdge::Right => self.display.right_strip(t),
                DockEdge::Bottom => self.display.bottom_strip(t),
            };
            crate::taskbar::appbar_message(ABM_QUERYPOS, &mut d);
            // keep the long span QUERYPOS returned (the menu bar already owns the top) and pin the thickness
            match self.edge() {
                DockEdge::Left => d.rc.right = d.rc.left + t,
                DockEdge::Right => d.rc.left = d.rc.right - t,
                DockEdge::Bottom => d.rc.top = d.rc.bottom - t,
            }
            let requested = d.rc;
            if self.reserved != Some(requested) && crate::taskbar::appbar_message(ABM_SETPOS, &mut d) != 0 {
                self.reserved = Some(d.rc);
                self.wake();
            }
        }
    }

    /// Explorer owns AppBar registrations; a new shell starts with an empty list.
    pub fn shell_restarted(&mut self) {
        self.appbar = false;
        self.reserved = None;
        if !self.cfg.auto_hide {
            self.reserve();
        }
    }

    pub fn ensure_reservation(&mut self) {
        if self.reserved.is_none() && !self.cfg.auto_hide {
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
            self.reserved = None;
        }
    }

    // -------------------------------------------------------------- auto-hide

    pub fn auto_hide(&self) -> bool {
        self.cfg.auto_hide
    }

    /// Change a setting owned by another part of the app (the menu bar) through the dock's config, so the
    /// dock's next save doesn't write the old value back.
    pub fn update_config(&mut self, f: impl FnOnce(&mut Config)) -> &Config {
        f(&mut self.cfg);
        self.persist();
        &self.cfg
    }

    fn persist(&mut self) {
        self.cfg.save();
        self.config_dirty = true;
    }

    pub fn mirror_config(&mut self, cfg: &Config, relayout: bool) {
        let old = std::mem::replace(&mut self.cfg, cfg.clone());
        self.settings_changed(&old, relayout);
        if old.pinned != cfg.pinned || old.recent != cfg.recent || old.icon_overrides != cfg.icon_overrides {
            self.refresh(false);
            for i in 0..self.items.len() {
                let key = &self.items[i].key;
                if old.icon_overrides.get(key) != cfg.icon_overrides.get(key) { self.reload_icon(i); }
            }
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The Settings panel changed the config (already saved): redo what depends on what changed. `relayout`
    /// is false while a size slider is still being dragged (icons are cut again once it is let go).
    pub fn settings_changed(&mut self, old: &Config, relayout: bool) {
        if old.live_glass != self.cfg.live_glass {
            // off: stop every capture and fall back to the wallpaper glass; on: the next frame starts them again
            if let Some(b) = self.backdrop.as_mut() {
                b.clear();
            }
            self.behind = None;
            self.backdrop_gen += 1;
            self.drawn.clear();
            self.wake();
        }
        if (&old.dock_tint, &old.dock_tint_color, old.dock_tint_strength) != (&self.cfg.dock_tint, &self.cfg.dock_tint_color, self.cfg.dock_tint_strength) {
            self.drawn.clear();
            self.wake();
        }
        if old.auto_hide != self.cfg.auto_hide {
            let on = self.cfg.auto_hide;
            self.apply_auto_hide(on);
        }
        if old.fullscreen_reveal != self.cfg.fullscreen_reveal {
            self.fs_edge_since = None;
            self.sync_edge_timer();
        }
        if old.window_preview != self.cfg.window_preview || old.window_fan != self.cfg.window_fan {
            previews_hide();
            self.fan_hover = None;
        }
        if old.interface_font != self.cfg.interface_font || old.language != self.cfg.language {
            self.label = None;
            for item in &mut self.items { item.badge_text = None; }
        }
        if old.badges != self.cfg.badges {
            unsafe {
                if self.cfg.badges {
                    self.seen = Some(badges::Seen::load());
                    SetTimer(self.hwnd, TIMER_TOASTS, 3000, None);
                } else {
                    let _ = KillTimer(self.hwnd, TIMER_TOASTS);
                    self.seen = None;
                    for it in &mut self.items {
                        it.badge = 0;
                        it.badge_text = None;
                    }
                }
            }
            self.update_badges();
        }
        if old.show_recents != self.cfg.show_recents || old.downloads_stack != self.cfg.downloads_stack || old.dock_batteries != self.cfg.dock_batteries {
            self.refresh(false);
        }
        if old.dock_position != self.cfg.dock_position {
            self.repaint_batteries();
            self.unreserve();
            self.fit_b = f64::MAX;
            self.fit_icons();
            self.fit_window();
            if !self.cfg.auto_hide {
                self.reserve();
            }
            self.drawn.clear();
            self.wake();
        }
        // the gap moves the window and the AppBar strip, so it is laid out again like a size change
        let look = old.icon_size != self.cfg.icon_size || old.magnify != self.cfg.magnify || old.icon_tiles != self.cfg.icon_tiles || old.dock_gap != self.cfg.dock_gap;
        if relayout && (look || self.look_pending) {
            self.look_pending = false;
            self.apply_display();
        } else if look {
            self.look_pending = true;
        }
        self.drawn.clear();
        self.wake();
    }

    pub fn set_auto_hide(&mut self, on: bool) {
        self.cfg.auto_hide = on;
        self.persist();
        self.apply_auto_hide(on);
    }

    fn apply_auto_hide(&mut self, on: bool) {
        if on {
            self.unreserve();
        } else {
            self.reserve();
        }
        self.sync_edge_timer();
        self.wake();
    }

    /// The bottom edge is watched for as long as the dock can be slid away: with auto-hide, and while a
    /// full-screen app is in front that the dock comes up over.
    fn sync_edge_timer(&self) {
        let watch = self.cfg.auto_hide || (self.fullscreen && self.cfg.fullscreen_reveal);
        unsafe {
            if watch {
                SetTimer(self.hwnd, TIMER_EDGE, EDGE_MS, None);
            } else {
                let _ = KillTimer(self.hwnd, TIMER_EDGE);
            }
        }
    }

    /// The pointer is on this dock's screen edge (where the hidden dock waits).
    fn at_bottom_edge(&self) -> bool {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        match self.edge() {
            DockEdge::Left => self.display.at_left(p),
            DockEdge::Right => self.display.at_right(p),
            DockEdge::Bottom => self.display.at_bottom(p),
        }
    }

    /// Show the dock for a moment even when hidden: an app asking for attention.
    pub fn peek(&mut self, seconds: f64) {
        // not over a full-screen app: there only the pointer on the bottom edge brings the dock up
        if !self.cfg.auto_hide || self.fullscreen {
            return;
        }
        let until = Instant::now() + Duration::from_secs_f64(seconds);
        if until > self.peek_until {
            self.peek_until = until;
        }
        self.wake();
    }

    fn slide(&self) -> f64 {
        self.hide * (self.plate_h() + self.bottom_gap() + 3.0)
    }

    // -------------------------------------------------------------- display changes

    /// Move this dock onto another monitor. The AppBar reservation follows.
    pub fn place_on(&mut self, display: Display) {
        if self.display == display {
            return;
        }
        self.unreserve();
        self.display = display;
        self.apply_display();
    }

    pub fn apply_display(&mut self) {
        self.drawn.clear();
        (self.screen_w, self.screen_h, self.dpi) = self.display.dimensions();
        self.fit_b = f64::MAX;
        self.fit_icons();
        if !self.cfg.auto_hide {
            self.reserve();
        }
        self.fit_window();
        self.load_frost();
        // icons were cut for the old scale
        self.icons.clear();
        let px = self.icon_px();
        for i in 0..self.items.len() {
            let it = &self.items[i];
            // Trash and Downloads keep their old icons until the shell worker sends ones at the new size
            let (icon, wide) = if it.trash || it.stack {
                (it.icon.clone(), None)
            } else if it.batteries {
                let (devs, gen) = crate::wireless::devices();
                let square = self.edge().vertical();
                self.batt_drawn = (gen, px, square);
                let wide = if square { 1.0 } else { crate::wireless::card_wide(&devs) };
                let icon = if square { crate::wireless::square(px, &devs) } else { crate::wireless::card(px, &devs) }.map(Rc::new);
                (icon, Some(wide))
            } else {
                (it.launch.clone().and_then(|src| self.app_icon(&it.key, &src, it.exe.clone().as_deref())), None)
            };
            self.items[i].icon = icon;
            if let Some(w) = wide {
                self.items[i].wide = w;
            }
            self.items[i].badge_text = None;
        }
        self.label = None;
        self.wake();
    }

    /// Read the desktop again, cheaply, and rebuild the glass only if it changed.
    fn reload_frost_if_changed(&mut self) -> bool {
        // Checked every 5 s. Rendering the desktop to compare costs ~40 ms per dock, so do it only when the
        // wallpaper's fingerprint moved, and every 12th check anyway (1 min) for a live wallpaper app drawing on
        // the desktop, which changes no fingerprint (#13: the glass kept an old picture for minutes).
        let sig = gfx::wallpaper_sig();
        if sig == self.wall_sig.0 && self.wall_sig.1 < 12 {
            self.wall_sig.1 += 1;
            return false;
        }
        // just moved: look once more next time too, in case this render caught the new picture mid fade
        self.wall_sig = (sig, if sig == self.wall_sig.0 { 0 } else { 12 });
        let fh = (240.0 * self.screen_h / self.screen_w).round().max(1.0) as u32;
        let now = gfx::wallpaper_on(Some(self.display.rect), 240, fh);
        let changed = now.as_ref().map(|p| p.data()) != self.frost.as_ref().map(|p| p.data());
        if changed {
            self.load_frost();
        }
        changed
    }

    fn load_frost(&mut self) {
        // 240 px wide: light enough blur that the wallpaper still reads through the glass, as on macOS
        let fh = (240.0 * self.screen_h / self.screen_w).round().max(1.0) as u32;
        self.frost = gfx::wallpaper_on(Some(self.display.rect), 240, fh);
        let gw = (self.screen_w * self.dpi / 2.0).round().max(1.0) as u32;
        let gh = (self.screen_h * self.dpi / 2.0).round().max(1.0) as u32;
        self.glass = gfx::wallpaper_on(Some(self.display.rect), gw, gh).map(|mut p| {
            gfx::blur(&mut p, 1.0);
            p
        });
        self.drawn.clear();
        self.wake();
    }

    /// A full-screen app (a browser in F11, a video, a game) came to the front on this screen, or left. While it
    /// is there the dock is out of its way: window hidden, nothing drawn, a slow refresh. With FullscreenReveal the
    /// bottom edge is still watched, and resting the pointer on it slides the dock up over the app (fs_edge_poll),
    /// where it then behaves as an auto-hiding dock until the pointer leaves it.
    pub fn set_fullscreen(&mut self, on: bool) {
        if self.fullscreen == on {
            return;
        }
        self.fullscreen = on;
        self.fs_edge_since = None;
        if on {
            self.conceal();
        } else if self.hidden {
            if !self.cfg.auto_hide {
                self.hide = 0.0; // back where it rests, at once, as it left
            }
            self.reveal();
        } else {
            // it was up over the app: carry on from there (an auto-hiding dock slides away by itself)
            self.drawn.clear();
            self.wake();
        }
        self.sync_edge_timer();
    }

    /// Take the dock off the screen under a full-screen app.
    fn conceal(&mut self) {
        previews_hide();
        if self.pressed.take().is_some() {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        self.dragging = false;
        self.hovered = None;
        self.fan_hover = None;
        self.label_alpha = 0.0;
        self.hidden = true;
        self.hide = 1.0; // it comes back sliding up from below the edge
        self.drawn.clear();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            // game mode: poll slowly until the fullscreen app goes away
            SetTimer(self.hwnd, TIMER_REFRESH, 3000, None);
        }
        self.awake = false;
        self.surface = None; // its pixels are big; it comes back on the next frame
    }

    /// Put the dock's window back on screen (slid as far as `hide` says), above everything.
    fn reveal(&mut self) {
        self.hidden = false;
        self.drawn.clear();
        unsafe {
            SetTimer(self.hwnd, TIMER_REFRESH, 700, None);
        }
        // refreshes were skipped while it was away: its windows and running dots may be seconds old
        self.refresh(false);
        self.wake();
        // draw it where it is now before showing it: the window still holds the picture it was hidden with
        self.frame();
        if self.hidden {
            return; // the frame put it away again (nothing kept it up)
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            // a full-screen window may be topmost itself (a video player kept on top): go above it
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        crate::ensure_no_activate(self.hwnd);
    }

    /// The dock is away under a full-screen app: bring it up once the pointer has rested on the bottom edge of
    /// this screen for FS_DWELL. Not while a mouse button is held (a drag that ends at the edge), not while the
    /// app has hidden or confined the pointer (a game steering with it), and never over exclusive full screen.
    fn fs_edge_poll(&mut self) {
        if !(self.fullscreen && self.cfg.fullscreen_reveal) {
            return;
        }
        if !(self.at_bottom_edge() && pointer_free()) {
            self.fs_edge_since = None;
            return;
        }
        let since = *self.fs_edge_since.get_or_insert_with(Instant::now);
        if since.elapsed().as_secs_f64() < FS_DWELL {
            return;
        }
        self.fs_edge_since = None;
        if shell::exclusive_fullscreen() {
            return;
        }
        self.last_near = Instant::now();
        self.reveal();
    }

    // -------------------------------------------------------------- items

    /// The shell icon for an item, put on a squircle tile when tiles are on (fetched big, tiled at draw size).
    fn app_icon(&self, key: &str, spec: &str, exe: Option<&str>) -> Option<Rc<Pixmap>> {
        // A display change reloads every icon of every dock on the UI thread, and a slow shell lookup or PNG
        // decode there made the dock stop answering (hang.log, 4 Dec 2026). Same inputs, same pixels: reuse them.
        thread_local! {
            static DONE: std::cell::RefCell<HashMap<(String, Option<String>, Option<String>, u32, bool), Rc<Pixmap>>> =
                std::cell::RefCell::new(HashMap::new());
        }
        let over = self.cfg.icon_overrides.get(key).and_then(|v| v.as_str()).map(String::from);
        let ck = (spec.to_lowercase(), exe.map(str::to_lowercase), over, self.icon_px(), self.cfg.icon_tiles);
        if let Some(pm) = DONE.with(|d| d.borrow().get(&ck).cloned()) {
            return Some(pm);
        }
        let pm = self.app_icon_uncached(key, spec, exe)?;
        DONE.with(|d| {
            let mut d = d.borrow_mut();
            if d.len() >= 400 {
                d.clear();
            }
            d.insert(ck, pm.clone());
        });
        Some(pm)
    }

    fn app_icon_uncached(&self, key: &str, spec: &str, exe: Option<&str>) -> Option<Rc<Pixmap>> {
        let px = self.icon_px();
        if spec == APPS_ITEM && !self.cfg.icon_overrides.contains_key(key) {
            return apps_icon().and_then(|raw| tile::make(&raw, px)).map(Rc::new);
        }
        // a picked icon is drawn as it is (already shaped, e.g. a macOS-style PNG), only trimmed and fitted
        if let Some(path) = self.cfg.icon_overrides.get(key).and_then(|v| v.as_str()) {
            let lower = path.to_lowercase();
            let raw = if lower.ends_with(".exe") || lower.ends_with(".dll") || lower.ends_with(".lnk") {
                shell::icon(path, 256)
            } else {
                gfx::image_file(path, 256)
            };
            if let Some(t) = raw.and_then(|r| tile::fit(&r, px)) {
                return Some(Rc::new(t));
            }
        }
        // a pinned folder shows its own folder icon as it is, like the Downloads stack beside the Trash
        if exe.is_none() && !spec.to_lowercase().starts_with("shell:") && std::path::Path::new(spec).is_dir() {
            return shell::icon(spec, px).map(Rc::new);
        }
        let ask = if self.cfg.icon_tiles { 256 } else { px };
        let raw = shell::icon(spec, ask).or_else(|| exe.and_then(|e| shell::icon(e, ask)))?;
        if self.cfg.icon_tiles {
            if let Some(t) = tile::make(&raw, px) {
                return Some(Rc::new(t));
            }
        }
        Some(Rc::new(raw))
    }

    fn pinned_item(&mut self, spec: &str) -> Item {
        let key = format!("pin:{}", spec.to_lowercase());
        let mut it = Item::new(key.clone(), String::new(), None, 1.0);
        it.launch = Some(spec.to_string());
        if spec == APPS_ITEM {
            it.name = "Apps".to_string();
            it.icon = self.app_icon(&key, spec, None);
            return it;
        }
        const APPS: &str = "shell:AppsFolder\\";
        if spec.len() > APPS.len() && spec.is_char_boundary(APPS.len()) && eq_ic(&spec[..APPS.len()], APPS) {
            let aumid = spec[APPS.len()..].to_string();
            if let Some(t) = shell::link_target(spec).filter(|t| t.to_lowercase().ends_with(".exe")) {
                it.exe = Some(t);
            }
            if eq_ic(&aumid, "Microsoft.Windows.Explorer") {
                it.exe = Some(format!("{}\\explorer.exe", std::env::var("WINDIR").unwrap_or("C:\\Windows".into())));
            }
            it.aumid = Some(aumid);
        } else if spec.to_lowercase().ends_with(".lnk") {
            it.aumid = shell::item_aumid(spec);
            it.exe = shell::link_target(spec);
            let (shortcut_aumid, profile) = shell::shortcut_identity(spec);
            it.aumid = shortcut_aumid.or(it.aumid);
            it.profile_directory = profile;
        } else if std::path::Path::new(spec).is_dir() {
            it.folder = true;
        } else {
            it.exe = Some(spec.to_string());
        }
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            let mut name = shell::display_name(spec)
                .unwrap_or_else(|| shell::friendly_name(it.exe.as_deref(), it.aumid.as_deref(), spec));
            if it.exe.is_some() && name.to_lowercase().ends_with(".exe") {
                name = shell::friendly_name(it.exe.as_deref(), None, &name);
            }
            let icon = self.app_icon(&key, spec, it.exe.as_deref());
            (name, icon)
        });
        self.icons.insert(key, (name.clone(), icon.clone()));
        it.name = name;
        it.icon = icon;
        it
    }

    fn running_item(&mut self, key: String, w: &AppWindow) -> Item {
        let src = match (&w.aumid, &w.exe) {
            (Some(a), _) => format!("shell:AppsFolder\\{a}"),
            (None, Some(e)) => e.clone(),
            _ => String::new(),
        };
        let (name, icon) = match self.icons.get(&key).cloned() {
            Some(v) => v,
            None => {
                // First sight of this app: the AppsFolder name bind and the icon extraction stall
                // the UI thread (hang.log). Show a cheap placeholder now and let a worker resolve
                // the real name + icon, then post a refresh to swap them in.
                let over = self.cfg.icon_overrides.get(&key).and_then(|v| v.as_str()).map(String::from);
                kick_run_resolve(key.clone(), src.clone(), w.exe.clone(), w.aumid.clone(), w.title.clone(), self.icon_px(), self.cfg.icon_tiles, over, self.hwnd.0 as isize);
                (quick_run_name(w.exe.as_deref(), &w.title), None)
            }
        };
        let mut it = Item::new(key, name, icon, 0.0);
        it.aumid = w.aumid.clone();
        it.exe = w.exe.clone();
        it.launch = if w.aumid.is_some() { Some(src) } else { w.exe.clone() };
        it
    }

    fn refresh(&mut self, initial: bool) {
        self.drawn.clear();
        let wins = self.shell.app_windows();
        let old_order: Vec<String> = self.items.iter().map(|i| i.key.clone()).collect();
        let mut old: HashMap<String, Item> = self.items.drain(..).map(|i| (i.key.clone(), i)).collect();
        // Worker-resolved running-app identities arrive after the placeholder item was created.
        // running_item is only called for a new key, so pull them into the old items here too.
        apply_run_idents(&mut old, &mut self.icons);

        let mut next: Vec<Item> = Vec::new();
        for spec in self.cfg.pinned.clone() {
            let key = format!("pin:{}", spec.to_lowercase());
            if next.iter().any(|i| i.key == key) {
                continue;
            }
            let mut it = old.remove(&key).unwrap_or_else(|| self.pinned_item(&spec));
            it.wins.clear();
            next.push(it);
        }
        let pinned_n = next.len();

        // recent apps: an unpinned app that was running and is gone joins the front of the list
        let mut cur: HashMap<String, serde_json::Value> = HashMap::new();
        for w in &wins {
            if best_pinned_match(&next, w).is_some() {
                continue;
            }
            let key = format!("run:{}", running_identity(w));
            if cur.contains_key(&key) {
                continue;
            }
            let rec = self.running_now.remove(&key).unwrap_or_else(|| {
                let launch = match (&w.aumid, &w.exe) {
                    (Some(a), _) => Some(format!("shell:AppsFolder\\{a}")),
                    (None, Some(e)) => Some(e.clone()),
                    _ => None,
                };
                serde_json::json!({
                    "Key": key, "Launch": launch, "Exe": w.exe, "Aumid": w.aumid,
                    "Name": shell::friendly_name(w.exe.as_deref(), w.aumid.as_deref(), &w.title),
                })
            });
            cur.insert(key, rec);
        }
        let quit: Vec<serde_json::Value> = self.running_now.drain().map(|(_, r)| r).filter(|r| r["Launch"].is_string()).collect();
        self.running_now = cur;
        if self.main_dock() {
            let pinned_l: Vec<String> = self.cfg.pinned.iter().map(|p| p.to_lowercase()).collect();
            let before = self.cfg.recent.clone();
            for r in quit {
                self.cfg.recent.retain(|x| x["Key"] != r["Key"]);
                self.cfg.recent.insert(0, r);
            }
            self.cfg.recent.retain(|x| !x["Launch"].as_str().is_some_and(|l| pinned_l.contains(&l.to_lowercase())));
            self.cfg.recent.truncate(3);
            if self.cfg.recent != before {
                self.persist();
            }
        }
        if self.cfg.show_recents {
            for r in self.cfg.recent.clone() {
                let Some(key) = r["Key"].as_str().map(String::from) else { continue };
                if next.iter().any(|i| i.key == key) {
                    continue;
                }
                let mut it = old.remove(&key).unwrap_or_else(|| self.recent_item(&r));
                it.wins.clear();
                next.push(it);
            }
        }

        for w in wins {
            if let Some(owner) = best_pinned_match(&next, &w) {
                next[owner].wins.push(w);
                continue;
            }
            let key = format!("run:{}", running_identity(&w));
            if let Some(existing) = next.iter_mut().find(|i| i.key == key) {
                existing.wins.push(w);
                continue;
            }
            let mut it = old.remove(&key).unwrap_or_else(|| self.running_item(key, &w));
            it.wins.clear();
            it.wins.push(w);
            next.push(it);
        }
        // running apps keep the order they first appeared in instead of reshuffling by focus
        let pos = |k: &str| old_order.iter().position(|o| o == k).unwrap_or(usize::MAX);
        next[pinned_n..].sort_by_key(|i| pos(&i.key));

        // Trash (empty ↔ full) and the Downloads folder come from a worker, re-read every ~30 s
        let configured = if self.cfg.downloads_stack { self.cfg.extra_str("DownloadsFolder") } else { None };
        let fresh = shell_tiles(configured, self.icon_px(), Duration::from_secs(28), self.tiles_seen, initial);
        let tiles_new = fresh.is_some();
        if let Some(t) = fresh {
            self.tiles_seen = t.gen;
            self.dl_dir = t.downloads;
            self.dl_icon = t.downloads_icon.map(Rc::new);
            self.trash_icon = t.trash_icon.map(Rc::new);
            self.wake();
        }
        let mut trash = old.remove("trash").unwrap_or_else(|| {
            let mut t = Item::new("trash".into(), "Recycle Bin".into(), self.trash_icon.clone(), 1.0);
            t.trash = true;
            t.launch = Some(TRASH.into());
            t
        });
        if tiles_new && self.trash_icon.is_some() {
            trash.icon = self.trash_icon.clone();
        }
        self.refreshes += 1;
        // wireless batteries: a tile before Downloads while a device is there to show
        crate::wireless::want(self.cfg.dock_batteries);
        if self.cfg.dock_batteries {
            let (devs, gen) = crate::wireless::devices();
            if !devs.is_empty() {
                let px = self.icon_px();
                let mut b = old.remove("batteries").unwrap_or_else(|| {
                    let mut b = Item::new("batteries".into(), String::new(), None, 1.0);
                    b.batteries = true;
                    b
                });
                let square = self.edge().vertical();
                if b.icon.is_none() || self.batt_drawn != (gen, px, square) {
                    // a side dock keeps one square slot; the wide chip is only for the bottom edge
                    b.wide = if square { 1.0 } else { crate::wireless::card_wide(&devs) };
                    b.icon = if square { crate::wireless::square(px, &devs) } else { crate::wireless::card(px, &devs) }.map(Rc::new);
                    b.name = crate::wireless::label(&devs);
                    self.batt_drawn = (gen, px, square);
                    self.wake();
                }
                next.push(b);
            }
        }
        if self.cfg.downloads_stack {
            if let Some(dir) = self.dl_dir.clone() {
                let mut d = old.remove("downloads").unwrap_or_else(|| {
                    let mut d = Item::new("downloads".into(), "Downloads".into(), self.dl_icon.clone(), 1.0);
                    d.stack = true;
                    d
                });
                if tiles_new && self.dl_icon.is_some() {
                    d.icon = self.dl_icon.clone();
                }
                d.launch = Some(dir);
                next.push(d);
            }
        }
        // dividers: after the pinned apps (before recent / running ones) and before Downloads + Trash
        let tail = next.len();
        next.push(trash);
        for it in &mut next {
            it.sep_before = false;
        }
        if pinned_n > 0 && pinned_n < tail {
            next[pinned_n].sep_before = true;
        }
        let first_tail = next[..tail].iter().position(|i| i.batteries || i.stack).unwrap_or(tail);
        next[first_tail].sep_before = true;

        for it in &mut next {
            it.leaving = false;
            if initial {
                it.presence = 1.0;
            }
            // an app asked for another window may be one that only ever has one: it stops bouncing sooner
            let patience = if it.wins_at_launch > 0 { 2.5 } else { 10.0 };
            if it.launching && (it.wins.len() > it.wins_at_launch || it.launch_started.elapsed().as_secs_f64() > patience) {
                it.launching = false;
            }
            let now: Vec<isize> = it.wins.iter().map(|w| w.hwnd.0 as isize).collect();
            update_ring(&mut it.ring, &now);
        }
        // items that vanished shrink away in place before they are dropped
        for (i, key) in old_order.iter().enumerate() {
            if let Some(mut gone) = old.remove(key) {
                gone.leaving = true;
                gone.wins.clear();
                let at = i.min(next.len() - 1);
                next.insert(at, gone);
            }
        }
        self.items = next;

        let sig: String = self.items.iter().map(|i| {
            format!("{}{}{}{}|", i.key, if i.running() { "*" } else { "" }, if i.leaving { "-" } else { "" }, if i.launching { "^" } else { "" })
        }).collect();
        if sig != self.sig {
            self.sig = sig;
            self.fit_icons();
            self.fit_window();
            self.wake();
        }
        self.update_badges();
        if self.items.iter().any(|i| i.launching) {
            self.wake();
        }
    }

    /// Like macOS: the dock grows to the screen edges, then its icons shrink so everything still fits.
    fn fit_icons(&mut self) {
        let n: f64 = self.items.iter().filter(|i| !i.leaving).map(|i| i.wide).sum();
        if n == 0.0 {
            return;
        }
        let b = (self.along_limit() - 2.0 * 16.0 - self.along_pad() * 2.0 - 1.0) / (n * 1.14);
        let next = if b >= self.cfg.icon_size { f64::MAX } else { b.floor() };
        if next != self.fit_b {
            self.fit_b = next;
            if !self.cfg.auto_hide {
                self.reserve(); // the plate got shorter or taller
            }
            for it in &mut self.items {
                it.badge_text = None;
            }
        }
    }

    /// The window only needs to cover a fully magnified dock plus room for the label.
    fn fit_window(&mut self) {
        let (b, gap) = (self.b(), self.gap());
        let side = self.edge().vertical();
        let along = self.along_limit().min(
            self.items.iter().map(|i| i.wide).sum::<f64>() * (b * self.cfg.magnify + gap) + self.along_pad() * 2.0 + 2.0 * gap + if side { 0.0 } else { 320.0 },
        );
        let across = self.bottom_gap() + self.plate_h() + b * (self.cfg.magnify - 1.0) + if side { 180.0 } else { 64.0 };
        if side {
            self.win_h = along;
            self.win_w = across;
        } else {
            self.win_w = along;
            self.win_h = across;
        }
    }

    // -------------------------------------------------------------- badges

    /// Read the Action Center off the UI thread; the result is picked up on a later refresh.
    fn poll_toasts(&mut self) {
        if let Some(job) = &self.toast_job {
            let done = job.lock().ok().and_then(|mut g| g.take());
            match done {
                Some(list) => {
                    self.toasts = list;
                    self.toast_job = None;
                    self.update_badges();
                }
                None => return, // still reading
            }
        }
        if self.hidden {
            return;
        }
        let slot = Arc::new(Mutex::new(None));
        let out = slot.clone();
        if std::thread::Builder::new()
            .name("toasts".into())
            .spawn(move || {
                let list = badges::toasts();
                if let Ok(mut g) = out.lock() {
                    *g = Some(list);
                }
            })
            .is_ok()
        {
            self.toast_job = Some(slot);
        }
    }

    /// Badge = the larger of a "(N)" window title and Action Center toasts since the app was last in front.
    fn update_badges(&mut self) {
        let Some(seen) = self.seen.as_mut() else { return };
        let fg = unsafe { GetForegroundWindow() };
        let mut changed = false;
        for it in &mut self.items {
            if it.trash || it.stack || it.batteries {
                continue;
            }
            let mut n = it.wins.iter().map(|w| badges::from_title(&w.title)).max().unwrap_or(0);
            if let Some(a) = &it.aumid {
                // the app is in front: whatever it showed has been seen
                let front = it.wins.iter().any(|w| w.hwnd == fg);
                let at = seen.at(a);
                let mut fresh = self.toasts.iter().filter(|t| t.1 > at && eq_ic(&t.0, a)).count() as u32;
                if front && fresh > 0 {
                    seen.mark(a);
                    fresh = 0;
                }
                n = n.max(fresh);
            }
            if n != it.badge {
                it.badge = n;
                changed = true;
            }
        }
        if changed {
            self.wake();
        }
    }

    // -------------------------------------------------------------- attention

    fn wants_attention(&mut self, h: HWND) {
        if h.0.is_null() || h == unsafe { GetForegroundWindow() } {
            return;
        }
        let Some(it) = self.items.iter_mut().find(|i| !i.leaving && i.wins.iter().any(|w| w.hwnd == h)) else { return };
        // FlashWindowEx with a timer flashes the button about once a second until the app is opened: bounce a
        // few times for that request, not again after every flash
        let same = it.attention_last.is_some_and(|t| t.elapsed() < Duration::from_secs(5));
        it.attention_last = Some(Instant::now());
        if it.attention || same {
            return;
        }
        it.attention = true;
        it.attention_started = Instant::now();
        self.peek(ATTENTION_CYCLE * 5.0);
        self.wake();
    }

    // -------------------------------------------------------------- input

    fn cursor(&self) -> (f64, f64) {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        (p.x as f64 / self.dpi - self.win_x(), p.y as f64 / self.dpi - self.win_y())
    }

    fn item_at(&self, x: f64) -> Option<usize> {
        let g = self.gap() / 2.0;
        self.items.iter().position(|i| !i.leaving && x >= i.x - g && x < i.x + i.size * i.wide + g)
    }

    fn index_of(&self, key: &str) -> Option<usize> {
        self.items.iter().position(|i| i.key == key)
    }

    fn on_down(&mut self) {
        previews_hide();
        let p = self.cursor();
        self.press_pt = p;
        self.pressed = self.item_at(self.along(p.0, p.1)).map(|i| self.items[i].key.clone());
        self.dragging = false;
        self.drag_out = false;
        if self.pressed.is_some() {
            unsafe {
                SetCapture(self.hwnd);
            }
        }
        self.wake();
    }

    /// Called every frame while an item is pressed: start a drag, follow it, reorder pinned items.
    fn track_drag(&mut self) {
        let Some(key) = self.pressed.clone() else { return };
        let Some(from) = self.index_of(&key) else {
            self.pressed = None;
            return;
        };
        let (mx, my) = self.cursor();
        if !self.dragging {
            let (dx, dy) = ((mx - self.press_pt.0).abs(), (my - self.press_pt.1).abs());
            if self.items[from].pinned() && (dx > 8.0 || dy > 8.0) {
                self.dragging = true;
            } else {
                return;
            }
        }
        self.drag_x = self.along(mx, my);
        let (px, py, pw, _) = self.plate_box();
        self.drag_out = match self.edge() {
            DockEdge::Bottom => my < py - 60.0,
            DockEdge::Left => mx > px + pw + 60.0,
            DockEdge::Right => mx < px - 60.0,
        };
        // reorder as the dragged icon passes a neighbour's centre
        for oi in 0..self.items.len() {
            let other = &self.items[oi];
            if oi == from || !other.pinned() || other.leaving {
                continue;
            }
            let c = other.x + other.size / 2.0;
            if (oi > from && self.drag_x > c) || (oi < from && self.drag_x < c) {
                let it = self.items.remove(from);
                self.items.insert(oi, it);
                break;
            }
        }
    }

    fn on_up(&mut self) -> Option<Act> {
        unsafe {
            let _ = ReleaseCapture();
        }
        let key = self.pressed.take()?;
        self.wake();
        let idx = self.index_of(&key)?;
        if self.dragging {
            self.dragging = false;
            if self.drag_out {
                self.unpin(idx);
            } else {
                self.cfg.pinned = self.items.iter().filter(|i| i.pinned() && !i.leaving).filter_map(|i| i.launch.clone()).collect();
                self.persist();
            }
            return None;
        }
        let (mx, my) = self.cursor();
        let outside = match self.edge() {
            DockEdge::Bottom => my < 0.0 || my > self.win_h + 2.0,
            DockEdge::Left | DockEdge::Right => mx < 0.0 || mx > self.win_w + 2.0 || my < 0.0 || my > self.win_h + 2.0,
        };
        if outside || self.item_at(self.along(mx, my)) != Some(idx) {
            return None;
        }
        // Shift+click on a running app: another window of it, as on the Windows taskbar
        if shift_down() && self.items[idx].is_app() && self.items[idx].running() {
            self.open_new_window(idx);
            return None;
        }
        self.click(idx)
    }

    /// The pointer is on this icon, or on the plate beside it (where the context menu finds it too).
    fn hit_item(&self, i: usize, mx: f64, my: f64) -> bool {
        if self.items[i].size <= 0.5 {
            return false;
        }
        let (px, py, pw, ph) = self.plate_box();
        let (ix, iy) = self.icon_xy(self.items[i].x, self.items[i].size, 0.0);
        let on_icon = match self.edge() {
            DockEdge::Bottom => my >= iy - 4.0,
            DockEdge::Left => mx <= ix + self.items[i].size + 4.0,
            DockEdge::Right => mx >= ix - 4.0,
        };
        let on_plate = match self.edge() {
            DockEdge::Bottom => my >= py - 4.0 && my <= py + ph + 4.0,
            DockEdge::Left => mx >= px - 4.0 && mx <= px + pw + 4.0,
            DockEdge::Right => mx >= px - 4.0 && mx <= px + pw + 4.0,
        };
        on_icon || on_plate
    }

    /// The app under the pointer, on its icon or on the plate beside it (where the context menu finds it too).
    fn app_under_pointer(&self) -> Option<usize> {
        let (mx, my) = self.cursor();
        self.item_at(self.along(mx, my))
            .filter(|&i| self.hit_item(i, mx, my))
            .filter(|&i| self.items[i].is_app() && !self.items[i].leaving)
    }

    /// Another window of the app (middle click, Shift+click, "New Window" in its menu): its own new-window
    /// switch, the relaunch command its window names, or simply started again (shell::new_window). An app that
    /// is not running is just opened. The icon bounces until the window is there.
    fn open_new_window(&mut self, i: usize) {
        previews_hide();
        if !self.items[i].running() {
            self.launch_item(i);
            return;
        }
        let it = &mut self.items[i];
        let profile = it.profile_directory.clone().or_else(|| it.wins.iter().find_map(|w| w.profile_directory.clone()));
        let relaunch = it.wins.iter().find_map(|w| w.relaunch.clone());
        if shell::new_window(it.exe.as_deref(), it.launch.as_deref(), relaunch.as_deref(), profile.as_deref()) {
            it.launching = true;
            it.launch_started = Instant::now();
            it.wins_at_launch = it.wins.len();
        }
        self.wake();
    }

    /// Start an item that is not running. Its icon bounces until its window is there; a folder opens in
    /// Explorer and never gets a window of its own, so it hops once.
    fn launch_item(&mut self, i: usize) -> bool {
        let it = &mut self.items[i];
        let Some(l) = it.launch.clone() else { return false };
        shell::launch(&l);
        if it.folder {
            it.bounce_t = 0.001;
        } else {
            it.launching = true;
            it.launch_started = Instant::now();
            it.wins_at_launch = 0;
        }
        self.wake();
        true
    }

    fn click(&mut self, i: usize) -> Option<Act> {
        self.wake();
        let it = &mut self.items[i];
        if it.trash {
            shell::launch(TRASH);
            return None;
        }
        if it.stack {
            self.downloads_menu(i);
            return None;
        }
        if it.batteries {
            self.batteries_menu(i);
            return None;
        }
        if it.launch.as_deref() == Some(APPS_ITEM) {
            return Some(Act::OpenLaunchpad);
        }
        if !self.items[i].running() {
            if self.items[i].exe.as_deref().is_some_and(shell::show_hidden_window) {
                return None;
            }
            self.launch_item(i);
            return None;
        }
        let it = &mut self.items[i];
        // the app the user was in, even if the dock itself somehow got focus
        let mut fg = unsafe { GetForegroundWindow() };
        if shell::window_pid(fg) == std::process::id() {
            fg = self.last_app;
        }
        // a just-minimized last window can still be "foreground" while iconic: that one wants restoring
        if !unsafe { IsIconic(fg) }.as_bool() && it.wins.iter().any(|w| w.hwnd == fg) {
            // the app is in front and has more windows: the click goes to the next one, round and round (one
            // that is minimized comes out of the icon); "Minimize All" is in the menu
            if self.cfg.click_cycles && it.wins.len() >= 2 {
                let alive = |h: isize| unsafe { IsWindow(HWND(h as *mut _)) }.as_bool();
                if let Some(next) = next_in_ring(&it.ring, fg.0 as isize, alive).map(|h| HWND(h as *mut _)) {
                    if unsafe { IsIconic(next) }.as_bool() {
                        return Some(Act::Restore { front: next, minimized: vec![next] });
                    }
                    shell::activate(next);
                    return None;
                }
            }
            return Some(Act::Minimize { fg, wins: it.wins.iter().map(|w| w.hwnd).collect() });
        }
        let minimized: Vec<HWND> = it.wins.iter().map(|w| w.hwnd).filter(|&h| unsafe { IsIconic(h) }.as_bool()).collect();
        let front = minimized.first().copied().unwrap_or(it.wins[0].hwnd);
        Some(Act::Restore { front, minimized })
    }

    /// Screen rect (DIPs) of the dock icon that owns a window, for the genie to aim at.
    pub fn icon_rect_for(&mut self, hwnd: HWND) -> (f64, f64, f64, f64) {
        // No peek here: an auto-hiding dock follows the desktop now. Peeking on every minimize made it
        // pop up over the app that came forward, slide away, and come back out again on the desktop.
        let b = self.b();
        match self.items.iter().find(|i| !i.leaving && i.wins.iter().any(|w| w.hwnd == hwnd)) {
            Some(it) => self.icon_screen(it.x, it.size),
            None => {
                let span = if self.edge().vertical() { self.win_h } else { self.win_w };
                self.icon_screen(span / 2.0 - b / 2.0, b)
            }
        }
    }

    fn unpin(&mut self, i: usize) {
        let Some(l) = self.items[i].launch.clone() else { return };
        self.cfg.pinned.retain(|p| !eq_ic(p, &l));
        self.persist();
        self.items[i].leaving = true;
        self.refresh(false);
    }

    /// Keep an app (shell:AppsFolder\… or a path) in the dock, at the end of the pinned ones.
    pub fn pin(&mut self, spec: &str) {
        if self.cfg.pinned.iter().any(|p| eq_ic(p, spec)) {
            return;
        }
        self.cfg.pinned.push(spec.to_string());
        self.persist();
        self.refresh(true);
        self.wake();
    }

    fn keep(&mut self, i: usize) {
        let Some(l) = self.items[i].launch.clone() else { return };
        self.cfg.pinned.push(l);
        self.persist();
        // it reappears as a pinned item right away, in the same spot of the running list's order
        self.items.remove(i);
        self.refresh(true);
    }

    fn context_menu(&mut self) -> Option<Act> {
        previews_hide();
        let (mx, my) = self.cursor();
        let idx = self.item_at(self.along(mx, my)).filter(|&i| self.hit_item(i, mx, my));
        let dpi = self.dpi;
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        enum Do {
            Hide,
            QuitDock,
            Settings,
            Launchpad,
            OpenTrash,
            EmptyTrash,
            Activate(HWND),
            Launch,
            NewWindow,
            ShowAll,
            MinimizeAll,
            CloseAll,
            Unpin,
            Keep,
            Explorer,
            QuitApp,
            ChangeIcon,
            ResetIcon,
            HideStack,
            ForgetRecent,
            ToggleRecents,
            ToggleStack,
            ToggleBatteries,
            HideBatteries,
            BtSettings,
        }
        let mut entries: Vec<Entry> = Vec::new();
        let mut acts: Vec<Option<Do>> = Vec::new();
        let mut add = |e: Entry, d: Option<Do>| {
            entries.push(e);
            acts.push(d);
        };
        let anchor;
        match idx {
            None => {
                // the plate between icons (the divider on macOS): dock settings
                add(Entry::item(if self.cfg.auto_hide { "Turn Hiding Off" } else { "Turn Hiding On" }), Some(Do::Hide));
                add(Entry::Sep, None);
                add(Entry::item("Show Recent Apps").checked(self.cfg.show_recents), Some(Do::ToggleRecents));
                add(Entry::item("Show Downloads Stack").checked(self.cfg.downloads_stack), Some(Do::ToggleStack));
                add(Entry::item("Show Batteries").checked(self.cfg.dock_batteries), Some(Do::ToggleBatteries));
                add(Entry::Sep, None);
                add(Entry::item("Launchpad"), Some(Do::Launchpad));
                add(Entry::item("Dock Settings…"), Some(Do::Settings));
                if !self.cfg.menu_bar {
                    add(Entry::Sep, None);
                    add(Entry::item("Quit MacDock"), Some(Do::QuitDock));
                }
                anchor = Anchor::Point(p.x, p.y);
            }
            Some(i) => {
                let it = &self.items[i];
                if it.stack {
                    add(Entry::item("Open Downloads"), Some(Do::Launch));
                    add(Entry::item("Remove from Dock"), Some(Do::HideStack));
                } else if it.batteries {
                    add(Entry::item("Bluetooth & devices…"), Some(Do::BtSettings));
                    add(Entry::item("Remove from Dock"), Some(Do::HideBatteries));
                } else if it.trash {
                    add(Entry::item("Open"), Some(Do::OpenTrash));
                    add(Entry::item("Empty Recycle Bin"), Some(Do::EmptyTrash));
                } else if it.launch.as_deref() == Some(APPS_ITEM) {
                    add(Entry::item("Open"), Some(Do::Launch));
                    add(Entry::Sep, None);
                    add(Entry::item("MacDock Settings…"), Some(Do::Settings));
                    if it.pinned() {
                        add(Entry::item("Remove from Dock"), Some(Do::Unpin));
                    }
                } else {
                    for w in it.wins.iter().take(12) {
                        let t: String = if w.title.chars().count() > 48 { w.title.chars().take(47).chain(Some('…')).collect() } else { w.title.clone() };
                        add(Entry::named(t), Some(Do::Activate(w.hwnd)));
                    }
                    if it.running() {
                        add(Entry::Sep, None);
                    }
                    if it.running() {
                        add(Entry::item("New Window").gesture("Shift+Click"), Some(Do::NewWindow));
                    } else if it.launch.is_some() {
                        add(Entry::item("Open"), Some(Do::Launch));
                    }
                    if it.wins.len() >= 2 {
                        add(Entry::item("Show All Windows"), Some(Do::ShowAll));
                        add(Entry::item("Minimize All"), Some(Do::MinimizeAll));
                        add(Entry::item("Close All Windows"), Some(Do::CloseAll));
                        add(Entry::Sep, None);
                    }
                    if !it.pinned() && !it.running() && self.cfg.recent.iter().any(|r| r["Key"] == it.key.as_str()) {
                        add(Entry::item("Remove from Recents"), Some(Do::ForgetRecent));
                    }
                    if it.pinned() {
                        add(Entry::item("Remove from Dock"), Some(Do::Unpin));
                    } else if it.launch.is_some() {
                        add(Entry::item("Keep in Dock"), Some(Do::Keep));
                    }
                    if it.exe.as_ref().is_some_and(|e| std::path::Path::new(e).exists()) {
                        add(Entry::item("Show in Explorer"), Some(Do::Explorer));
                    }
                    add(Entry::item("Change Icon…"), Some(Do::ChangeIcon));
                    if self.cfg.icon_overrides.contains_key(&it.key) {
                        add(Entry::item("Reset Icon"), Some(Do::ResetIcon));
                    }
                    add(Entry::Sep, None);
                    add(Entry::item("Dock Settings…"), Some(Do::Settings));
                    if it.running() {
                        add(Entry::Sep, None);
                        add(Entry::item("Quit"), Some(Do::QuitApp));
                    }
                }
                // inward from the icon: above a bottom dock, beside a side dock
                anchor = self.menu_anchor(i);
            }
        }
        let chosen = self.popup(&entries, anchor, dpi);
        self.wake();
        let d = chosen.and_then(|c| acts.get_mut(c).and_then(|a| a.take()))?;
        let i = idx.unwrap_or(0);
        match d {
            Do::Hide => self.set_auto_hide(!self.cfg.auto_hide),
            Do::QuitDock => return Some(Act::Quit),
            Do::Settings => return Some(Act::OpenSettings),
            Do::Launchpad => return Some(Act::OpenLaunchpad),
            Do::OpenTrash => shell::launch(TRASH),
            Do::EmptyTrash => {
                unsafe {
                    let _ = SHEmptyRecycleBinW(HWND::default(), PCWSTR::null(), 0);
                }
                // the full ↔ empty icon arrives with the next refresh
                shell_tiles_stale();
            }
            Do::Activate(h) => shell::activate(h),
            Do::Launch => {
                if self.items[i].launch.as_deref() == Some(APPS_ITEM) {
                    return Some(Act::OpenLaunchpad);
                }
                if let Some(l) = self.items[i].launch.clone() {
                    shell::launch(&l);
                }
            }
            Do::NewWindow => self.open_new_window(i),
            Do::ShowAll => {
                // the ones on screen come up together, in the order they are in; minimized ones follow out of the icon
                let wins: Vec<HWND> = self.items[i].wins.iter().map(|w| w.hwnd).collect();
                let iconic = |h: &HWND| unsafe { IsIconic(*h) }.as_bool();
                for h in wins.iter().rev().filter(|h| !iconic(h)) {
                    shell::raise(*h);
                }
                let minimized: Vec<HWND> = wins.iter().copied().filter(iconic).collect();
                let front = wins.iter().copied().find(|h| !iconic(h)).or(minimized.first().copied())?;
                if minimized.is_empty() {
                    shell::activate(front);
                    return None;
                }
                return Some(Act::Restore { front, minimized });
            }
            Do::MinimizeAll => {
                let wins: Vec<HWND> = self.items[i].wins.iter().map(|w| w.hwnd).collect();
                let front = self.last_app;
                if wins.contains(&front) && !unsafe { IsIconic(front) }.as_bool() {
                    // the app is in front: each window flies into the icon. The genie takes the front one's picture
                    // off the screen, so let the menu that was just over it get off the screen first
                    unsafe {
                        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                    }
                    return Some(Act::Minimize { fg: front, wins });
                }
                crate::genie::minimize_all(&wins);
            }
            Do::Unpin => self.unpin(i),
            Do::Keep => self.keep(i),
            Do::Explorer => {
                if let Some(e) = self.items[i].exe.clone() {
                    shell::show_in_explorer(&e);
                }
            }
            Do::QuitApp => {
                for w in &self.items[i].wins {
                    shell::close(w.hwnd);
                }
            }
            Do::CloseAll => {
                let wins: Vec<HWND> = self.items[i].wins.iter().map(|w| w.hwnd).collect();
                if close_all_asks(wins.len()) && !confirm_close_all(self.hwnd, &self.items[i].name, wins.len()) {
                    return None;
                }
                for h in wins {
                    shell::close(h);
                }
            }
            Do::ChangeIcon => {
                if let Some(path) = shell::pick_icon_file(self.hwnd) {
                    let key = self.items[i].key.clone();
                    self.cfg.icon_overrides.insert(key, path.into());
                    self.persist();
                    self.reload_icon(i);
                }
            }
            Do::ToggleRecents => {
                self.cfg.show_recents = !self.cfg.show_recents;
                self.persist();
                self.refresh(false);
            }
            Do::ToggleStack => {
                self.cfg.downloads_stack = !self.cfg.downloads_stack;
                self.persist();
                self.refresh(false);
            }
            Do::HideStack => {
                self.cfg.downloads_stack = false;
                self.persist();
                self.items[i].leaving = true;
                self.refresh(false);
            }
            Do::ToggleBatteries => {
                self.cfg.dock_batteries = !self.cfg.dock_batteries;
                self.persist();
                self.refresh(false);
            }
            Do::HideBatteries => {
                self.cfg.dock_batteries = false;
                self.persist();
                self.items[i].leaving = true;
                self.refresh(false);
            }
            Do::BtSettings => shell::launch("ms-settings:bluetooth"),
            Do::ForgetRecent => {
                let key = self.items[i].key.clone();
                self.cfg.recent.retain(|r| r["Key"] != key.as_str());
                self.persist();
                self.refresh(false);
            }
            Do::ResetIcon => {
                let key = self.items[i].key.clone();
                self.cfg.icon_overrides.remove(&key);
                self.persist();
                self.reload_icon(i);
            }
        }
        None
    }

    /// Take in what changed behind the plate; repaint only when the strip under it really changed.
    fn backdrop_tick(&mut self) {
        let (frames, layout) = std::mem::take(&mut self.bd_due);
        self.bd_last = self.clock.elapsed().as_secs_f64();
        let Some(b) = self.backdrop.as_mut().filter(|_| self.cfg.live_glass) else { return };
        if frames {
            b.handled(false);
        }
        if layout {
            b.handled(true);
            unsafe { SetTimer(self.hwnd, TIMER_BACKDROP_RECHECK, 400, None) };
        }
        let ch = !self.hidden && b.update(b.region());
        if ch {
            self.backdrop_gen += 1;
            self.wake();
        }
    }

    fn recent_item(&mut self, r: &serde_json::Value) -> Item {
        let s = |k: &str| r[k].as_str().map(String::from);
        let key = s("Key").unwrap_or_default();
        let launch = s("Launch").unwrap_or_default();
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            (s("Name").unwrap_or_default(), self.app_icon(&key, &launch, s("Exe").as_deref()))
        });
        self.icons.insert(key.clone(), (name.clone(), icon.clone()));
        let mut it = Item::new(key, name, icon, 0.0);
        it.aumid = s("Aumid");
        it.exe = s("Exe");
        it.launch = Some(launch);
        it
    }

    /// Show a dock menu with the hover label cleared first (it would show through behind the menu).
    fn popup(&mut self, entries: &[Entry], anchor: Anchor, dpi: f64) -> Option<usize> {
        self.menu_up = true;
        self.label_alpha = 0.0;
        self.frame();
        let chosen = menu::popup(self.hwnd, entries, anchor, dpi);
        self.menu_up = false;
        chosen
    }

    /// Files dropped on an icon: open them with that app, or put them in the Recycle Bin on the Trash.
    fn drop_files(&mut self, files: &[String], x: i32, y: i32) {
        self.wake();
        let (mx, my) = (x as f64 / self.dpi - self.win_x(), y as f64 / self.dpi - self.win_y());
        let Some(i) = self.item_at(self.along(mx, my)) else { return };
        let it = &mut self.items[i];
        if it.trash {
            crate::dropfiles::recycle(files);
            return;
        }
        if it.stack || it.batteries || it.folder || it.launch.as_deref() == Some(APPS_ITEM) {
            return;
        }
        let aumid = it.aumid.clone().or_else(|| {
            it.launch.as_deref().filter(|l| l.len() > 17 && l.is_char_boundary(17) && l[..17].eq_ignore_ascii_case("shell:AppsFolder\\")).map(|l| l[17..].to_string())
        });
        let target = it.exe.clone().or_else(|| it.launch.clone());
        crate::dropfiles::open_with(target.as_deref(), aumid.as_deref(), files);
        if !it.running() {
            it.launching = true;
        }
    }

    /// The Downloads stack: its newest files in a menu above the icon (macOS "List" view); click opens one.
    fn downloads_menu(&mut self, i: usize) {
        let Some(dir) = self.items[i].launch.clone() else { return };
        // listed on a worker: the folder can be on a network share or a drive that just went away, and the UI thread
        // must not wait on that for more than a moment
        let (tx, rx) = std::sync::mpsc::channel();
        let d = dir.clone();
        std::thread::spawn(move || {
            let mut files: Vec<(std::time::SystemTime, String, String)> = std::fs::read_dir(&d)
                .map(|rd| rd.flatten().filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') || name.eq_ignore_ascii_case("desktop.ini") {
                        return None;
                    }
                    let md = e.metadata().ok()?;
                    let t = md.created().or_else(|_| md.modified()).ok()?;
                    Some((t, name, e.path().to_string_lossy().into_owned()))
                }).collect())
                .unwrap_or_default();
            files.sort_by(|a, b| b.0.cmp(&a.0));
            files.truncate(15);
            let _ = tx.send(files);
        });
        let files = rx.recv_timeout(Duration::from_millis(1500)).unwrap_or_default();
        let mut entries: Vec<Entry> = files.iter().map(|f| {
            let t: String = if f.1.chars().count() > 44 { f.1.chars().take(43).chain(Some('…')).collect() } else { f.1.clone() };
            Entry::named(t)
        }).collect();
        if entries.is_empty() {
            entries.push(Entry::item("No files").enabled(false));
        }
        entries.push(Entry::Sep);
        entries.push(Entry::item("Open in Explorer"));
        let anchor = self.menu_anchor(i);
        let n = entries.len();
        let chosen = self.popup(&entries, anchor, self.dpi);
        self.wake();
        match chosen {
            Some(c) if c == n - 1 => shell::launch(&dir),
            Some(c) if c < files.len() => shell::launch(&files[c].2),
            _ => {}
        }
    }

    /// The Batteries tile was clicked: every device with its charge, like the macOS Batteries widget.
    fn batteries_menu(&mut self, i: usize) {
        let (devs, _) = crate::wireless::devices();
        let mut entries: Vec<Entry> = devs.iter().map(|d| Entry::named(d.name.clone()).gesture(&d.status())).collect();
        if entries.is_empty() {
            entries.push(Entry::item("No wireless devices found").enabled(false));
        }
        entries.push(Entry::Sep);
        entries.push(Entry::item("Bluetooth & devices…"));
        let anchor = self.menu_anchor(i);
        let n = entries.len();
        let chosen = self.popup(&entries, anchor, self.dpi);
        self.wake();
        if chosen == Some(n - 1) {
            shell::launch("ms-settings:bluetooth");
        }
    }

    /// Fetch item `i`'s icon again (after its override changed) and redraw.
    fn reload_icon(&mut self, i: usize) {
        let it = &self.items[i];
        let key = it.key.clone();
        let spec = it.launch.clone().or_else(|| it.exe.clone()).unwrap_or_default();
        let exe = it.exe.clone();
        let icon = self.app_icon(&key, &spec, exe.as_deref());
        if let Some(e) = self.icons.get_mut(&key) {
            e.1 = icon.clone();
        }
        self.items[i].icon = icon;
        self.drawn.clear();
        self.wake();
    }

    // -------------------------------------------------------------- frame

    pub fn frame(&mut self) {
        if self.hidden {
            self.awake = false;
            return;
        }
        if self.pressed.is_some() {
            self.track_drag();
        }
        let t = self.clock.elapsed().as_secs_f64();
        let dt = (t - self.last_t).clamp(0.0, 0.05);
        self.last_t = t;
        let now = Instant::now();

        let (b, gap, plate_h, mag) = (self.b(), self.gap(), self.plate_h(), self.cfg.magnify);
        let (mx, my) = self.cursor();
        let edge = self.edge();
        let side = edge.vertical();
        let span = if side { self.win_h } else { self.win_w };
        let pointer = self.along(mx, my);
        let plate_bottom = self.win_h - self.bottom_gap();
        let plate_top = plate_bottom - plate_h;
        let tallest = self.items.iter().map(|i| i.size).fold(b, f64::max);
        let (px0, _, pw0, _) = self.plate_box();
        let mut hovering = self.hide < 0.5 && pointer >= self.plate_left && pointer <= self.plate_left + self.plate_w && match edge {
            DockEdge::Bottom => my >= plate_bottom - PAD - tallest - 6.0 && my <= self.win_h + 2.0,
            DockEdge::Left => mx >= px0 - 6.0 && mx <= px0 + pw0 + tallest + 6.0,
            DockEdge::Right => mx >= px0 - tallest - 6.0 && mx <= px0 + pw0 + 6.0,
        };
        if self.dragging {
            hovering = match edge {
                DockEdge::Bottom => my >= plate_top - 70.0,
                DockEdge::Left => mx <= px0 + pw0 + 70.0,
                DockEdge::Right => mx >= px0 - 70.0,
            };
        }

        let kh = self.cfg.ease(dt, 13.0, self.cfg.hide_speed);
        // up over a full-screen app, the dock slides away again like an auto-hiding one, whatever the setting
        let slides = self.cfg.auto_hide || self.fullscreen;
        let desktop = !self.fullscreen && desktop_in_front();
        let peeking_now = now < self.peek_until && !self.fullscreen;
        let mut show = true;
        if slides {
            if hovering || self.dragging || self.pressed.is_some() || self.at_bottom_edge() || previews_open() {
                self.last_near = now;
            }
            // linger a moment after the pointer leaves, like macOS
            // With no app in front the dock stays out; otherwise the pointer at the edge peeks it out.
            show = auto_hide_show(desktop, peeking_now, now_secs(now, self.last_near), self.cfg.hide_delay_ms);
            self.hide = approach(self.hide, if show { 0.0 } else { 1.0 }, kh);
        } else {
            self.hide = approach(self.hide, 0.0, kh);
        }

        // magnification targets come from the resting layout so they don't feed back on themselves
        let rest_w = self.width(|_| 1.0) + self.along_pad() * 2.0;
        let mut x = (span - rest_w) / 2.0 + self.along_pad();
        let r = b * 2.9;
        let (k, kp) = (self.cfg.ease(dt, 17.0, self.cfg.magnify_speed), self.cfg.ease(dt, 9.0, 1.0));
        let mut settled = !self.dragging && self.pressed.is_none();
        let fg = unsafe { GetForegroundWindow() };
        let fg_root = unsafe { GetAncestor(fg, GA_ROOTOWNER) };
        for it in &mut self.items {
            if it.sep_before {
                x += gap + 1.0;
            }
            let center = x + b * it.wide * it.presence / 2.0;
            x += (b * it.wide + gap) * it.presence;
            let mut target = 1.0;
            if hovering && it.wide <= 1.0 {
                let d = (pointer - center).abs();
                if d < r {
                    target = 1.0 + (mag - 1.0) * ((std::f64::consts::PI * d / r).cos() + 1.0) / 2.0;
                }
            }
            it.scale = approach(it.scale, target, k);
            it.presence = approach(it.presence, if it.leaving { 0.0 } else { 1.0 }, kp);
            if it.attention {
                // stop once the user goes to the app (or its windows are gone), or after a few bounces like macOS
                // does for a request, unless set to keep going until the app is opened (#32)
                let timed_out = !self.cfg.attention_repeat && it.attention_started.elapsed().as_secs_f64() > ATTENTION_CYCLE * 5.0;
                // a dialog of the app in front counts as the app (it is left out of `wins`)
                if it.wins.is_empty() || it.wins.iter().any(|w| w.hwnd == fg || w.hwnd == fg_root) || timed_out {
                    it.attention = false;
                }
            }
            if it.scale != target || (!it.leaving && it.presence != 1.0) || (it.launching && self.cfg.launch_bounce) || it.attention || it.bounce_t > 0.0 {
                settled = false;
            }
        }
        self.items.retain(|i| !(i.leaving && i.presence < 0.02));

        let content_w = self.width(|i| i.scale);
        self.plate_w = content_w + self.along_pad() * 2.0;
        self.plate_left = (span - self.plate_w) / 2.0;

        // place icons left to right
        let dots_on = self.cfg.window_dots;
        self.hovered = None;
        self.seps.clear();
        let mut x = self.plate_left + self.along_pad();
        for (idx, it) in self.items.iter_mut().enumerate() {
            if it.sep_before {
                self.seps.push(x + gap * 0.5);
                x += gap + 1.0;
            }
            let size = b * it.scale * it.presence;
            it.x = x;
            it.size = size;
            if it.attention || it.attention_bounce {
                let prev = it.bounce_t % ATTENTION_CYCLE;
                it.bounce_t += dt;
                it.attention_bounce = true;
                let cur = it.bounce_t % ATTENTION_CYCLE;
                if !it.attention && cur < prev {
                    it.bounce_t = 0.0;
                    it.attention_bounce = false;
                }
            } else if (it.launching && self.cfg.launch_bounce) || it.bounce_t > 0.0 {
                let prev = it.bounce_t % LAUNCH_PERIOD;
                it.bounce_t += dt;
                let cur = it.bounce_t % LAUNCH_PERIOD;
                if !it.launching && cur < prev {
                    it.bounce_t = 0.0;
                }
            }
            let want = if it.running() { 1.0 } else { 0.0 };
            it.dot = approach(it.dot, want, kp);
            if it.dot != want {
                settled = false;
            }
            let dots = if dots_on { it.wins.len().clamp(1, MAX_DOTS) as f64 } else { 1.0 };
            it.dots = approach(it.dots, dots, kp);
            if it.dots != dots {
                settled = false;
            }
            if hovering && !self.dragging && pointer >= x - gap / 2.0 && pointer < x + size * it.wide + gap / 2.0 {
                self.hovered = Some(idx);
            }
            x += (b * it.scale * it.wide + gap) * it.presence;
        }

        if self.drag_files {
            // where dropped files can go, in screen px (magnified icons rise above the plate)
            use crate::dropfiles::Zone;
            let (d, wx, wy) = (self.dpi, self.win_x(), self.win_y());
            let (ox, oy) = self.slide_offset();
            let (px, py, pw, ph) = self.plate_box();
            let edge = self.edge();
            let outer = match edge {
                DockEdge::Bottom => py + ph,
                DockEdge::Left => px,
                DockEdge::Right => px + pw,
            };
            let win_h = self.win_h;
            let zones = self.items.iter()
                .filter(|it| !it.leaving && !it.stack && !it.folder && (it.trash || it.launch.is_some() || it.exe.is_some() || it.aumid.is_some()))
                .map(|it| {
                    let g = gap / 2.0;
                    let cross = crate::config::icon_cross(edge, outer, PAD, it.size, 0.0);
                    let (ix, iy) = match edge {
                        DockEdge::Bottom => (it.x, cross),
                        DockEdge::Left | DockEdge::Right => (cross, it.x),
                    };
                    let (l, t, r, btm) = match edge {
                        DockEdge::Bottom => (it.x - g, iy - 8.0, it.x + it.size + g, win_h),
                        DockEdge::Left => (px, it.x - g, ix + it.size + 8.0, it.x + it.size + g),
                        DockEdge::Right => (ix - 8.0, it.x - g, px + pw, it.x + it.size + g),
                    };
                    (
                        ((wx + l + ox) * d).round() as i32,
                        ((wy + t + oy) * d).round() as i32,
                        ((wx + r + ox) * d).round() as i32,
                        ((wy + btm + oy) * d).round() as i32,
                        if it.trash { Zone::Trash } else { Zone::Open },
                    )
                })
                .collect();
            crate::dropfiles::set_zones(self.hwnd, zones);
        }

        if self.cfg.attention_repeat && self.items.iter().any(|i| i.attention) {
            self.peek(ATTENTION_CYCLE); // an auto-hidden dock stays up while an app waits, not bouncing out of sight
        }
        if self.drag_files {
            self.spring_tick(); // no fan while files are held: they could not be dropped on it
        } else {
            self.spring = None;
            self.fan_tick(plate_bottom);
        }
        if self.cfg.festive() && self.cfg.snow && !side {
            let p = crate::dock_snow::Plate { left: self.plate_left as f32, top: plate_top as f32, width: self.plate_w as f32, radius: RADIUS as f32 };
            let near = mx >= self.plate_left - 24.0 && mx <= self.plate_left + self.plate_w + 24.0 && my >= plate_top - 40.0 && my <= self.win_h + 2.0;
            if near && self.hide < 0.5 && !self.dragging && self.pressed.is_none() {
                self.snow.brush(mx as f32, my as f32, p);
            } else {
                self.snow.pointer_left();
            }
            self.snow.step(dt as f32, self.win_h as f32, now);
            if self.snow.falling() {
                settled = false;
            }
        }
        // growing back runs on a slow timer, so the dock can sleep in between
        let grow = self.cfg.festive() && self.cfg.snow && !side && self.snow.growing();
        if grow != self.snow.timer {
            self.snow.timer = grow;
            unsafe {
                if grow {
                    SetTimer(self.hwnd, TIMER_SNOW, crate::dock_snow::GROW_MS, None);
                } else {
                    let _ = KillTimer(self.hwnd, TIMER_SNOW);
                }
            }
        }
        let want = if self.hovered.is_some() && !self.menu_up && !previews_open() { 1.0 } else { 0.0 };
        self.label_alpha = approach(self.label_alpha, want, 1.0 - (-dt * 22.0).exp());
        if self.label_alpha != want {
            settled = false;
        }

        self.render(plate_top, plate_bottom);

        // slid all the way out under a full-screen app: the window goes too, so nothing of ours is left over it
        if self.fullscreen && !show && self.hide >= 1.0 {
            self.conceal();
            return;
        }
        // nothing moving and the pointer is away: stop ticking until something wakes us
        let peeking = now < self.peek_until && !self.fullscreen;
        let hide_target = if slides && auto_hide_rests_hidden(desktop, peeking, now_secs(now, self.last_near)) { 1.0 } else { 0.0 };
        if settled && self.hide == hide_target && !hovering && self.items.iter().all(|i| !i.leaving) {
            self.awake = false; // sleep in GetMessage until the pointer, a timer or a launch wakes us
        }
    }

    /// Spring loading, as the Windows taskbar and macOS do: files held over a running app's icon for a moment
    /// bring its front window up (out of the icon if minimized), so they can be dropped into it. Raised, not
    /// activated: the drag's source keeps the focus until the drop. Once per stay on the icon.
    fn spring_tick(&mut self) {
        let cand = self.hovered.filter(|&i| !self.items[i].leaving && !self.items[i].wins.is_empty());
        let Some(i) = cand else {
            self.spring = None;
            return;
        };
        let key = self.items[i].key.clone();
        match &mut self.spring {
            Some((k, since, done)) if *k == key => {
                if *done || since.elapsed().as_secs_f64() < SPRING_DWELL {
                    return;
                }
                *done = true;
            }
            _ => {
                self.spring = Some((key, Instant::now(), false));
                return;
            }
        }
        // the app's windows are in z-order: the first one on screen, else the last one used
        let wins = &self.items[i].wins;
        let h = wins.iter().find(|w| unsafe { !IsIconic(w.hwnd).as_bool() }).unwrap_or(&wins[0]).hwnd;
        shell::bring_up(h); // restores a minimized one too, without activating it
    }

    /// Rest on an app with two or more windows and they fan out above its icon (once per visit).
    fn fan_tick(&mut self, _plate_bottom: f64) {
        let cand = self
            .hovered
            .filter(|_| self.cfg.window_fan && !self.menu_up && !self.dragging && self.pressed.is_none() && self.hide < 0.05)
            .filter(|&i| !self.items[i].leaving && self.items[i].wins.len() >= 2);
        let Some(i) = cand else {
            self.fan_hover = None;
            return;
        };
        let key = self.items[i].key.clone();
        match &mut self.fan_hover {
            Some((k, since, done)) if *k == key => {
                if *done || since.elapsed().as_secs_f64() < FAN_DWELL {
                    return;
                }
                *done = true;
            }
            _ => {
                self.fan_hover = Some((key, Instant::now(), false));
                return;
            }
        }
        let it = &self.items[i];
        // the picker, unless its thread is not running (then the fan, rather than nothing)
        let picker = self.cfg.window_preview != "fan" && crate::picker::running();
        if if picker { crate::picker::open_for(&it.key) } else { crate::fan::open_for(&it.key) } {
            return;
        }
        let d = self.dpi;
        let (sx, sy, w, h) = self.icon_screen(it.x, it.size);
        let (ox, oy) = self.slide_offset();
        let anchor = windows::Win32::Foundation::RECT {
            left: ((sx + ox) * d).round() as i32,
            top: ((sy + oy) * d).round() as i32,
            right: ((sx + ox + w) * d).round() as i32,
            bottom: ((sy + oy + h) * d).round() as i32,
        };
        let mut wins: Vec<(isize, String)> = it.wins.iter().map(|w| (w.hwnd.0 as isize, w.title.clone())).collect();
        if picker {
            // in the order the windows turned up, so each keeps its place from one look to the next
            wins.sort_by_key(|w| it.ring.iter().position(|h| *h == w.0).unwrap_or(usize::MAX));
        }
        let request = crate::fan::Request {
            key: it.key.clone(),
            wins,
            icon: it.icon.as_deref().cloned(),
            anchor,
            monitor: self.display.rect,
            scale: d as f32,
            motion: !self.cfg.reduce_motion,
            dock: self.hwnd.0 as isize,
            side: match self.edge() {
                DockEdge::Left => 1,
                DockEdge::Right => -1,
                DockEdge::Bottom => 0,
            },
        };
        if picker {
            crate::fan::hide();
            crate::picker::show(request);
        } else {
            crate::picker::hide();
            crate::fan::show(request);
        }
    }

    fn frame_key(&self, plate_top: f64, plate_bottom: f64, win_x: f64, win_y: f64, slide: f64, px: (u32, u32)) -> Vec<u64> {
        let f = |v: f64| v.to_bits();
        let mut k = vec![
            px.0 as u64, px.1 as u64, f(win_x), f(win_y), f(slide), f(plate_top), f(plate_bottom), f(self.plate_left),
            f(self.plate_w), f(self.seps.iter().sum::<f64>() + self.seps.len() as f64 * 1e5), f(self.label_alpha), f(self.label_at.0), f(self.label_at.1),
            self.hovered.map_or(u64::MAX, |h| h as u64),
            self.label.as_ref().map_or(0, |l| l.1.data().as_ptr() as u64),
            self.frost.as_ref().map_or(0, |p| p.data().as_ptr() as u64),
            self.dragging as u64 | (self.drag_out as u64) << 1, f(self.drag_x),
        ];
        for it in &self.items {
            let pressed = self.pressed.as_deref() == Some(it.key.as_str());
            k.extend([
                f(it.x), f(it.size), f(it.presence), f(it.dot), f(it.dots), f(it.bounce_t),
                it.attention_bounce as u64 | (pressed as u64) << 1 | (it.badge as u64) << 2,
                it.icon.as_ref().map_or(0, |i| Rc::as_ptr(i) as u64),
                it.badge_text.as_ref().map_or(0, |t| t.1.data().as_ptr() as u64),
            ]);
        }
        k.push(self.snow.gen);
        k.push(self.backdrop_gen); // last: a frame differing only here redraws just the glass
        k
    }

    fn width(&self, scale: impl Fn(&Item) -> f64) -> f64 {
        let (b, gap) = (self.b(), self.gap());
        let mut w = 0.0;
        for it in &self.items {
            if it.sep_before {
                w += gap + 1.0;
            }
            w += (b * scale(it) * it.wide + gap) * it.presence;
        }
        (w - gap).max(0.0)
    }

    fn render(&mut self, plate_top: f64, plate_bottom: f64) {
        let dpi = self.dpi;
        let (pw, ph) = ((self.win_w * dpi).round() as u32, (self.win_h * dpi).round() as u32);
        if self.surface.as_ref().map(|s| (s.w, s.h)) != Some((pw, ph)) {
            self.surface = Surface::new(pw.max(1), ph.max(1));
            self.drawn.clear();
        }
        // Cache the filtered label while the same icon is hovered.
        if let Some(i) = self.hovered {
            let item = &self.items[i];
            let name = if item.key == "trash" || item.key == "downloads" || item.launch.as_deref() == Some(APPS_ITEM) {
                crate::i18n::t(&item.name)
            } else {
                &item.name
            };
            if self.label.as_ref().map(|l| l.0.as_str()) != Some(name) {
                let font = Font { face: gfx::ui_face(), px: (14.0 * dpi).round() as i32, weight: 400 };
                self.label = gfx::smooth_text(name, font).map(|p| (name.to_string(), p));
            }
        }
        // badge numbers, rasterized at the largest size they get drawn at
        let b = self.b();
        let badge_h = b * 0.38;
        let badge_px = (badge_h * 0.64 * dpi * self.cfg.magnify).round() as i32;
        for it in &mut self.items {
            if it.badge > 0 && it.badge_text.as_ref().map(|t| t.0) != Some(it.badge) {
                let s = if it.badge > 999 { "999+".to_string() } else { it.badge.to_string() };
                it.badge_text = gfx::text_ex(&s, Font { face: gfx::ui_face(), px: badge_px.max(6), weight: 600 }, (255, 255, 255)).map(|p| (it.badge, p));
            }
        }

        let (win_x, win_y) = (self.win_x(), self.win_y());
        let slide = self.slide();
        let pressed_key = self.pressed.clone();

        // Re-rendering the plate costs ~10 ms of CPU on battery; when nothing it depends on has changed
        // (pointer resting on the dock, or the dock awake only because something else animates), skip it.
        let key = self.frame_key(plate_top, plate_bottom, win_x, win_y, slide, (pw, ph));
        if !self.drawn.is_empty() && key == self.drawn {
            return;
        }
        // only what is behind the plate changed: keep the icon layer, redraw just the glass under it
        let mut only_backdrop = self.over.is_some() && key.len() == self.drawn.len() && key[..key.len() - 1] == self.drawn[..key.len() - 1];
        self.drawn = key;
        let edge = self.edge();
        let vertical = edge.vertical();
        let (sox, soy) = self.slide_offset();
        let (plx, ply, plw, plh) = self.plate_box();
        let icon_at = |along: f64, size: f64, bounce: f64| {
            let outer = match edge {
                DockEdge::Bottom => ply + plh,
                DockEdge::Left => plx,
                DockEdge::Right => plx + plw,
            };
            let cross = crate::config::icon_cross(edge, outer, PAD, size, bounce);
            match edge {
                DockEdge::Bottom => (along, cross),
                DockEdge::Left | DockEdge::Right => (cross, along),
            }
        };
        let Some(surface) = self.surface.as_mut() else { return };
        let mut pm = surface.pixmap();
        pm.fill(Color::TRANSPARENT);

        let base = Transform::from_scale(dpi as f32, dpi as f32).pre_translate(sox as f32, soy as f32);
        let (pl, pt, pwid, phgt) = (plx as f32, ply as f32, plw as f32, plh as f32);
        let plate = gfx::rrect(pl, pt, pwid, phgt, RADIUS as f32);
        // colours are (b, g, r, a): the surface is BGRA
        let white = |a: u8| Color::from_rgba8(255, 255, 255, a);

        if let Some(plate) = &plate {
            // soft drop shadow: stacked, growing, faint pills (cheap stand-in for a blur, redrawn every frame).
            // Only the ring outside the plate is filled: the glass covers the rest.
            for i in 1..=6 {
                let g = i as f32 * 1.0;
                let ring = gfx::rrect(pl - g, pt - g + 1.5, pwid + g * 2.0, phgt + g * 2.0, RADIUS as f32 + g).map(|outer| {
                    let mut pb = PathBuilder::new();
                    pb.push_path(&outer);
                    pb.push_path(plate);
                    pb.finish()
                });
                if let Some(p) = ring.flatten() {
                    let mut paint = Paint::default();
                    paint.anti_alias = true;
                    paint.set_color(Color::from_rgba8(0, 0, 0, 0x03));
                    pm.fill_path(&p, &paint, FillRule::EvenOdd, base, None);
                }
            }
            // what is behind the plate, in screen px: the wallpaper, then every app window there, live
            let (rl, rt, rr, rb) = match edge {
                DockEdge::Bottom => (win_x, win_y + ply, win_x + self.win_w, win_y + ply + plh),
                DockEdge::Left | DockEdge::Right => (win_x + plx, win_y + ply, win_x + plx + plw, win_y + ply + plh),
            };
            let region = windows::Win32::Foundation::RECT {
                left: (rl * dpi).floor() as i32,
                top: (rt * dpi).floor() as i32,
                right: (rr * dpi).ceil() as i32,
                bottom: (rb * dpi).ceil() as i32,
            };
            let glass_id = self.glass.as_ref().map_or(0, |g| g.data().as_ptr() as usize);
            let cached = self.behind.as_ref().is_some_and(|c| c.0 == region && c.1 == self.backdrop_gen && c.2 == glass_id)
                && self.backdrop.as_ref().filter(|_| self.cfg.live_glass).is_none_or(|b| b.region() == region);
            if !cached {
                self.behind = None;
            }
            let fresh = if cached { None } else { self.glass.as_ref().and_then(|g| {
                if self.wall_strip.as_ref().is_none_or(|w| w.0 != region || w.1 != glass_id) {
                    let mut strip = Pixmap::new((region.right - region.left).max(1) as u32, (region.bottom - region.top).max(1) as u32)?;
                    let (sx, sy) = ((self.screen_w * dpi) as f32 / g.width() as f32, (self.screen_h * dpi) as f32 / g.height() as f32);
                    strip.draw_pixmap(
                        0, 0, g.as_ref(), &PixmapPaint { quality: FilterQuality::Bilinear, ..Default::default() },
                        Transform::from_scale(sx, sy).post_translate((self.display.rect.left - region.left) as f32, (self.display.rect.top - region.top) as f32), None,
                    );
                    self.wall_strip = Some((region, glass_id, strip));
                }
                let mut comp = self.wall_strip.as_ref()?.2.clone();
                if let Some(b) = self.backdrop.as_mut().filter(|_| self.cfg.live_glass) {
                    if self.hidden {
                        b.clear();
                    } else {
                        if region != b.region() {
                            b.update(region);
                        }
                        b.draw(region, &mut comp);
                    }
                }
                gfx::soften(&mut comp);
                Some(comp)
            }) };
            if let Some(c) = fresh {
                self.behind = Some((region, self.backdrop_gen, glass_id, c));
            }
            let d = dpi as f32;
            let gkey = [
                glass_key_px((pl + sox as f32) * d), glass_key_px((pt + soy as f32) * d), glass_key_px(pwid * d), glass_key_px(phgt * d),
                glass_key_px(win_x as f32 * d) ^ glass_key_px(win_y as f32 * d).rotate_left(16), (self.backdrop_gen as u32) ^ (glass_id as u32),
            ];
            if !fresh_used(&self.glass_layer, &gkey) || self.glass_layer.is_none() {
                self.glass_layer = self.behind.as_ref().map(|c| &c.3).and_then(|g| {
                    gfx::liquid_glass(
                        g, (pl + sox as f32) * d, (pt + soy as f32) * d, pwid * d, phgt * d, RADIUS as f32 * d, 16.0 * d,
                        ((win_x * dpi) as f32, (win_y * dpi) as f32), (region.left as f32, region.top as f32),
                    )
                }).map(|(mut p, x, y)| {
                    // the plate's white tint, baked into the cached layer instead of a gradient fill per frame
                    gfx::white_wash(&mut p, (pt + soy as f32) * d - y as f32, phgt * d, 0x14, 0x06);
                    (gkey, p, x, y)
                });
            }
            let glass = self.glass_layer.as_ref();
            if let Some((_, layer, gx, gy)) = glass {
                gfx::blit_over(&mut pm, layer, *gx, *gy);
            } else if let Some(fr) = &self.frost {
                let (fx, fy) = ((self.screen_w / fr.width() as f64) as f32, (self.screen_h / fr.height() as f64) as f32);
                let mut paint = Paint::default();
                paint.anti_alias = true;
                paint.shader = Pattern::new(
                    fr.as_ref(), SpreadMode::Pad, FilterQuality::Bilinear, 1.0,
                    Transform::from_scale(fx, fy).post_translate((self.display.rect.left as f64 / dpi - win_x - sox) as f32, (self.display.rect.top as f64 / dpi - win_y - soy) as f32),
                );
                pm.fill_path(plate, &paint, FillRule::Winding, base, None);
            }
            // the tint the user picked (Settings → Dock → Glass tint); none by default: clear glass as in 0.7.0
            if let Some((r, g, b, a)) = self.cfg.dock_tint_rgba(self.system_dark) {
                let mut paint = Paint::default();
                paint.anti_alias = true;
                paint.set_color(Color::from_rgba8(b, g, r, a)); // the surface is BGRA
                pm.fill_path(plate, &paint, FillRule::Winding, base, None);
            }
        }
        // The running dot is light on dark glass and dark on light glass, as on macOS. Decide it per icon from
        // the glass just drawn right under the dot: one guess from the whole wallpaper strip missed a light patch
        // behind the plate (issue #8), and could not follow windows moving behind the live glass.
        {
            let (w, h) = (pm.width() as i32, pm.height() as i32);
            let px = pm.data_mut();
            let r = (3.0 * dpi).round().max(1.0) as i32;
            for it in self.items.iter_mut().filter(|i| i.size >= 0.5) {
                let (dcx, dcy) = match edge {
                    DockEdge::Bottom => (it.x + it.size / 2.0, ply + plh - 3.5),
                    DockEdge::Left => (plx + 3.5, it.x + it.size / 2.0),
                    DockEdge::Right => (plx + plw - 3.5, it.x + it.size / 2.0),
                };
                let cx = ((dcx + sox) * dpi).round() as i32;
                let cy = ((dcy + soy) * dpi).round() as i32;
                let dark = dot_dark_on(px, w, h, cx, cy, r, it.dot_dark).unwrap_or(!self.system_dark);
                if dark != it.dot_dark {
                    it.dot_dark = dark;
                    only_backdrop = false;
                }
            }
        }
        // everything over the glass goes on its own layer, kept for frames where only the backdrop changed
        let mut over = self.over.take().filter(|o| (o.width(), o.height()) == (pw, ph)).or_else(|| Pixmap::new(pw.max(1), ph.max(1)));
        if let (false, Some(over)) = (only_backdrop, over.as_mut()) {
        over.fill(Color::TRANSPARENT);
        let mut pm = over.as_mut();
        if plate.is_some() {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            let (g0, g1) = match edge {
                DockEdge::Right => (Point::from_xy(pl + pwid, pt), Point::from_xy(pl, pt)),
                DockEdge::Left => (Point::from_xy(pl, pt), Point::from_xy(pl + pwid, pt)),
                DockEdge::Bottom => (Point::from_xy(0.0, pt), Point::from_xy(0.0, pt + phgt)),
            };
            let grad = |a: u8, b: u8| LinearGradient::new(
                g0, g1,
                vec![GradientStop::new(0.0, white(a)), GradientStop::new(1.0, white(b))],
                SpreadMode::Pad, Transform::identity(),
            );
            // macOS edge: a faint dark outline for separation, and a thin light rim just inside it,
            // brightest along the top like light catching glass
            let hair = Stroke { width: 1.0 / dpi as f32, ..Default::default() };
            if let Some(edge) = gfx::rrect(pl, pt, pwid, phgt, RADIUS as f32) {
                let mut dark = Paint::default();
                dark.anti_alias = true;
                dark.set_color(Color::from_rgba8(0, 0, 0, 0x38));
                pm.stroke_path(&edge, &dark, &hair, base, None);
            }
            let inset = 1.0 / dpi as f32;
            if let (Some(g), Some(rim)) = (grad(0x66, 0x14), gfx::rrect(pl + inset, pt + inset, pwid - inset * 2.0, phgt - inset * 2.0, RADIUS as f32 - inset)) {
                paint.shader = g;
                pm.stroke_path(&rim, &paint, &hair, base, None);
            }
            if self.cfg.festive() && self.cfg.snow && !vertical {
                // Christmas: snow lying along the top of the dock (the pointer brushes it off)
                self.snow.draw(&mut pm, base, crate::dock_snow::Plate { left: pl, top: pt, width: pwid, radius: RADIUS as f32 }, !self.system_dark);
            }
        }
        for &sx in &self.seps {
            let r = if vertical {
                Rect::from_xywh(pl + 11.0, sx as f32, pwid - 22.0, 1.0)
            } else {
                Rect::from_xywh(sx as f32, pt + 11.0, 1.0, phgt - 22.0)
            };
            if let Some(r) = r {
                let mut paint = Paint::default();
                paint.set_color(if self.system_dark { white(0x70) } else { Color::from_rgba8(32, 32, 32, 0x50) });
                pm.fill_rect(r, &paint, base, None);
            }
        }

        // the dragged icon is drawn last so it floats over its neighbours
        let order: Vec<usize> = {
            let mut v: Vec<usize> = (0..self.items.len()).collect();
            if let Some(k) = &pressed_key {
                if let Some(p) = v.iter().position(|&i| &self.items[i].key == k) {
                    let x = v.remove(p);
                    v.push(x);
                }
            }
            v
        };
        let mut badges_to_draw = Vec::new();
        let festive = self.cfg.festive();
        for &idx in &order {
            let it = &self.items[idx];
            if it.size < 0.5 {
                continue;
            }
            let is_pressed = pressed_key.as_deref() == Some(it.key.as_str());
            let bounce = {
                // same as bounce_of, inlined: self is partly borrowed
                if it.attention_bounce {
                    let cur = it.bounce_t % ATTENTION_CYCLE;
                    if cur < ATTENTION_HOP { b * 0.9 * (std::f64::consts::PI * cur / ATTENTION_HOP).sin() } else { 0.0 }
                } else if it.bounce_t > 0.0 {
                    b * 0.55 * (std::f64::consts::PI * (it.bounce_t % LAUNCH_PERIOD) / LAUNCH_PERIOD).sin().abs()
                } else {
                    0.0
                }
            };
            let along = if is_pressed && self.dragging { self.drag_x - it.size / 2.0 } else { it.x };
            let (ix, iy) = icon_at(along, it.size, bounce);
            let opacity = if is_pressed {
                if self.dragging { if self.drag_out { 0.45 } else { 0.9 } } else { 0.6 }
            } else {
                (it.presence * 1.3).min(1.0)
            };
            if let Some(ic) = &it.icon {
                let (dw, dh) = (ic.width() as f64, ic.height() as f64);
                // a wide chip that has not been rebuilt yet still has to sit inside one square slot
                let (s, dx, dy) = if vertical && dw > dh + 0.5 {
                    let s = it.size / dw.max(dh);
                    (s as f32, ((it.size - dw * s) / 2.0) as f32, ((it.size - dh * s) / 2.0) as f32)
                } else {
                    ((it.size / dh) as f32, 0.0, 0.0)
                };
                let tf = base.pre_translate(ix as f32 + dx, iy as f32 + dy).pre_scale(s, s);
                let pp = PixmapPaint { opacity: opacity as f32, quality: FilterQuality::Bilinear, ..Default::default() };
                pm.draw_pixmap(0, 0, ic.as_ref().as_ref(), &pp, tf, None);
            }
            let a = it.dot * it.presence;
            if a > 0.01 {
                // macOS: a small light dot on dark glass, a dark one on light glass. One per window up to three:
                // as a window opens the dots move apart and the new one fades in beside them (it.dots is eased)
                let count = it.dots.max(1.0);
                let radius = 2.2 - 0.25 * (count - 1.0).min(1.0);
                for k in 0..count.ceil() as usize {
                    let ak = a * (count - k as f64).clamp(0.0, 1.0);
                    let dx = (k as f64 - (count - 1.0) / 2.0) * DOT_STEP;
                    let (dcx, dcy) = match edge {
                        DockEdge::Bottom => (ix + it.size / 2.0 + dx, ply + plh - 3.5),
                        DockEdge::Left => (plx + 3.5, iy + it.size / 2.0 + dx),
                        DockEdge::Right => (plx + plw - 3.5, iy + it.size / 2.0 + dx),
                    };
                    let Some(c) = PathBuilder::from_circle(dcx as f32, dcy as f32, radius as f32) else { continue };
                    let mut paint = Paint::default();
                    paint.anti_alias = true;
                    if festive {
                        // Christmas: fairy lights in red, green and gold along the dock (BGRA)
                        let (b, g, r) = [(0x3A, 0x3A, 0xE8), (0x58, 0xB8, 0x2E), (0x40, 0xC4, 0xF5)][(idx + k) % 3];
                        paint.set_color(Color::from_rgba8(b, g, r, (0xF0 as f64 * ak) as u8));
                    } else if it.dot_dark {
                        paint.set_color(Color::from_rgba8(0x22, 0x1C, 0x1C, (0xC0 as f64 * ak) as u8));
                    } else {
                        paint.set_color(Color::from_rgba8(0xF2, 0xF2, 0xF2, (0xE0 as f64 * ak) as u8));
                    }
                    pm.fill_path(&c, &paint, FillRule::Winding, base, None);
                }
            }
            if it.badge > 0 {
                badges_to_draw.push((idx, ix, iy, opacity));
            }
        }

        // badges over every icon (a neighbour's corner overlaps them), under the label
        for (idx, ix, iy, op) in badges_to_draw {
            let it = &self.items[idx];
            let Some((_, txt)) = &it.badge_text else { continue };
            let s = it.size / b; // scaled with the icon
            let h = badge_h * s;
            let text_scale = s / self.cfg.magnify; // text was rasterized for the fully magnified size
            let (tw, th) = (txt.width() as f64 / dpi * text_scale, txt.height() as f64 / dpi * text_scale);
            let bw = (tw + 2.0 * 0.26 * h).max(h);
            let bx = ix + it.size * 0.94 - bw * 0.72;
            let by = iy + it.size * 0.05 - h * 0.32;
            if let Some(pill) = gfx::rrect(bx as f32, by as f32, bw as f32, h as f32, (h / 2.0) as f32) {
                let mut paint = Paint::default();
                paint.anti_alias = true;
                // soft shadow: a slightly bigger, faint dark pill one pixel down
                if let Some(sh) = gfx::rrect((bx - 0.5) as f32, (by + 0.5) as f32, (bw + 1.0) as f32, (h + 1.0) as f32, (h / 2.0 + 0.5) as f32) {
                    paint.set_color(Color::from_rgba8(0, 0, 0, (0x30 as f64 * op) as u8));
                    pm.fill_path(&sh, &paint, FillRule::Winding, base, None);
                }
                paint.set_color(Color::from_rgba8(0x30, 0x3B, 0xFF, (255.0 * op) as u8)); // macOS system red
                pm.fill_path(&pill, &paint, FillRule::Winding, base, None);
            }
            let tx = bx + (bw - tw) / 2.0;
            let ty = by + (h - th) / 2.0 - h * 0.02;
            let k = (text_scale / dpi) as f32; // pixmap pixels → DIPs, then to the badge's scale
            let tf = base.pre_translate(tx as f32, ty as f32).pre_scale(k, k);
            let pp = PixmapPaint { opacity: op as f32, quality: FilterQuality::Bilinear, ..Default::default() };
            pm.draw_pixmap(0, 0, txt.as_ref(), &pp, tf, None);
        }

        // tooltip label above the hovered icon; fades out where it was
        if let (Some(i), Some((_, txt))) = (self.hovered, &self.label) {
            let it = &self.items[i];
            let (lw, lh) = (txt.width() as f64 / dpi + 22.0, txt.height() as f64 / dpi + 10.0);
            let (ix, iy) = icon_at(it.x, it.size, 0.0);
            self.label_at = match edge {
                DockEdge::Bottom => {
                    let lx = (it.x + it.size * it.wide / 2.0 - lw / 2.0).clamp(4.0, (self.win_w - lw - 4.0).max(4.0));
                    (lx, iy - lh - 10.0, lw, lh)
                }
                DockEdge::Left => {
                    let ly = (it.x + it.size / 2.0 - lh / 2.0).clamp(4.0, (self.win_h - lh - 4.0).max(4.0));
                    ((ix + it.size + 10.0).min((self.win_w - lw - 4.0).max(4.0)), ly, lw, lh)
                }
                DockEdge::Right => {
                    let ly = (it.x + it.size / 2.0 - lh / 2.0).clamp(4.0, (self.win_h - lh - 4.0).max(4.0));
                    ((ix - lw - 10.0).max(4.0), ly, lw, lh)
                }
            };
        }
        if self.label_alpha > 0.01 {
            if let Some((_, txt)) = &self.label {
                let (lx, ly, lw, lh) = self.label_at;
                let la = self.label_alpha;
                if let Some(bg) = gfx::rrect(lx as f32, ly as f32, lw as f32, lh as f32, 7.0) {
                    let mut paint = Paint::default();
                    paint.anti_alias = true;
                    paint.set_color(Color::from_rgba8(0x2A, 0x26, 0x26, (0xD8 as f64 * la) as u8));
                    pm.fill_path(&bg, &paint, FillRule::Winding, base, None);
                    paint.set_color(white((0x40 as f64 * la) as u8));
                    pm.stroke_path(&bg, &paint, &Stroke { width: 0.8, ..Default::default() }, base, None);
                }
                let tf = Transform::from_translate(((lx + 11.0 + sox) * dpi).round() as f32, ((ly + 5.0 + soy) * dpi).round() as f32);
                pm.draw_pixmap(0, 0, txt.as_ref(), &PixmapPaint { opacity: la as f32, ..Default::default() }, tf, None);
            }
        }

        if self.cfg.festive() && self.cfg.snow && !vertical {
            self.snow.draw_flakes(&mut pm, base, self.win_h as f32, !self.system_dark);
        }
        }
        if let Some(o) = &over {
            gfx::over_sparse(pm.data_mut(), o.data());
        }
        self.over = over;
        surface.present(self.hwnd, (win_x * dpi).round() as i32, (win_y * dpi).round() as i32);
    }

    // -------------------------------------------------------------- events

    pub fn on_foreground(&mut self, h: HWND) {
        if !h.0.is_null() {
            self.last_app = h;
            self.update_badges();
        }
        // An auto-hiding dock follows the desktop: it comes out when no app is in front and slides away
        // when one is. This event is the only way to wake a dock that is asleep with its plate off screen.
        if self.cfg.auto_hide {
            self.wake();
        }
    }

    pub fn handle(&mut self, e: DockEv) -> Option<Act> {
        match e {
            DockEv::Wake => self.wake(),
            DockEv::Down => self.on_down(),
            DockEv::Up => return self.on_up(),
            DockEv::RightUp => return self.context_menu(),
            DockEv::Refresh => {
                let dark = crate::sysctl::system_dark();
                if self.system_dark != dark {
                    self.system_dark = dark;
                    self.drawn.clear();
                    self.wake();
                }
                if self.main_dock() && self.cfg.hide_taskbar {
                    taskbar::keep_hidden();
                }
                if !self.hidden {
                    crate::ensure_no_activate(self.hwnd);
                    self.refresh(false);
                    // safety net for window changes no event told us about
                    ev(self.hwnd, DockEv::BackdropRecheck);
                }
            }
            DockEv::Toasts => self.poll_toasts(),
            DockEv::DragFiles(on) => {
                if on && !self.drag_files {
                    previews_hide(); // a fan or picker left open is no place to drop files
                }
                self.drag_files = on;
                self.spring = None; // each drag springs afresh, even over the icon the last one ended on
                if !on {
                    crate::dropfiles::set_zones(self.hwnd, Vec::new());
                }
                self.wake();
            }
            DockEv::DropFiles(files, x, y) => self.drop_files(&files, x, y),
            DockEv::FanPick(v) => {
                let h = HWND(v as *mut _);
                if !unsafe { IsWindow(h) }.as_bool() {
                    return None;
                }
                // a minimized one comes back out of the icon with the genie; one on screen just comes forward
                if unsafe { IsIconic(h) }.as_bool() {
                    return Some(Act::Restore { front: h, minimized: vec![h] });
                }
                shell::activate(h);
            }
            DockEv::Edge => {
                if self.hidden {
                    self.fs_edge_poll();
                } else if (self.hide > 0.0 && self.at_bottom_edge()) || (self.hide < 1.0 && !self.awake) {
                    self.wake();
                }
            }
            DockEv::MiddleUp => {
                if let Some(i) = self.app_under_pointer() {
                    self.open_new_window(i);
                }
            }
            DockEv::Wallpaper => {
                // Windows says so as the new wallpaper starts to fade in: what is drawn now is still mostly the
                // old one, so look again a few times while it settles
                gfx::forget_desktop();
                self.load_frost();
                self.wall_settle = 4;
                unsafe { SetTimer(self.hwnd, TIMER_WALLPAPER_SETTLE, 700, None) };
            }
            DockEv::WallpaperSettle => {
                gfx::forget_desktop();
                let _ = self.reload_frost_if_changed();
                self.wall_settle = self.wall_settle.saturating_sub(1);
                if self.wall_settle == 0 {
                    unsafe { let _ = KillTimer(self.hwnd, TIMER_WALLPAPER_SETTLE); }
                }
            }
            DockEv::WallpaperCheck => {
                // a render of the desktop takes ~40 ms: not while the dock is animating, or hidden
                if !self.hidden && !self.awake && self.reload_frost_if_changed() {
                    // the desktop changed without a word (slideshow, Spotlight): tell the menu bar and widgets,
                    // and the other docks, as Windows would have
                    tell_wallpaper_changed(self.hwnd);
                }
            }
            DockEv::Backdrop(layout) => {
                if layout {
                    self.bd_due.1 = true;
                } else {
                    self.bd_due.0 = true;
                }
                let wait = self.bd_last + 1.0 / BACKDROP_FPS - self.clock.elapsed().as_secs_f64();
                if wait <= 0.0 {
                    self.backdrop_tick();
                } else if !self.bd_timer {
                    // until the timer fires, the capture thread posts nothing more (its pending flag stays set)
                    self.bd_timer = true;
                    unsafe { SetTimer(self.hwnd, TIMER_BACKDROP, (wait * 1000.0).ceil() as u32, None) };
                }
            }
            DockEv::BackdropRecheck => {
                if let Some(b) = self.backdrop.as_mut().filter(|_| self.cfg.live_glass) {
                    if !self.hidden && b.update(b.region()) {
                        self.backdrop_gen += 1;
                        self.wake();
                    }
                }
            }
            DockEv::BackdropTick => {
                self.bd_timer = false;
                self.backdrop_tick();
            }
            DockEv::BackdropReady => {
                if let Some(b) = self.backdrop.as_mut().filter(|_| self.cfg.live_glass) {
                    if b.take() && !self.hidden {
                        self.backdrop_gen += 1;
                        self.wake();
                    }
                }
            }
            DockEv::Flash(h) => self.wants_attention(HWND(h as *mut _)),
            // Windows sends a burst while monitors come and go: settle first
            DockEv::DisplayChanged => unsafe {
                SetTimer(self.hwnd, TIMER_DISPLAY, 400, None);
            },
            DockEv::DisplaySettled => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_DISPLAY);
                }
                self.apply_display();
            }
            DockEv::AppBar(ABN_POSCHANGED, _) => {
                if !self.cfg.auto_hide {
                    self.reserve();
                }
            }
            DockEv::AppBar(ABN_FULLSCREENAPP, _) => return Some(Act::Fullscreen),
            DockEv::AppBar(..) => {}
        }
        None
    }
}

/// What the shell worker found for the Trash and Downloads tiles.
#[derive(Default)]
struct ShellTiles {
    gen: u64,
    downloads: Option<String>,
    downloads_icon: Option<Pixmap>,
    trash_icon: Option<Pixmap>,
}

/// Real name + icon for a running app, resolved on a worker (see kick_run_resolve). Keyed by the
/// dock item key; refresh applies each entry once and caches it in Dock::icons.
static RUN_IDENT: LazyLock<Mutex<HashMap<String, (String, Option<Pixmap>)>>> = LazyLock::new(Default::default);
static RUN_BUSY: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// Swap a worker's real name + icon into a running-app placeholder that is already on the dock.
fn apply_run_idents(old: &mut HashMap<String, Item>, icons: &mut HashMap<String, (String, Option<Rc<Pixmap>>)>) {
    let pending = std::mem::take(&mut *RUN_IDENT.lock().unwrap_or_else(|e| e.into_inner()));
    for (key, (name, icon)) in pending {
        let icon = icon.map(Rc::new);
        if let Some(it) = old.get_mut(&key) {
            it.name = name.clone();
            it.icon = icon.clone();
        }
        icons.insert(key, (name, icon));
    }
}

/// Cheap, shell-free name for the instant a running app first appears: the exe file stem
/// (capitalized), or the window title for the shared UWP host. The real name arrives from a worker.
fn quick_run_name(exe: Option<&str>, title: &str) -> String {
    if let Some(e) = exe {
        if !e.to_lowercase().ends_with("applicationframehost.exe") {
            if let Some(stem) = std::path::Path::new(e).file_stem().map(|s| s.to_string_lossy().into_owned()) {
                if !stem.is_empty() {
                    let mut c = stem.chars();
                    return match c.next() {
                        Some(f) if f.is_lowercase() => f.to_uppercase().chain(c).collect(),
                        _ => stem,
                    };
                }
            }
        }
    }
    if !title.is_empty() { title.to_string() } else { "App".to_string() }
}

/// The running-app branch of app_icon_uncached, as a free function so a worker can call it.
fn resolve_run_icon(spec: &str, exe: Option<&str>, px: u32, tiles: bool, over: Option<&str>) -> Option<Pixmap> {
    if let Some(path) = over {
        let lower = path.to_lowercase();
        let raw = if lower.ends_with(".exe") || lower.ends_with(".dll") || lower.ends_with(".lnk") {
            shell::icon(path, 256)
        } else {
            gfx::image_file(path, 256)
        };
        if let Some(t) = raw.and_then(|r| tile::fit(&r, px)) {
            return Some(t);
        }
    }
    let ask = if tiles { 256 } else { px };
    let raw = shell::icon(spec, ask).or_else(|| exe.and_then(|e| shell::icon(e, ask)))?;
    if tiles {
        if let Some(t) = tile::make(&raw, px) {
            return Some(t);
        }
    }
    Some(raw)
}

/// Resolve a running app's real name + icon off the UI thread and post WM_DOCK_REFRESH. One worker
/// per key at a time; the result lands in RUN_IDENT for the next refresh to pick up.
fn kick_run_resolve(key: String, spec: String, exe: Option<String>, aumid: Option<String>, title: String, px: u32, tiles: bool, over: Option<String>, hwnd: isize) {
    {
        let mut busy = RUN_BUSY.lock().unwrap_or_else(|e| e.into_inner());
        if busy.contains(&key) {
            return;
        }
        busy.insert(key.clone());
    }
    std::thread::spawn(move || {
        let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED) };
        let name = shell::friendly_name(exe.as_deref(), aumid.as_deref(), &title);
        let icon = resolve_run_icon(&spec, exe.as_deref(), px, tiles, over.as_deref());
        RUN_IDENT.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone(), (name, icon));
        RUN_BUSY.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut _), crate::picker::WM_DOCK_REFRESH, WPARAM(0), LPARAM(0));
        }
    });
}

struct TileState {
    /// (configured Downloads folder, icon px) of the last request
    key: Option<(Option<String>, u32)>,
    busy: bool,
    done: Option<Instant>,
    last: Option<ShellTiles>,
}

static TILES: Mutex<TileState> = Mutex::new(TileState { key: None, busy: false, done: None, last: None });

/// The Trash and Downloads tiles, resolved on a worker thread. The Downloads folder can be on a drive that is gone or
/// on a network share, where even the existence check stalls for seconds, and the dock's refresh runs on the UI
/// thread every 700 ms: that froze 0.6.3 on 6 Dec 2026 (hang.log: Dock::refresh → Path::is_dir). A new lookup starts
/// when the last answer is older than `max_age` or was for another folder or icon size, never two at once, so a
/// stuck one only keeps the old answer. Returns the newest answer when it is newer than `seen`. `wait` (the first
/// refresh) waits up to 300 ms so the tiles are there from the start.
fn shell_tiles(configured: Option<String>, px: u32, max_age: Duration, seen: u64, wait: bool) -> Option<ShellTiles> {
    let lock = || TILES.lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut t = lock();
        let key = (configured.clone(), px);
        let stale = t.key.as_ref() != Some(&key) || t.done.is_none_or(|d| d.elapsed() >= max_age);
        if stale && !t.busy {
            t.busy = true;
            t.key = Some(key);
            // each part is published as soon as it is known, so a stalled Downloads drive cannot hold up the Trash
            fn publish(f: impl FnOnce(&mut ShellTiles)) {
                let mut t = TILES.lock().unwrap_or_else(|e| e.into_inner());
                let mut l = t.last.take().unwrap_or_default();
                l.gen += 1;
                f(&mut l);
                t.last = Some(l);
            }
            std::thread::spawn(move || {
                let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED) };
                let trash_icon = shell::icon(TRASH, px);
                publish(|l| l.trash_icon = trash_icon);
                let downloads = configured.filter(|d| std::path::Path::new(d).is_dir()).or_else(downloads_dir);
                let downloads_icon = downloads.as_deref().and_then(|d| shell::icon(d, px));
                publish(|l| {
                    l.downloads = downloads;
                    l.downloads_icon = downloads_icon;
                });
                let mut t = TILES.lock().unwrap_or_else(|e| e.into_inner());
                t.busy = false;
                t.done = Some(Instant::now());
            });
        }
    }
    let end = Instant::now() + Duration::from_millis(if wait { 300 } else { 0 });
    loop {
        {
            let t = lock();
            if !t.busy || Instant::now() >= end {
                let l = t.last.as_ref().filter(|l| l.gen != seen)?;
                return Some(ShellTiles { gen: l.gen, downloads: l.downloads.clone(), downloads_icon: l.downloads_icon.clone(), trash_icon: l.trash_icon.clone() });
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Makes the next refresh look the tiles up again (after emptying the Recycle Bin).
fn shell_tiles_stale() {
    TILES.lock().unwrap_or_else(|e| e.into_inner()).done = None;
}

/// The user's Downloads folder (FOLDERID_Downloads, so a moved folder is found too).
fn downloads_dir() -> Option<String> {
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Downloads, KNOWN_FOLDER_FLAG(0), None) {
            let s = p.to_string().ok();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
            if let Some(s) = s.filter(|s| std::path::Path::new(s).is_dir()) {
                return Some(s);
            }
        }
        let s = format!("{}\\Downloads", std::env::var("USERPROFILE").ok()?);
        std::path::Path::new(&s).is_dir().then_some(s)
    }
}

/// Whether the running dot centred at (cx, cy) should be dark, from the glass under it in a BGRA premultiplied
/// buffer w x h (a 3-row band 2r+1 wide). None where nothing opaque is under it. ~0.49 is where both dots stand
/// out equally; the gap around it (was_dark) keeps a dot from flickering over a moving backdrop.
fn dot_dark_on(px: &[u8], w: i32, h: i32, cx: i32, cy: i32, r: i32, was_dark: bool) -> Option<bool> {
    let (mut sum, mut n) = (0.0, 0);
    for y in (cy - 1).max(0)..=(cy + 1).min(h - 1) {
        for x in (cx - r).max(0)..=(cx + r).min(w - 1) {
            let i = (y * w + x) as usize * 4;
            let a = px[i + 3] as f64;
            if a >= 128.0 {
                sum += (0.0722 * px[i] as f64 + 0.7152 * px[i + 1] as f64 + 0.2126 * px[i + 2] as f64) / a;
                n += 1;
            }
        }
    }
    let l = (n > 0).then(|| sum / n as f64)?;
    Some(if was_dark { l > 0.45 } else { l > 0.53 })
}



#[cfg(test)]
mod glass_key_tests {
    use super::glass_key_px;

    #[test]
    fn a_left_slide_does_not_share_one_glass_key() {
        // past the left edge these used to all become 0, and the plate stopped
        assert_eq!((-12.0f32 * 16.0).round() as u32, 0);
        assert_ne!(glass_key_px(0.0), glass_key_px(-0.5));
        assert_ne!(glass_key_px(-0.5), glass_key_px(-12.0));
    }
}

#[cfg(test)]
mod close_all_tests {
    use super::close_all_asks;

    #[test]
    fn close_all_windows_asks_from_three_windows() {
        // the item is only offered with two or more: two close straight away, three or more ask first
        assert!(!close_all_asks(2));
        assert!(close_all_asks(3));
        assert!(close_all_asks(12));
    }
}

#[cfg(test)]
mod ring_tests {
    use super::{next_in_ring, update_ring};

    #[test]
    fn a_click_steps_through_every_window_and_comes_round() {
        let ring = [10, 20, 30];
        let all = |_| true;
        assert_eq!(next_in_ring(&ring, 10, all), Some(20));
        assert_eq!(next_in_ring(&ring, 20, all), Some(30));
        assert_eq!(next_in_ring(&ring, 30, all), Some(10));
        // a window that closed since the last refresh is stepped over
        assert_eq!(next_in_ring(&ring, 10, |h| h != 20), Some(30));
        // nothing else left, or the window in front is not one of them: no step
        assert_eq!(next_in_ring(&ring, 10, |h| h == 10), None);
        assert_eq!(next_in_ring(&ring, 99, all), None);
        assert_eq!(next_in_ring(&[10], 10, all), None);
    }

    #[test]
    fn the_ring_keeps_its_order_when_focus_reshuffles_the_windows() {
        let mut ring = Vec::new();
        update_ring(&mut ring, &[3, 2, 1]);
        assert_eq!(ring, [3, 2, 1]);
        // focus moved (z-order changed): same order
        update_ring(&mut ring, &[1, 3, 2]);
        assert_eq!(ring, [3, 2, 1]);
        // one closed, one opened: the new one goes last
        update_ring(&mut ring, &[4, 1, 3]);
        assert_eq!(ring, [3, 1, 4]);
        update_ring(&mut ring, &[]);
        assert!(ring.is_empty());
    }
}

#[cfg(test)]
mod auto_hide_tests {
    use super::{auto_hide_rests_hidden, auto_hide_show};

    #[test]
    fn the_desktop_keeps_an_auto_hiding_dock_out() {
        assert!(auto_hide_show(true, false, 10.0, 350.0));
        assert!(!auto_hide_rests_hidden(true, false, 10.0));
        // an app in front hides it again once the leave delay has passed, even without a new pointer move
        assert!(!auto_hide_show(false, false, 10.0, 350.0));
        assert!(auto_hide_rests_hidden(false, false, 10.0));
    }

    #[test]
    fn peeking_and_the_leave_delay_still_bring_the_dock_up_over_an_app() {
        assert!(auto_hide_show(false, true, 10.0, 350.0));
        assert!(auto_hide_show(false, false, 0.1, 350.0));
        assert!(!auto_hide_show(false, false, 0.1, 0.0)); // zero delay: only the peek or desktop keeps it out
        assert!(!auto_hide_rests_hidden(false, true, 10.0));
        assert!(!auto_hide_rests_hidden(false, false, 0.1));
    }
}

#[cfg(test)]
mod dot_tests {
    #[test]
    fn running_dot_follows_the_glass_under_it() {
        let (w, h) = (40, 10);
        let fill = |b: u8, g: u8, r: u8, a: u8| (0..w * h).flat_map(|_| [b, g, r, a]).collect::<Vec<u8>>();
        let dark = |px: &[u8], was| super::dot_dark_on(px, w, h, 20, 5, 3, was);
        // light glass (issue #8: a pale wallpaper) gets the dark dot, dark glass the light one
        assert_eq!(dark(&fill(235, 235, 235, 255), false), Some(true));
        assert_eq!(dark(&fill(30, 30, 30, 255), true), Some(false));
        // premultiplied: half-transparent white still reads as white
        assert_eq!(dark(&fill(128, 128, 128, 128), false), Some(true));
        // green weighs most (BGRA): bright green is light, bright blue is not
        assert_eq!(dark(&fill(0, 220, 0, 255), false), Some(true));
        assert_eq!(dark(&fill(220, 0, 0, 255), false), Some(false));
        // mid grey near the switch point keeps whatever it was
        assert_eq!(dark(&fill(126, 126, 126, 255), true), Some(true));
        assert_eq!(dark(&fill(126, 126, 126, 255), false), Some(false));
        // nothing opaque under it: no opinion
        assert_eq!(dark(&fill(0, 0, 0, 0), false), None);
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;

    #[test]
    #[ignore = "requires an interactive Windows desktop with an extended display"]
    fn secondary_window_lands_on_its_monitor() {
        use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONULL};
        use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2); }
        let screens = crate::display::secondary();
        assert!(!screens.is_empty(), "connect a second monitor in Extend mode");
        for screen in screens {
            let hwnd = create_window();
            let mut cfg = Config::default();
            cfg.auto_hide = true;
            let mut dock = Dock::new(hwnd, cfg, screen);
            // Render while hidden (never show, register an AppBar or change user settings).
            dock.fit_window();
            dock.frame();
            let mut rect = windows::Win32::Foundation::RECT::default();
            unsafe { GetWindowRect(hwnd, &mut rect).unwrap(); }
            let actual = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
            assert_eq!(actual, screen.id);
            assert_eq!(rect.bottom, screen.rect.bottom);
            assert!(((rect.left + rect.right) - (screen.rect.left + screen.rect.right)).abs() <= 2);
            unsafe { DestroyWindow(hwnd).unwrap(); }
        }
    }
}

#[cfg(test)]
mod item_identity_tests {
    use super::{best_pinned_match, launcher_of, Item};
    use crate::shell::AppWindow;
    use windows::Win32::Foundation::HWND;

    fn item(key: &str, aumid: Option<&str>, exe: Option<&str>) -> Item {
        let mut item = Item::new(key.to_string(), key.to_string(), None, 1.0);
        item.aumid = aumid.map(str::to_string);
        item.exe = exe.map(str::to_string);
        if key.ends_with("brave-default") { item.profile_directory = Some("Default".into()); }
        if key.ends_with("brave-work") { item.profile_directory = Some("Profile 1".into()); }
        item
    }

    fn window(aumid: Option<&str>, exe: Option<&str>) -> AppWindow {
        AppWindow {
            hwnd: HWND::default(), pid: 1,
            exe: exe.map(str::to_string), aumid: aumid.map(str::to_string), window_aumid: aumid.map(str::to_string), profile_directory: None, relaunch: None, title: String::new(),
        }
    }

    #[test]
    fn window_aumid_beats_shared_process_executable() {
        let items = [
            item("pin:brave-default", Some("Brave.Default"), Some(r"C:\\Brave\\brave.exe")),
            item("pin:brave-work", Some("Brave.Work"), Some(r"C:\\Brave\\brave.exe")),
        ];
        let mut work = window(Some("Brave.Default"), Some(r"C:\\Brave\\brave.exe"));
        work.window_aumid = Some("Brave.Default".into());
        work.profile_directory = Some("Profile 1".into());
        assert_eq!(best_pinned_match(&items, &work), Some(1));
        let mut default = window(Some("Brave.Default"), Some(r"C:\\Brave\\brave.exe"));
        default.profile_directory = Some("Default".into());
        assert_eq!(best_pinned_match(&items, &default), Some(0));
    }

    #[test]
    fn shared_executable_fallback_is_unpinned_when_identity_is_ambiguous() {
        let items = [
            item("pin:brave-default", Some("Brave.Default"), Some(r"C:\\Brave\\brave.exe")),
            item("pin:brave-work", Some("Brave.Work"), Some(r"C:\\Brave\\brave.exe")),
        ];
        assert_eq!(best_pinned_match(&items, &window(None, Some(r"C:\\Brave\\brave.exe"))), None);
    }

    #[test]
    fn profile_match_requires_same_executable_and_unambiguous_profile() {
        let mut different_app = window(None, Some(r"C:\\Other\\app.exe"));
        different_app.profile_directory = Some("Profile 1".into());
        let items = [
            item("pin:brave-default", None, Some(r"C:\\Brave\\brave.exe")),
            item("pin:brave-work", None, Some(r"C:\\Brave\\brave.exe")),
        ];
        assert_eq!(best_pinned_match(&items, &different_app), None);
        let mut work = window(None, Some(r"C:\\Brave\\brave.exe"));
        work.profile_directory = Some("Profile 1".into());
        assert_eq!(best_pinned_match(&items, &work), Some(1));
    }

    #[test]
    fn launcher_fallback_still_matches_squirrel_apps() {
        assert!(launcher_of(r"C:\\App\\Update.exe", r"C:\\App\\app-1.2.3\\App.exe"));
        assert!(!launcher_of(r"C:\\App\\Update.exe", r"C:\\Other\\App.exe"));
    }
}

/// Post the wallpaper-changed broadcast to MacDock's other windows (not `me`).
fn tell_wallpaper_changed(me: HWND) {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> windows::Win32::Foundation::BOOL {
        let me = HWND(l.0 as *mut _);
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if h != me && pid == windows::Win32::System::Threading::GetCurrentProcessId() {
            let _ = PostMessageW(h, WM_SETTINGCHANGE, WPARAM(SPI_SETDESKWALLPAPER), LPARAM(0));
        }
        true.into()
    }
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(me.0 as isize));
    }
}

#[cfg(test)]
mod apps_icon_tests {
    /// The drawn Apps icon as the dock shows it: target/apps_icon.png
    #[test]
    #[ignore]
    fn apps_icon_snapshot() {
        let t = crate::tile::make(&super::apps_icon().unwrap(), 128).unwrap();
        let path = format!(r"{}\target\apps_icon.png", env!("CARGO_MANIFEST_DIR"));
        assert!(crate::gfx::save_png(&path, t.width(), t.height(), t.data()));
    }
}

#[cfg(test)]
mod run_ident_tests {
    use super::*;

    #[test]
    fn a_late_worker_identity_reaches_the_running_item_it_was_for() {
        let key = "run:macdock-late-ident-test".to_string();
        let mut old = HashMap::from([(key.clone(), Item::new(key.clone(), "Placeholder".into(), None, 0.0))]);
        let mut icons = HashMap::new();
        let mut pending = RUN_IDENT.lock().unwrap_or_else(|e| e.into_inner());
        pending.insert(key.clone(), ("Resolved name".into(), Some(Pixmap::new(2, 2).unwrap())));
        drop(pending);

        apply_run_idents(&mut old, &mut icons);

        let it = old.get(&key).unwrap();
        assert_eq!(it.name, "Resolved name");
        assert!(it.icon.is_some());
        assert_eq!(icons[&key].0, "Resolved name");
        assert!(icons[&key].1.is_some());
        assert!(RUN_IDENT.lock().unwrap().get(&key).is_none());
    }
}
