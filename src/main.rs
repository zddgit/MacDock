//! MacDock in Rust: dock (and, as the port goes on, menu bar and genie) on plain Win32. Every window's
//! procedure only queues events; the App below handles them and runs one frame loop paced by DwmFlush
//! that sleeps in GetMessage once nothing moves.

#![windows_subsystem = "windows"]
// the json! in config.rs writes out the whole config object: one more key than the default limit allows
#![recursion_limit = "256"]

mod backdrop;
mod badges;
mod config;
mod display;
mod dock;
mod dock_snow;
mod dropfiles;
mod fan;
mod ai_usage;
mod apps;
mod spotlight;
mod claude_oauth;
mod fly_ai;
mod fly_battery;
mod fly_cal;
mod fly_cc;
mod fly_settings;
mod fly_tray;
mod launchpad;
mod fly_wifi;
mod flyout;
mod genie;
mod i18n;
mod genie_gpu;
mod gfx;
mod menu;
mod menubar;
mod picker;
mod power;
mod shell;
mod snow;
mod switcher;
mod sysctl;
mod taskbar;
mod tile;
mod tray;
mod update;
mod widget_cfg;
mod widget_data;
mod widgets;
mod fly_widgets;
mod hang;
mod winkey;
mod wireless;

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::*;

use config::Config;
use dock::{Act, Dock, DockEv};

pub enum Ev {
    Dock(HWND, DockEv),
    Genie(genie::GenieEv),
    Bar(menubar::BarEv),
    /// the flyout window it came from (a closing one still sends a deactivate)
    Fly(isize, flyout::FlyEv),
    Foreground(isize),
    MinimizeStart(isize),
    Settings(fly_settings::Change),
    /// Alt+Space
    Spotlight,
}

thread_local! {
    static EVENTS: RefCell<Vec<Ev>> = const { RefCell::new(Vec::new()) };
}

/// Which kind of event, for hang.log: 1 Dock .. 9 Spotlight.
fn ev_kind(e: &Ev) -> u32 {
    match e {
        Ev::Dock(..) => 1,
        Ev::Genie(_) => 2,
        Ev::Bar(_) => 3,
        Ev::Fly(..) => 4,
        Ev::Foreground(_) => 5,
        Ev::MinimizeStart(_) => 6,
        Ev::Settings(_) => 8,
        Ev::Spotlight => 9,
    }
}

pub fn push(e: Ev) {
    EVENTS.with(|q| q.borrow_mut().push(e));
}

/// Our windows must never take focus from the user's app; a menu may have lifted the flag.
pub fn ensure_no_activate(h: HWND) {
    unsafe {
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        if ex & WS_EX_NOACTIVATE.0 as isize == 0 {
            SetWindowLongPtrW(h, GWL_EXSTYLE, ex | WS_EX_NOACTIVATE.0 as isize);
        }
    }
}

const EVENT_SYSTEM_FOREGROUND: u32 = 3;
const EVENT_SYSTEM_MINIMIZESTART: u32 = 0x16;
const WINEVENT_SKIPOWNPROCESS: u32 = 2;

unsafe extern "system" fn on_win_event(_: HWINEVENTHOOK, ev: u32, h: HWND, obj: i32, _: i32, _: u32, _: u32) {
    if obj != 0 || h.0.is_null() {
        return;
    }
    match ev {
        EVENT_SYSTEM_FOREGROUND => push(Ev::Foreground(h.0 as isize)),
        EVENT_SYSTEM_MINIMIZESTART => push(Ev::MinimizeStart(h.0 as isize)),
        _ => {}
    }
}

struct App {
    dock: Dock,
    secondary: Vec<Dock>,
    genie: Option<genie::Genie>,
    bar: Option<menubar::MenuBar>,
    fly: Option<flyout::Flyout>,
    /// the Settings window, which lives beside the drop-down flyouts
    win: Option<flyout::Flyout>,
    /// the window in win is Edit Widgets, not Settings
    win_widgets: bool,
    /// Windows 10: the tray chevron has Explorer's own hidden-icons pane open
    native_tray: bool,
    fullscreen: bool,
    /// the full-screen window found at the last look (see fullscreen_window)
    fs_window: Option<isize>,
    /// the menu bar is out of the way for a full-screen app (it stays up over one with MenuBarFullscreen)
    bar_away: bool,
    explorer_pid: Option<u32>,
    /// menu bar, widgets, Alt+Tab, Claude login as this process started them (changing them needs a restart)
    started: [bool; 4],
}

impl App {
    fn awake(&self) -> bool {
        self.dock.awake
            || self.secondary.iter().any(|d| d.awake)
            || self.genie.as_ref().is_some_and(|g| g.busy())
            || self.fly.as_ref().is_some_and(|f| f.animating())
            || self.win.as_ref().is_some_and(|f| f.animating())
    }

    /// The dock icon a window belongs to, in screen pixels.
    fn icon_for(&mut self, h: HWND, source: Option<HWND>) -> (genie::R, genie::Pour) {
        use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
        let mon = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) };
        let dock = self.secondary.iter_mut().find(|d| source.map_or(d.display.id == mon, |src| d.hwnd == src)).unwrap_or(&mut self.dock);
        let pour = dock.pour();
        let (x, y, w, hh) = dock.icon_rect_for(h);
        let d = dock.dpi;
        (genie::R { x: x * d, y: y * d, w: w * d, h: hh * d }, pour)
    }

    /// Show desktop (Win+D, the three-finger swipe down) lifts the desktop window into the topmost band,
    /// above topmost windows that were lower in it: dock, menu bar and widgets vanish and only the wallpaper
    /// is left. Put ours back on top of it while the desktop is up, and the widgets back down after.
    fn keep_over_desktop(&mut self, fg: HWND) {
        let up = is_desktop(fg) && desktop_raised();
        unsafe {
            if up {
                let f = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
                for d in std::iter::once(&self.dock).chain(&self.secondary) {
                    let _ = SetWindowPos(d.hwnd, HWND_TOPMOST, 0, 0, 0, 0, f);
                }
                if let Some(b) = self.bar.as_ref() {
                    let _ = SetWindowPos(b.hwnd, HWND_TOPMOST, 0, 0, 0, 0, f);
                }
            }
        }
        widgets::set_raised(up);
    }

    /// Returns false to quit.
    fn act(&mut self, a: Act, source: HWND) -> bool {
        match a {
            Act::Quit => return false,
            Act::OpenSettings => self.open_settings(),
            Act::OpenLaunchpad => self.open_launchpad(),
            Act::Fullscreen => self.update_fullscreen(),
            Act::Minimize { fg, wins } => {
                let (icon, pour) = self.icon_for(fg, Some(source));
                match self.genie.as_mut() {
                    Some(g) => g.minimize_from_dock(fg, wins, icon, pour),
                    None => genie::minimize_all(&wins),
                }
            }
            Act::Restore { front, minimized } => {
                let (icon, pour) = self.icon_for(front, Some(source));
                match self.genie.as_mut() {
                    Some(g) => g.restore(front, minimized, icon, pour),
                    None => genie::restore_async(front, minimized),
                }
            }
        }
        true
    }

    fn update_fullscreen(&mut self) {
        let found = fullscreen_window(self.fs_window.map(|h| HWND(h as *mut _)));
        self.fs_window = found.map(|(h, _)| h.0 as isize);
        let full_rect = found.map(|(_, r)| r);
        // each dock steps aside for a full-screen app on its own screen (and can be brought up over it from
        // that screen's bottom edge: Dock::set_fullscreen)
        for d in &mut self.secondary {
            d.set_fullscreen(full_rect == Some(d.display.rect));
        }
        let on = full_rect == Some(self.dock.display.rect);
        self.dock.set_fullscreen(on);
        if on != self.fullscreen {
            self.fullscreen = on;
            if let Some(g) = self.genie.as_mut() {
                g.pause(on); // game mode: nothing of ours in the input path
            }
            snow::pause(on);
            widgets::pause(on);
            if !on {
                taskbar::keep_hidden(); // Explorer re-shows it as the fullscreen app leaves
            }
        }
        // The menu bar stays up over a full-screen window (MenuBarFullscreen): a browser in F11 or a video then
        // plays under it. Only a game in exclusive full screen still sends it away: nothing can be drawn over
        // that, and a window shown there can throw the game out of the mode. Looked at every time, not only when
        // full screen starts: a game can switch to exclusive after its window is already up.
        let bar_away = on && (!self.dock.cfg.menu_bar_fullscreen || shell::exclusive_fullscreen());
        if bar_away != self.bar_away {
            self.bar_away = bar_away;
            ai_usage::set_paused(bar_away); // its numbers are only shown in the bar
            if let Some(b) = self.bar.as_mut() {
                b.set_hidden(bar_away);
            }
        }
        if let Some(b) = self.bar.as_mut() {
            b.set_over_app(on && !bar_away);
            if on && !bar_away {
                // a full-screen window can be topmost itself (a player kept on top): the bar goes above it
                unsafe {
                    let _ = SetWindowPos(b.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
            }
        }
        // the same refresh asks whether a maximized window sits under the bar (its solid mode, if on)
        if let Some(b) = self.bar.as_mut() {
            b.poll_covered();
        }
    }

    fn close_flyout(&mut self) {
        if self.native_tray {
            self.native_tray = false;
            tray::close_hidden_icons();
        }
        if let Some(mut f) = self.fly.take() {
            f.close();
        }
        if let Some(b) = self.bar.as_mut() {
            b.set_open_extra(None);
        }
    }

    /// Open a menu bar extra under the item ending at `right_px`, or close it if it is the one open.
    fn toggle_flyout(&mut self, kind: menubar::Extra, right_px: i32) {
        if kind == menubar::Extra::Tray && !crate::gfx::windows_11() {
            self.toggle_native_tray(right_px);
            return;
        }
        let same = self.fly.as_ref().is_some_and(|f| f.kind == kind);
        self.close_flyout();
        if same {
            return;
        }
        let content: Box<dyn flyout::Content> = match kind {
            menubar::Extra::Battery => Box::new(fly_battery::BatteryFly::new()),
            menubar::Extra::Wifi => Box::new(fly_wifi::WifiFly::new()),
            menubar::Extra::ControlCenter => Box::new(fly_cc::ControlCenter::new()),
            menubar::Extra::Tray => Box::new(fly_tray::TrayFly::new()),
            menubar::Extra::Ai => Box::new(fly_ai::AiFly::new()),
            menubar::Extra::Calendar => Box::new(fly_cal::CalFly::new()),
            menubar::Extra::Settings => return self.open_settings(),
            menubar::Extra::Launchpad => self.all_apps(),
            menubar::Extra::Spotlight => Box::new(spotlight::Spotlight::new(!self.dock.config().reduce_motion)),
        };
        let Some(b) = self.bar.as_mut() else { return };
        b.set_open_extra(Some(kind));
        let top = b.bottom_px() + if kind.centred() { (40.0 * b.dpi()) as i32 } else { 0 };
        self.fly = Some(flyout::Flyout::open(kind, content, right_px, top, b.dpi()));
    }

    /// Windows 10 has a native hidden-icons pane. Its chevron button opens the real notification-area
    /// overflow even while Explorer's taskbar is hidden, so use that instead of our tray-host flyout.
    fn toggle_native_tray(&mut self, right_px: i32) {
        if tray::hidden_icons_open() {
            self.close_flyout();
            tray::close_hidden_icons(); // the pane may have been opened outside our chevron
            return;
        }
        self.close_flyout();
        let centre = self.bar.as_ref()
            .and_then(|b| b.extra_span(menubar::Extra::Tray))
            .map_or(right_px - 20, |(l, r)| (l + r) / 2);
        let top = self.bar.as_ref().map_or(30, |b| b.bottom_px());
        if tray::open_hidden_icons(centre, top) {
            self.native_tray = true;
            if let Some(b) = self.bar.as_mut() {
                b.set_open_extra(Some(menubar::Extra::Tray));
            }
        }
    }

    /// The Settings panel, centred near the top of the screen. It stays up until closed with Esc or a click
    /// outside, so the dock can be watched while sliders move.
    fn open_settings(&mut self) {
        if let Some(w) = self.win.as_mut().filter(|_| !self.win_widgets) {
            return w.raise();
        }
        if let Some(mut w) = self.win.take() {
            w.close();
        }
        self.win_widgets = false;
        self.close_flyout();
        let mut s = fly_settings::Settings::new(self.dock.config());
        s.set_started(self.started);
        let (top, dpi) = match self.bar.as_ref() {
            Some(b) => (b.bottom_px() + (40.0 * b.dpi()) as i32, b.dpi()),
            None => ((80.0 * self.dock.dpi) as i32, self.dock.dpi),
        };
        self.win = Some(flyout::Flyout::open(menubar::Extra::Settings, Box::new(s), 0, top, dpi));
    }

    /// Edit Widgets, in the window slot Settings uses (one of the two at a time).
    fn open_widget_editor(&mut self, sel: usize) {
        if let Some(w) = self.win.as_mut().filter(|_| self.win_widgets) {
            return w.raise();
        }
        if let Some(mut w) = self.win.take() {
            w.close();
        }
        self.close_flyout();
        let (top, dpi) = match self.bar.as_ref() {
            Some(b) => (b.bottom_px() + (40.0 * b.dpi()) as i32, b.dpi()),
            None => ((80.0 * self.dock.dpi) as i32, self.dock.dpi),
        };
        let content = Box::new(fly_widgets::EditWidgets::new(sel));
        self.win = Some(flyout::Flyout::open(menubar::Extra::Settings, content, 0, top, dpi));
        self.win_widgets = true;
    }

    /// Spotlight from Alt+Space or the menu bar's magnifier (works without the menu bar too).
    fn open_spotlight(&mut self) {
        if self.bar.is_some() {
            return self.toggle_flyout(menubar::Extra::Spotlight, 0);
        }
        // the same key again closes it, as with the menu bar (a Windows key pressed by mistake is one more tap)
        let open = self.fly.as_ref().is_some_and(|f| f.kind == menubar::Extra::Spotlight);
        self.close_flyout();
        if open {
            return;
        }
        let content = Box::new(spotlight::Spotlight::new(!self.dock.config().reduce_motion));
        self.fly = Some(flyout::Flyout::open(menubar::Extra::Spotlight, content, 0, (80.0 * self.dock.dpi) as i32, self.dock.dpi));
    }

    /// Launchpad from the dock's menu (works without the menu bar too).
    fn open_launchpad(&mut self) {
        if self.bar.is_some() {
            return self.toggle_flyout(menubar::Extra::Launchpad, 0);
        }
        self.close_flyout();
        let dpi = self.dock.dpi;
        let content = self.all_apps();
        self.fly = Some(flyout::Flyout::open(menubar::Extra::Launchpad, content, 0, (80.0 * dpi) as i32, dpi));
    }

    /// Every app, in the style picked in Settings: the Apps window (macOS 26) or the full-screen Launchpad.
    fn all_apps(&self) -> Box<dyn flyout::Content> {
        let c = self.dock.config();
        if c.launchpad_style == "classic" {
            Box::new(launchpad::Launchpad::new(!c.reduce_motion))
        } else {
            Box::new(apps::Apps::new(!c.reduce_motion))
        }
    }

    fn on_settings(&mut self, ch: fly_settings::Change) -> bool {
        use fly_settings::{Change, Key};
        let old = self.dock.config().clone();
        let mut done = true;
        match ch {
            Change::Open => {
                self.open_settings();
                return true;
            }
            Change::EditWidgets(sel) => {
                self.open_widget_editor(sel);
                return true;
            }
            Change::Restart => {
                restart();
                return false;
            }
            Change::OpenConfig => {
                shell::launch(&config::path());
                return true;
            }
            Change::ResetAnimations => {
                self.dock.update_config(fly_settings::reset_animations);
            }
            Change::ResetAll => {
                // one change at a time, so each gets the same follow-up as when it is set by hand
                for (k, v) in fly_settings::defaults_differing(self.dock.config()) {
                    self.on_settings(Change::Set(k, v, true));
                }
                return true;
            }
            Change::Set(k, v, d) => {
                done = d;
                let mut changed = false;
                self.dock.update_config(|c| changed = fly_settings::apply(c, k, v));
                if !changed && !done {
                    return true;
                }
                let c = self.dock.config().clone();
                match k {
                    Key::WinSpotlight => winkey::set(c.win_spotlight),
                    Key::SpotlightHotkey => set_spotlight_hotkey(c.spotlight_hotkey),
                    Key::AltBacktick => switcher::set_backtick(c.alt_backtick),
                    Key::MenuBarFullscreen => self.update_fullscreen(),
                    Key::Genie => {
                        if c.genie && self.genie.is_none() {
                            let mut g = genie::Genie::new();
                            g.start();
                            self.genie = Some(g);
                        } else if !c.genie {
                            if let Some(mut g) = self.genie.take() {
                                g.stop();
                            }
                        }
                    }
                    Key::InterfaceFont => {
                        gfx::set_interface_font(&c.interface_font);
                        if let Some(b) = self.bar.as_mut() { b.redraw(); }
                    }
                    Key::Language => {
                        i18n::set(&c.language);
                        if let Some(w) = &self.win {
                            let title = shell::wide(i18n::t("MacDock Settings"));
                            unsafe { let _ = SetWindowTextW(w.hwnd, windows::core::PCWSTR(title.as_ptr())); }
                        }
                        if let Some(b) = self.bar.as_mut() {
                            b.redraw();
                        }
                    }
                    Key::HideTaskbar => {
                        if c.hide_taskbar {
                            taskbar::hide();
                        } else {
                            taskbar::restore(false);
                        }
                    }
                    Key::MenuBarSolid => {
                        if let Some(b) = self.bar.as_mut() { b.set_solid_option(c.menu_bar_solid); }
                    }
                    Key::ReduceMotion => {
                        if let Some(b) = self.bar.as_mut() { b.set_reduce_motion(c.reduce_motion); }
                    }
                    Key::BatteryPct | Key::AiUsage | Key::TrayIcons => {
                        let (o, on) = match k {
                            Key::BatteryPct => (menubar::BarOpt::BatteryPercent, c.battery_percent),
                            Key::AiUsage => (menubar::BarOpt::AiUsage, c.ai_usage),
                            _ => (menubar::BarOpt::TrayIcons, c.tray_icons),
                        };
                        if let Some(b) = self.bar.as_mut() {
                            b.set_option(o, on);
                        }
                        if k == Key::AiUsage && on && c.menu_bar {
                            ai_usage::start(c.claude_limit_5h, c.claude_usage_oauth, || {});
                        }
                    }
                    _ => {}
                }
            }
        }
        self.dock.settings_changed(&old, done);
        if old.secondary_docks != self.dock.cfg.secondary_docks || old.dock_position != self.dock.cfg.dock_position {
            self.reconcile_displays();
        }
        self.sync_config(self.dock.hwnd, done);
        self.apply_genie_timing();
        snow::set(self.dock.cfg.snowing());
        true
    }

    fn reconcile_displays(&mut self) {
        // a side dock is one strip, on the monitor at that edge of the desktop. A bottom dock stays on
        // the primary, and SecondaryDocks adds the others.
        let edge = config::DockEdge::parse(&self.dock.cfg.dock_position);
        self.dock.place_on(display::dock_monitor(edge));
        let wanted = if edge.vertical() || !self.dock.cfg.secondary_docks { Vec::new() } else { display::secondary() };
        self.secondary.retain_mut(|dock| {
            if let Some(d) = wanted.iter().find(|d| d.id == dock.display.id) {
                if *d != dock.display { dock.display = *d; dock.apply_display(); }
                true
            } else {
                destroy_dock(dock);
                false
            }
        });
        for d in wanted {
            if self.secondary.iter().any(|dock| dock.display.id == d.id) { continue; }
            let hwnd = dock::create_window();
            dropfiles::register(hwnd);
            let mut dock = Dock::new(hwnd, self.dock.cfg.clone(), d);
            dock.start();
            self.secondary.push(dock);
        }
    }

    // Propagate a saved change before another screen handles input and saves its copy.
    fn sync_config(&mut self, source: HWND, relayout: bool) {
        let cfg = if source == self.dock.hwnd {
            if !std::mem::take(&mut self.dock.config_dirty) || self.secondary.is_empty() { return; }
            self.dock.cfg.clone()
        } else {
            let Some(d) = self.secondary.iter_mut().find(|d| d.hwnd == source) else { return };
            if !std::mem::take(&mut d.config_dirty) { return; }
            self.dock.mirror_config(&d.cfg, relayout);
            self.dock.cfg.clone()
        };
        for d in &mut self.secondary { if d.hwnd != source { d.mirror_config(&cfg, relayout); } }
    }

    fn apply_genie_timing(&mut self) {
        let c = self.dock.config();
        flyout::set_motion(!c.reduce_motion);
        let secs = (c.genie_secs(false), c.genie_secs(true));
        if let Some(g) = self.genie.as_mut() {
            g.secs = secs;
        }
    }

    fn handle(&mut self, e: Ev) -> bool {
        match e {
            Ev::Dock(source, de) => {
                let primary = source == self.dock.hwnd;
                if !primary && matches!(de, DockEv::DisplayChanged) {
                    // A DPI change can be delivered only to the window on the affected monitor.
                    self.dock.handle(DockEv::DisplayChanged);
                    return true;
                }
                if primary && matches!(de, DockEv::DisplaySettled) { self.reconcile_displays(); }
                if primary && matches!(de, DockEv::Backdrop(true)) {
                    for d in &mut self.secondary { d.handle(DockEv::Backdrop(true)); }
                }
                if primary && matches!(de, DockEv::Refresh) {
                    if let Some(pid) = taskbar::explorer_pid() {
                        if self.explorer_pid != Some(pid) {
                            self.explorer_pid = Some(pid);
                            if let Some(b) = self.bar.as_mut() {
                                b.shell_restarted();
                            }
                            self.dock.shell_restarted();
                            for d in &mut self.secondary { d.shell_restarted(); }
                        }
                        if let Some(b) = self.bar.as_mut() {
                            b.ensure_reservation();
                        }
                        self.dock.ensure_reservation();
                        for d in &mut self.secondary { d.ensure_reservation(); }
                    }
                    // Explorer's ABN_FULLSCREENAPP is unreliable with its taskbar hidden: ask on every refresh
                    self.update_fullscreen();
                    // the Christmas theme turns itself on and off with December
                    snow::set(self.dock.config().snowing());
                }
                let action = if primary { self.dock.handle(de) } else {
                    let Some(d) = self.secondary.iter_mut().find(|d| d.hwnd == source) else { return true };
                    d.handle(de)
                };
                self.sync_config(source, true);
                if let Some(a) = action { return self.act(a, source); }
            }
            Ev::Foreground(h) => {
                let fg = HWND(h as *mut _);
                // Explorer's own hidden-icons pane is our tray flyout on Windows 10. It lives in the
                // shell process, so unlike our flyout its foreground event reaches us; ignore it while
                // the pane is up or the menu bar would switch to "File Explorer" underneath it.
                if self.native_tray
                    && tray::hidden_icons_open()
                    && (tray::is_hidden_icons_window(fg) || shell::window_pid(fg) == self.explorer_pid.unwrap_or(0))
                {
                    return true;
                }
                // another window came to the front: a full-screen app arrived or was left. The refresh timer
                // asks too, but only every 3 s while the dock is away
                self.update_fullscreen();
                for d in &mut self.secondary { d.on_foreground(fg); }
                self.keep_over_desktop(fg);
                self.dock.on_foreground(fg);
                if let Some(b) = self.bar.as_mut() {
                    b.on_foreground(fg);
                }
                if self.native_tray
                    && (!tray::hidden_icons_open() || shell::window_pid(fg) != self.explorer_pid.unwrap_or(0))
                {
                    self.native_tray = false;
                    if let Some(b) = self.bar.as_mut() {
                        b.set_open_extra(None);
                    }
                }
            }
            Ev::MinimizeStart(h) => {
                if self.genie.is_some() {
                    let (icon, pour) = self.icon_for(HWND(h as *mut _), None);
                    self.genie.as_mut().unwrap().on_minimize_start(HWND(h as *mut _), icon, pour);
                }
            }
            Ev::Bar(be) => {
                let Some(b) = self.bar.as_mut() else { return true };
                b.auto_hide_dock = self.dock.auto_hide();
                match b.handle(be) {
                    Some(menubar::BarAct::Quit) => return false,
                    Some(menubar::BarAct::Restart) => {
                        restart();
                        return false;
                    }
                    Some(menubar::BarAct::ToggleAutoHide) => {
                        let on = !self.dock.auto_hide();
                        self.dock.set_auto_hide(on);
                    }
                    Some(menubar::BarAct::Fullscreen) => self.update_fullscreen(),
                    Some(menubar::BarAct::Option(o, on)) => {
                        let c = self.dock.update_config(|c| match o {
                            menubar::BarOpt::BatteryPercent => c.battery_percent = on,
                            menubar::BarOpt::AiUsage => c.ai_usage = on,
                            menubar::BarOpt::TrayIcons => c.tray_icons = on,
                        });
                        if o == menubar::BarOpt::AiUsage && on {
                            ai_usage::start(c.claude_limit_5h, c.claude_usage_oauth, || {});
                        }
                    }
                    Some(menubar::BarAct::Flyout(kind, _, r)) => self.toggle_flyout(kind, r),
                    Some(menubar::BarAct::OpenSettings) => self.open_settings(),
                    None => {}
                }
            }
            Ev::Fly(h, fe) if self.win.as_ref().is_some_and(|w| w.hwnd.0 as isize == h) => {
                // the Settings window: only its red light (or Esc) ends it
                if let Some(cmd) = self.win.as_mut().and_then(|w| w.handle(fe)) {
                    if matches!(cmd, flyout::Cmd::Close) {
                        if let Some(mut w) = self.win.take() {
                            w.close();
                        }
                    }
                }
            }
            Ev::Fly(h, fe) => {
                if let Some(cmd) = self.fly.as_mut().filter(|f| f.hwnd.0 as isize == h).and_then(|f| f.handle(fe)) {
                    self.close_flyout();
                    match cmd {
                        flyout::Cmd::Launch(t) => shell::launch(&t),
                        flyout::Cmd::Pin(t) => self.dock.pin(&t),
                        flyout::Cmd::Copy(s) => {
                            shell::copy_text(&s);
                        }
                        flyout::Cmd::Settings => self.open_settings(),
                        flyout::Cmd::OpenWifi => {
                            if let Some((_, r)) = self.bar.as_ref().and_then(|b| b.extra_span(menubar::Extra::Wifi)) {
                                self.toggle_flyout(menubar::Extra::Wifi, r);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ev::Settings(ch) => return self.on_settings(ch),
            Ev::Spotlight => self.open_spotlight(),
            Ev::Genie(ge) => {
                if let Some(g) = self.genie.as_mut() {
                    g.handle(ge);
                }
            }
        }
        self.sync_config(self.dock.hwnd, true);
        true
    }
}

fn destroy_dock(d: &mut Dock) {
    d.shutdown();
    dropfiles::unregister(d.hwnd);
    unsafe { let _ = DestroyWindow(d.hwnd); }
}

#[cfg(test)]
mod monitor_tests {
    use super::*;

    #[test]
    #[ignore = "requires an interactive Windows desktop with an extended display"]
    fn secondary_toggle_preserves_primary_and_does_not_quit() {
        let displays = display::secondary();
        assert!(!displays.is_empty(), "connect an extended display");
        unsafe { let _ = windows::Win32::System::Ole::OleInitialize(None); }
        let hwnd = dock::create_window();
        let mut cfg = Config::default();
        cfg.auto_hide = true; // do not reserve work area or alter the running shell in this test
        cfg.hide_taskbar = false;
        cfg.badges = false;
        let mut app = App { dock: Dock::new(hwnd, cfg, display::Display::primary()), secondary: Vec::new(),
            genie: None, bar: None, fly: None, win: None, win_widgets: false, native_tray: false, fullscreen: false, fs_window: None, bar_away: false, explorer_pid: None, started: [false; 4] };
        app.reconcile_displays();
        assert_eq!(app.secondary.len(), displays.len());
        let first = app.secondary[0].hwnd;
        app.reconcile_displays();
        assert_eq!(app.secondary[0].hwnd, first);
        app.dock.cfg.secondary_docks = false;
        app.reconcile_displays();
        assert!(app.secondary.is_empty());
        unsafe {
            assert!(!IsWindow(first).as_bool());
            assert!(IsWindow(hwnd).as_bool());
            assert!(!PeekMessageW(&mut MSG::default(), HWND::default(), WM_QUIT, WM_QUIT, PM_NOREMOVE).as_bool());
            DestroyWindow(hwnd).unwrap();
            windows::Win32::System::Ole::OleUninitialize();
        }
    }
}

/// Start a fresh copy that waits for this one to quit (the caller then returns false to end the loop).
fn restart() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe).arg("--restart").spawn();
    }
}

/// Below medium integrity (a Low Mandatory Label on the exe or its folder carries over to the process).
fn low_integrity() -> bool {
    use windows::Win32::Security::{GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel, TOKEN_MANDATORY_LABEL, TOKEN_QUERY};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut tok = windows::Win32::Foundation::HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
            return false;
        }
        let mut buf = [0u8; 128];
        let mut n = 0u32;
        let ok = GetTokenInformation(tok, TokenIntegrityLevel, Some(buf.as_mut_ptr() as *mut _), buf.len() as u32, &mut n).is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(tok);
        if !ok {
            return false;
        }
        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let count = *GetSidSubAuthorityCount(label.Label.Sid) as u32;
        *GetSidSubAuthority(label.Label.Sid, count - 1) < 0x2000
    }
}

fn class_of(h: HWND) -> String {
    let mut cls = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut cls) } as usize;
    String::from_utf16_lossy(&cls[..n])
}

/// The desktop (and Show Desktop) window: no app is in front.
pub(crate) fn is_desktop(h: HWND) -> bool {
    matches!(class_of(h).as_str(), "Progman" | "WorkerW")
}

/// The desktop sits above every app window (show desktop is on), not at the bottom as usual. The first
/// visible, uncloaked, non-topmost window from the top tells: the desktop itself, or an app.
fn desktop_raised() -> bool {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    unsafe {
        let me = std::process::id();
        let mut h = GetTopWindow(None).unwrap_or_default();
        while !h.0.is_null() {
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
            if IsWindowVisible(h).as_bool() && cloaked == 0 && shell::window_pid(h) != me {
                if is_desktop(h) {
                    return true;
                }
                if ex & WS_EX_TOPMOST.0 as isize == 0 && ex & WS_EX_TOOLWINDOW.0 as isize == 0 {
                    return false;
                }
            }
            h = GetWindow(h, GW_HWNDNEXT).unwrap_or_default();
        }
        false
    }
}

/// The full-screen window in front, with its rect. `last` is the one found the time before: while a window of
/// ours is in front (a dock menu takes the focus while it is open, Settings) or none is (between two windows), it
/// still counts for as long as it is there and full screen. Otherwise right-clicking the dock while it is up over
/// a full-screen app would end game mode under it, and menu bar and widgets would flash up over the app.
fn fullscreen_window(last: Option<HWND>) -> Option<(HWND, RECT)> {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || shell::window_pid(fg) == std::process::id() {
            let h = last.filter(|&h| IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool())?;
            let mut cloaked = 0u32;
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
            if cloaked != 0 {
                return None; // on another virtual desktop now
            }
            return fullscreen_rect(h).map(|r| (h, r));
        }
        fullscreen_rect(fg).map(|r| (fg, r))
    }
}

/// The window's rect if it is a full-screen app window: no title bar, and not a screenshot overlay or the shell.
/// The caller compares the rect with a monitor's.
fn fullscreen_rect(fg: HWND) -> Option<RECT> {
    unsafe {
        // screenshot / screen tool overlays cover the screen for a moment; hiding for them made dock and bar
        // blink away on every Win+Shift+S. Tool windows (no taskbar button) are never a game either.
        if GetWindowLongPtrW(fg, GWL_EXSTYLE) & WS_EX_TOOLWINDOW.0 as isize != 0 {
            return None;
        }
        const OVERLAYS: [&str; 9] = [
            "ScreenClippingHost.exe", "SnippingTool.exe", "ScreenSketch.exe", "ShareX.exe", "Lightshot.exe",
            "Greenshot.exe", "PowerToys.ScreenRuler.exe", "PowerToys.PowerOCR.exe", "PowerToys.ColorPickerUI.exe",
        ];
        if shell::exe_name(shell::window_pid(fg)).is_some_and(|n| OVERLAYS.iter().any(|o| shell::eq_ic(o, &n))) {
            return None;
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(fg, &mut cls) as usize;
        let cls = String::from_utf16_lossy(&cls[..n]);
        if ["Progman", "WorkerW", "Shell_TrayWnd"].contains(&cls.as_str()) {
            return None;
        }
        // anything with a title bar is not fullscreen, even when it covers the whole screen because no AppBar
        // space is reserved; a fullscreen app sits exactly on the monitor without one. Not IsZoomed: Chrome and
        // Edge keep WS_MAXIMIZE when a maximized window goes fullscreen (F11, YouTube), only the caption goes.
        if GetWindowLongPtrW(fg, GWL_STYLE) & WS_CAPTION.0 as isize == WS_CAPTION.0 as isize {
            return None;
        }
        let mut r = RECT::default();
        if GetWindowRect(fg, &mut r).is_err() {
            return None;
        }
        Some(r)
    }
}

/// Alt+Space opens Spotlight (macOS has Cmd+Space; Win+Space is taken by the keyboard layouts). A hotkey belongs to the
/// thread that registers it, so this runs on the main thread (at start and on each change), whose queue gets WM_HOTKEY.
/// Another app may already hold Alt+Space (Flow Launcher does): then the registration just fails and Spotlight is still on the menu bar.
fn set_spotlight_hotkey(on: bool) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_NOREPEAT, VK_SPACE};
    unsafe {
        if on {
            let _ = RegisterHotKey(HWND::default(), 1, MOD_ALT | MOD_NOREPEAT, VK_SPACE.0 as u32);
        } else {
            let _ = UnregisterHotKey(HWND::default(), 1);
        }
    }
}

// On Windows 10 DwmFlush waits for a compositor that is not pacing this layered overlay: during a genie it
// took a few refresh periods per frame. The genie is time-based, so pace its frames by the monitor clock instead.
#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(uperiod: u32) -> u32;
}

fn refresh_period() -> Duration {
    use windows::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC, VREFRESH};
    unsafe {
        let dc = GetDC(HWND::default());
        let hz = GetDeviceCaps(dc, VREFRESH);
        let _ = ReleaseDC(HWND::default(), dc);
        if hz >= 30 { Duration::from_secs_f64(1.0 / hz as f64) } else { Duration::from_millis(16) }
    }
}

fn pace_genie_win10() {
    use std::cell::Cell;
    thread_local! {
        static NEXT: Cell<Option<Instant>> = const { Cell::new(None) };
    }
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| { unsafe { let _ = timeBeginPeriod(1); } });
    let period = refresh_period();
    let now = Instant::now();
    let target = NEXT.with(|n| {
        let t = match n.get() {
            Some(p) => p + period,
            None => now,
        };
        let t = if t + period < now { now + period } else { t };
        n.set(Some(t));
        t
    });
    if target > now {
        let wait = target - now;
        if wait > Duration::from_millis(2) {
            std::thread::sleep(wait - Duration::from_micros(800));
        }
        while Instant::now() < target {
            std::hint::spin_loop();
        }
    }
}

fn main() {
    if std::env::args().any(|a| a == "--restore") {
        // escape hatch if the dock was killed while the taskbar was hidden
        taskbar::restore(true);
        genie::restore_system_animation();
        return;
    }
    // no console in a windows-subsystem exe: keep the last panic where it can be read
    std::panic::set_hook(Box::new(|info| {
        let _ = std::fs::create_dir_all(config::dir());
        let bt = std::backtrace::Backtrace::force_capture();
        let _ = std::fs::write(format!("{}\\panic.log", config::dir()), format!("{info}\n{bt}"));
        taskbar::restore(true);
        genie::restore_system_animation();
    }));
    // one dock at a time; the C# build uses the same name, so the two never run together
    // after "Restart MacDock" the old process may still be shutting down: wait for it a few seconds
    let tries = if std::env::args().any(|a| a == "--restart") { 200 } else { 1 }; // up to 20 s
    // Owning the mutex is what counts, not its name existing: a copy stuck on its way out (one thread caught in a
    // driver, 25 Nov 2026) still holds the name open after the thread that owned it is gone, and that is
    // WAIT_ABANDONED here, free to take, where testing the name alone kept every new copy out until a reboot.
    let mut _single = None;
    for i in 0..tries {
        if let Ok(m) = unsafe { CreateMutexW(None, false, w!("MacDock.Singleton")) } {
            use windows::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0};
            let w = unsafe { windows::Win32::System::Threading::WaitForSingleObject(m, 0) };
            if w == WAIT_OBJECT_0 || w == WAIT_ABANDONED {
                _single = Some(Ok::<_, windows::core::Error>(m));
                break;
            }
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(m);
            }
        }
        if i + 1 < tries {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    if _single.is_none() {
        return;
    }
    menubar::heal_login();
    let cfg = Config::load();
    i18n::set(&cfg.language);
    gfx::set_interface_font(&cfg.interface_font);
    if low_integrity() {
        // Explorer refuses AppBars from a low-integrity process and %APPDATA% is read-only to it: this happens
        // when the exe sits in a folder with a Low Mandatory Label (e.g. a sandboxed build folder)
        unsafe {
            MessageBoxW(
                None,
                windows::core::PCWSTR(shell::wide(i18n::t("MacDock is running at low integrity, so it cannot reserve screen space or save settings.

Copy macdock.exe to a normal folder (for example %LOCALAPPDATA%\\Programs\\MacDock) and start it from there.")).as_ptr()),
                w!("MacDock"),
                MB_OK | MB_ICONWARNING,
            );
        }
    }
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = windows::Win32::System::Ole::OleInitialize(None); // drag and drop onto the dock
    }
    if cfg.hide_taskbar {
        taskbar::hide();
    }
    let hwnd = dock::create_window();
    dropfiles::register(hwnd);
    let genie = cfg.genie.then(genie::Genie::new);
    let bar = cfg.menu_bar.then(|| {
        let mut b = menubar::MenuBar::new(menubar::create_window(), cfg.tray_icons, cfg.ai_usage, cfg.battery_percent);
        b.set_solid_option(cfg.menu_bar_solid);
        b.set_reduce_motion(cfg.reduce_motion);
        b
    });
    if cfg.menu_bar && cfg.ai_usage {
        ai_usage::start(cfg.claude_limit_5h, cfg.claude_usage_oauth, || {});
    }
    let want_widgets = cfg.desktop_widgets;
    let want_switcher = cfg.app_switcher;
    let started = [cfg.menu_bar, want_widgets, want_switcher, cfg.claude_usage_oauth];
    let mut app = App { dock: Dock::new(hwnd, cfg, display::Display::primary()), secondary: Vec::new(), genie, bar, fly: None, win: None, win_widgets: false, native_tray: false, fullscreen: false, fs_window: None, bar_away: false, explorer_pid: taskbar::explorer_pid(), started };
    app.apply_genie_timing();
    if app.dock.config().launchpad_style == "classic" {
        flyout::warm_backdrop(); // only the full-screen Launchpad draws over it (~8 MB at 1080p)
    }
    if let Some(b) = app.bar.as_mut() {
        b.start(); // reserve the top strip before the dock measures the work area
    }
    app.dock.start();
    app.reconcile_displays();
    if want_widgets {
        widgets::start(); // after the bar and dock reserved their strips, so the work area is final
    }
    if want_switcher {
        switcher::set_backtick(app.dock.config().alt_backtick);
        switcher::start();
        fan::start();
    }
    picker::start();
    winkey::set(app.dock.config().win_spotlight);
    snow::set(app.dock.config().snowing());
    update::cleanup();
    if app.dock.config().update_check {
        update::start(); // the menu's "Check for Updates" still works when this is off
    }
    hang::watch(hwnd);
    if std::env::args().any(|a| a == "--settings") {
        app.open_settings();
    }
    if let Some(g) = app.genie.as_mut() {
        g.start();
    }
    let hooks: Vec<HWINEVENTHOOK> = [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZESTART]
        .iter()
        .map(|&e| unsafe { SetWinEventHook(e, e, None, Some(on_win_event), 0, 0, WINEVENT_SKIPOWNPROCESS) })
        .collect();

    unsafe {
        set_spotlight_hotkey(app.dock.config().spotlight_hotkey);
        let mut msg = MSG::default();
        'run: loop {
            if !app.awake() {
                // asleep: block until something happens
                hang::mark(hang::IDLE, 0, 0);
                if !GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    break;
                }
                if msg.message == WM_HOTKEY {
                    push(Ev::Spotlight);
                }
                hang::mark(hang::DISPATCH, msg.message, msg.hwnd.0 as isize);
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'run;
                }
                if msg.message == WM_HOTKEY {
                    push(Ev::Spotlight);
                }
                hang::mark(hang::DISPATCH, msg.message, msg.hwnd.0 as isize);
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            loop {
                let events: Vec<Ev> = EVENTS.with(|q| q.borrow_mut().drain(..).collect());
                if events.is_empty() {
                    break;
                }
                for e in events {
                    hang::mark(hang::EVENT, ev_kind(&e), 0);
                    if !app.handle(e) {
                        break 'run;
                    }
                }
            }
            if app.awake() {
                let t0 = std::time::Instant::now();
                hang::mark(hang::FRAME, 0, 0);
                // The CPU genie needs the frame budget on Win10; the dock catches up after it lands.
                let genie_busy = app.genie.as_ref().is_some_and(|g| g.busy());
                if app.dock.awake && !(genie_busy && !crate::gfx::windows_11()) {
                    app.dock.frame();
                }
                for d in &mut app.secondary { if d.awake { d.frame(); } }
                // an opening or moving flyout steps with the screen too
                for f in [app.fly.as_mut(), app.win.as_mut()].into_iter().flatten() {
                    if f.animating() {
                        f.anim_tick();
                    }
                }
                let t1 = std::time::Instant::now();
                hang::mark(hang::GENIE, 0, 0);
                if let Some(g) = app.genie.as_mut() {
                    g.frame();
                }
                let t2 = std::time::Instant::now();
                hang::mark(hang::FLUSH, 0, 0);
                let mut pending_msg = MSG::default();
                let pending = PeekMessageW(&mut pending_msg, HWND::default(), 0, 0, PM_NOREMOVE).as_bool();
                if genie_busy && !crate::gfx::windows_11() {
                    pace_genie_win10();
                } else if !pending {
                    if crate::gfx::windows_11() {
                        let _ = DwmFlush(); // pace to the compositor, one frame per refresh
                    } else {
                        // DwmFlush cannot be interrupted. A minimize-button click that arrives during it
                        // reached the genie only after the window had already minimized (a visible flash).
                        // On Windows 10 wait for a refresh or for queued input, whichever comes first.
                        let ms = (refresh_period().as_secs_f64() * 1e3).round().max(1.0) as u32;
                        let _ = MsgWaitForMultipleObjectsEx(None, ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                    }
                }
                genie::loop_times((t1 - t0).as_secs_f64() * 1e3, t2.elapsed().as_secs_f64() * 1e3);
            }
        }
        for h in hooks {
            let _ = UnhookWinEvent(h);
        }
        if let Some(g) = app.genie.as_mut() {
            g.stop();
        }
        if let Some(b) = app.bar.as_mut() {
            b.shutdown();
        }
        for d in &mut app.secondary { destroy_dock(d); }
        app.dock.shutdown();
        dropfiles::unregister(hwnd);
        taskbar::restore(false);
        let _ = DestroyWindow(hwnd);
    }
    // Our own clean-up is done (taskbar back, AppBars removed, config saved as it changed), so end here without the
    // DLL detach a return from main runs. On 25 Nov 2026 a quit for an update left this thread spinning at 100% of
    // a core in user mode after main returned, unkillable ("no running instance of the task") and holding the
    // mutex, so neither the update nor any later start could run until a reboot. ExitProcess kills the other
    // threads before DLL_PROCESS_DETACH, and a graphics driver's detach waiting on one of them is the usual way
    // that happens. Release the mutex first so a restart waiting on it starts at once.
    if let Some(Ok(m)) = _single {
        unsafe {
            let _ = windows::Win32::System::Threading::ReleaseMutex(m);
            let _ = windows::Win32::Foundation::CloseHandle(m);
        }
    }
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        let _ = TerminateProcess(GetCurrentProcess(), 0);
    }
}
