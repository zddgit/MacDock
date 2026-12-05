//! The ^ extra: the notification area icons in a grid. `tray.rs` keeps the snapshot warm on its own thread, so
//! opening this panel only clones what it already has. Nothing here waits on Explorer, a process lookup or an
//! icon decode.

use std::time::Instant;

use crate::flyout::{white, Cmd, Content, Spot, Ui};
use crate::tray;

const CELL: f32 = 44.0;
const ID_ICON: u32 = 100;

/// Windows' own tray icons (volume, network, battery) are owned by explorer.exe; their native flyout is anchored
/// to the real taskbar and does not work while MacDock keeps that taskbar hidden. Classify them by their
/// (localized) accessible name instead: the volume and battery icons both show a percentage, the battery adds a
/// battery word.
fn sys_icon(ic: &tray::Icon) -> Option<Cmd> {
    if !ic.system {
        return None;
    }
    let t = ic.name.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if has(&["电池", "电量", "battery", "剩余", "charging", "plugged", "已接通"]) {
        return Some(Cmd::OpenBattery);
    }
    if has(&["internet", "网络", "以太网", "wifi", "wi-fi", "ethernet", "未连接", "no network"]) {
        return Some(Cmd::OpenWifi);
    }
    if t.contains('%') || has(&["volume", "speaker", "音量", "扬声器", "耳机", "headphone"]) {
        return Some(Cmd::OpenControlCenter); // volume / speakers / headphones
    }
    None
}

pub struct TrayFly {
    opened: Instant,
    /// record ids per drawn cell, so a click finds its icon even if the list changed since
    shown: Vec<u64>,
    hot: Option<u32>,
}

impl TrayFly {
    pub fn new() -> TrayFly {
        TrayFly { opened: Instant::now(), shown: Vec::new(), hot: None }
    }

    fn icon(&self, id: u32) -> Option<tray::Icon> {
        let key = *self.shown.get(id.wrapping_sub(ID_ICON) as usize)?;
        tray::icons().iter().find(|i| i.id == key).cloned()
    }
}

impl Content for TrayFly {
    fn width(&self) -> f32 {
        5.0 * CELL + 2.0 * 14.0 + 2.0 * 13.0 + 4.0
    }

    fn opened(&mut self, hwnd: isize) {
        tray::start(hwnd);
    }

    fn closing(&mut self) {
        tray::stop();
    }

    fn period_ms(&self) -> u32 {
        // repaint while "Loading…" can still turn into "Nothing running"
        500
    }

    fn draw(&mut self, ui: &mut Ui) -> f32 {
        let w = ui.w;
        let icons = tray::icons();
        let visible: Vec<&tray::Icon> = icons.iter().collect();
        let n = visible.len();
        // header: the hovered icon's name, else the title; count on the right
        let hot_tip = self
            .hot
            .and_then(|id| visible.get(id.wrapping_sub(ID_ICON) as usize))
            .map(|i| i.name.lines().next().map(str::trim).filter(|t| !t.is_empty()).unwrap_or(&i.name).to_string())
            .filter(|t| !t.is_empty());
        if n > 0 {
            let cw = ui.text_w(&n.to_string(), 11.5, 400);
            ui.text_mid(w - 2.0 - cw, 9.0, &n.to_string(), 11.5, 400, white(0x80), cw + 2.0);
        }
        let title = hot_tip.unwrap_or_else(|| crate::i18n::t("Background apps").into());
        ui.text_mid(2.0, 9.0, &title, 13.0, 600, white(0xF2), w - 34.0);
        let mut y = 22.0;
        if n == 0 {
            let msg = if self.opened.elapsed().as_secs_f32() < 1.4 {
                crate::i18n::t("Loading…")
            } else {
                crate::i18n::t("Nothing running in the background.")
            };
            y += 6.0;
            let lh = ui.text_wrap(4.0, y, msg, 12.0, 400, white(0x80), w - 8.0);
            return y + lh + 2.0;
        }
        let ch = CELL - 6.0;
        let mut shown = Vec::with_capacity(n);
        for (i, ic) in visible.iter().enumerate() {
            let (cx, cy) = ((i % 5) as f32 * CELL, y + (i / 5) as f32 * ch);
            let id = ID_ICON + i as u32;
            if ui.hit(id, cx, cy, CELL, ch) {
                ui.fill(cx, cy, CELL, ch, 9.0, white(0x24));
            }
            ui.image(&ic.image, cx + (CELL - 20.0) / 2.0, cy + (ch - 20.0) / 2.0, 20.0, 20.0);
            shown.push(ic.id);
        }
        y += n.div_ceil(5) as f32 * ch;
        self.shown = shown;
        y
    }

    fn placed(&mut self, spots: &[Spot], origin: (i32, i32), dpi: f32) {
        // Windows 10's host answers Shell_NotifyIconGetRect with these cells, so app menus anchor under the icon.
        for s in spots.iter().filter(|s| s.id >= ID_ICON) {
            if let Some(&key) = self.shown.get((s.id - ID_ICON) as usize) {
                let (l, t) = (origin.0 + (s.x * dpi) as i32, origin.1 + (s.y * dpi) as i32);
                tray::place(key, windows::Win32::Foundation::RECT {
                    left: l,
                    top: t,
                    right: l + (s.w * dpi) as i32,
                    bottom: t + (s.h * dpi) as i32,
                });
            }
        }
    }

    fn hover(&mut self, id: Option<u32>) {
        self.hot = id.filter(|&i| i >= ID_ICON);
    }

    fn click(&mut self, id: u32, _fx: f32) -> Cmd {
        if id < ID_ICON {
            return Cmd::None;
        }
        let Some(ic) = self.icon(id) else {
            crate::genie::log(&format!("tray click: cell {id} no longer has an icon"));
            return Cmd::Close;
        };
        crate::genie::log(&format!("tray click: id={} name='{}' system={}", ic.id, ic.name, ic.system));
        if let Some(cmd) = sys_icon(&ic) {
            return cmd;
        }
        if ic.system {
            return Cmd::Close; // another Explorer icon: MacDock has no panel for it
        }
        // Invoke while the panel is still the foreground window. Closing it first returned focus to the
        // desktop, and the app Explorer then opened stayed behind (or never came to the front). The app's own
        // window deactivates this panel, which closes it the same way a click outside does.
        tray::invoke(ic.id, false);
        Cmd::None
    }

    fn right_click(&mut self, id: u32) -> Cmd {
        // the app's menu takes the foreground, which closes us anyway
        if let Some(ic) = self.icon(id) {
            if !ic.system {
                // ShowContextMenu on the live UIA element: one menu, positioned at the pointer, no synthetic
                // button pair that made apps open their menu twice and keep the mouse captured.
                tray::invoke(ic.id, true);
            }
        }
        Cmd::None
    }
}
