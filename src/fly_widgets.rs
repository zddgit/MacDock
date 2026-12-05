//! Edit Widgets: a window panel to add, remove, order and size the desktop widgets, give each a colour and
//! its options (a countdown's label and date, the weather's city), and set the grid's columns, scale, glass
//! and corner. Every change is saved and shown on the desktop at once (the scale when the slider is let go,
//! text when Enter is pressed or the field is left).

use crate::fly_settings::{button, button_red, slider, traffic_lights};
use crate::flyout::{white, Cmd, Content, Ui, ACCENT};
use crate::i18n::t;
use crate::widget_cfg::{self, Size, Tile, WidgetCfg, ACCENTS, GLASSES, GLASS_NAMES, KINDS, POSITIONS, SCALE};
use crate::widget_data;

const W: f32 = 660.0;
const COL_GAP: f32 = 22.0;
const TITLE_H: f32 = 22.0;
const GROUP_R: f32 = 10.0;
const INSET: f32 = 12.0;
const ROW_H: f32 = 36.0;
const MAX_TILES: usize = 24;

const ID_TILE: u32 = 1000; // + 10 * tile + part (0 row, 1..=3 size, 4 up, 5 down, 6 remove)
const ID_SWATCH: u32 = 1400;
const ID_FIELD: u32 = 1420;
const ID_ADD: u32 = 1500;
const ID_COLS: u32 = 1600; // + columns
const ID_SCALE: u32 = 1610;
const ID_GLASS: u32 = 1620;
const ID_POS: u32 = 1630;
const ID_RESET: u32 = 1700;
const ID_DONE: u32 = 1701;
const ID_NOTEPAD: u32 = 1702;
const ID_CLOSE: u32 = 110; // the traffic lights, as in Settings
const ID_MIN: u32 = 111;
const ID_ZOOM: u32 = 112;

pub struct EditWidgets {
    cfg: WidgetCfg,
    sel: Option<usize>,
    /// the field being typed in (0: label or city, 1: date) and its text so far
    edit: Option<(u8, String)>,
    /// the scale while its slider is held
    scale_drag: Option<f32>,
    /// the corner was picked here (else a drag on the desktop owns it)
    pos_changed: bool,
    confirm_reset: bool,
    /// [`widget_cfg::saves`] when `cfg` was last read or written here
    seen: u32,
}

impl EditWidgets {
    pub fn new(sel: usize) -> EditWidgets {
        let cfg = WidgetCfg::load();
        let sel = (sel < cfg.tiles.len()).then_some(sel);
        EditWidgets { cfg, sel, edit: None, scale_drag: None, pos_changed: false, confirm_reset: false, seen: widget_cfg::saves() }
    }

    /// Take the layout from disk if something else saved it since (a widget removed, resized or moved from its
    /// right-click menu while this window is open), so a change here doesn't write the old list back.
    fn sync(&mut self) {
        if self.seen == widget_cfg::saves() {
            return;
        }
        self.seen = widget_cfg::saves();
        let disk = WidgetCfg::load();
        if disk.tiles != self.cfg.tiles {
            self.edit = None;
            self.sel = self.sel.filter(|&i| i < disk.tiles.len() && self.cfg.tiles.get(i) == disk.tiles.get(i));
        }
        self.cfg = disk;
    }

    /// Save and show: the layout from this panel, the corner from disk unless it was picked here.
    fn apply(&mut self) {
        let mut disk = WidgetCfg::load();
        disk.tiles = self.cfg.tiles.clone();
        disk.columns = self.cfg.columns;
        disk.scale = self.cfg.scale;
        disk.glass = self.cfg.glass.clone();
        if std::mem::take(&mut self.pos_changed) {
            disk.position = self.cfg.position.clone();
            disk.offset = self.cfg.offset;
        } else {
            self.cfg.position = disk.position.clone();
            self.cfg.offset = disk.offset;
        }
        disk.save();
        self.seen = widget_cfg::saves();
        crate::widgets::reload();
    }

    /// Put a field's text into the tile; returns whether anything changed.
    fn commit(&mut self) -> bool {
        let (Some((f, text)), Some(i)) = (self.edit.take(), self.sel) else { return false };
        let Some(tile) = self.cfg.tiles.get_mut(i) else { return false };
        let text = text.trim().to_string();
        let slot = if f == 0 { &mut tile.text } else { &mut tile.date };
        if *slot == text {
            return false;
        }
        *slot = text;
        true
    }

    fn fields(kind: &str) -> &'static [(&'static str, &'static str)] {
        match kind {
            "countdown" => &[("Label", "Christmas"), ("Date", "MM-DD or YYYY-MM-DD")],
            "weather" => &[("City", "e.g. Jakarta")],
            _ => &[],
        }
    }

    fn header(ui: &mut Ui, x: f32, y: f32, s: &str) -> f32 {
        ui.text(x + 4.0, y, t(s), 12.0, 600, white(0x99), 0.0);
        y + 22.0
    }

    /// A row of equal segments across w; cur is the lit one.
    fn segments(ui: &mut Ui, id0: u32, x: f32, y: f32, w: f32, opts: &[&str], cur: Option<usize>) {
        let h = 26.0;
        ui.fill(x, y, w, h, 7.0, white(0x1A));
        let sw = w / opts.len() as f32;
        for (j, o) in opts.iter().enumerate() {
            let sx = x + sw * j as f32;
            let hov = ui.hit(id0 + j as u32, sx, y, sw, h);
            if cur == Some(j) {
                ui.fill(sx + 2.0, y + 2.0, sw - 4.0, h - 4.0, 5.5, white(0x5C));
            } else if hov {
                ui.fill(sx + 2.0, y + 2.0, sw - 4.0, h - 4.0, 5.5, white(0x24));
            }
            let o = t(o);
            let tw = ui.text_w(o, 12.0, 500).min(sw - 8.0);
            ui.text_mid(sx + (sw - tw) / 2.0, y + h / 2.0, o, 12.0, 500, white(if cur == Some(j) { 0xFF } else { 0xB3 }), sw - 8.0);
        }
    }

    fn field(&self, ui: &mut Ui, id: u32, x: f32, y: f32, w: f32, value: &str, hint: &str, focused: bool) {
        let h = 28.0;
        ui.hit(id, x, y, w, h);
        ui.fill(x, y, w, h, 7.0, white(if focused { 0x22 } else { 0x14 }));
        if focused {
            ui.outline(x - 1.0, y - 1.0, w + 2.0, h + 2.0, 8.0, 2.0, (ACCENT.0, ACCENT.1, ACCENT.2, 0xD0));
        }
        let tx = x + 9.0;
        if value.is_empty() {
            ui.text_mid(tx, y + h / 2.0, t(hint), 13.0, 400, white(0x55), w - 18.0);
        }
        let vw = if value.is_empty() { 0.0 } else { ui.text_mid(tx, y + h / 2.0, value, 13.0, 400, white(0xF0), w - 18.0) };
        if focused {
            let cx = (tx + vw + 1.0).min(x + w - 8.0);
            ui.line(cx, y + 7.0, cx, y + h - 7.0, 1.5, white(0xE0));
        }
    }

    fn draw_list(&mut self, ui: &mut Ui, x: f32, y: f32, w: f32) -> f32 {
        let mut y = Self::header(ui, x, y, "Widgets");
        let n = self.cfg.tiles.len();
        let h = (n.max(1) as f32) * ROW_H;
        ui.fill(x, y, w, h, GROUP_R, white(0x0F));
        if n == 0 {
            ui.text_mid(x + INSET, y + ROW_H / 2.0, t("No widgets yet. Add one below."), 13.0, 400, white(0x80), w - 2.0 * INSET);
            return y + h;
        }
        for i in 0..n {
            let tile = self.cfg.tiles[i].clone();
            let ry = y + i as f32 * ROW_H;
            let id = ID_TILE + 10 * i as u32;
            let hov = ui.hit(id, x, ry, w, ROW_H);
            if self.sel == Some(i) {
                ui.fill(x + 3.0, ry + 3.0, w - 6.0, ROW_H - 6.0, 7.0, (ACCENT.0, ACCENT.1, ACCENT.2, 0x55));
            } else if hov {
                ui.fill(x + 3.0, ry + 3.0, w - 6.0, ROW_H - 6.0, 7.0, white(0x12));
            }
            let c = tile.color();
            ui.circle(x + INSET + 5.0, ry + ROW_H / 2.0, 5.0, (c.0, c.1, c.2, 255));
            // right to left: remove, down, up, then the size chips
            let mut bx = x + w - 8.0;
            for (part, g, on) in [(6u32, '\u{E711}', true), (5, '\u{E70D}', i + 1 < n), (4, '\u{E70E}', i > 0)] {
                bx -= 24.0;
                let over = on && ui.hit(id + part, bx, ry + 6.0, 24.0, ROW_H - 12.0);
                if over {
                    ui.fill(bx + 1.0, ry + 7.0, 22.0, ROW_H - 14.0, 5.0, white(0x22));
                }
                ui.glyph(bx + 12.0, ry + ROW_H / 2.0, g, 10.0, white(if !on { 0x30 } else if part == 6 && over { 0xFF } else { 0xA8 }));
            }
            bx -= 6.0;
            for (k, sz) in Size::ALL.iter().enumerate().rev() {
                let cw = 22.0;
                bx -= cw + 2.0;
                let over = ui.hit(id + 1 + k as u32, bx, ry + 7.0, cw, ROW_H - 14.0);
                let lit = tile.size == *sz;
                ui.fill(bx, ry + 7.0, cw, ROW_H - 14.0, 5.0, if lit { white(0x5C) } else if over { white(0x26) } else { white(0x14) });
                let l = &sz.name()[..1];
                let lw = ui.text_w(l, 11.5, 600);
                ui.text_mid(bx + (cw - lw) / 2.0, ry + ROW_H / 2.0, l, 11.5, 600, white(if lit { 0xFF } else { 0xA0 }), 0.0);
            }
            let name = t(widget_cfg::kind_name(&tile.kind));
            let sub = match tile.kind.as_str() {
                "countdown" if !tile.text.trim().is_empty() => tile.text.trim().to_string(),
                "weather" if !tile.text.trim().is_empty() => tile.text.trim().to_string(),
                _ => String::new(),
            };
            let nx = x + INSET + 18.0;
            let max = bx - nx - 8.0;
            let nw = ui.text_mid(nx, ry + ROW_H / 2.0, name, 13.0, 500, white(0xEB), max);
            if !sub.is_empty() && max - nw > 30.0 {
                ui.text_mid(nx + nw + 6.0, ry + ROW_H / 2.0, &sub, 12.0, 400, white(0x80), max - nw - 6.0);
            }
            if i + 1 < n {
                ui.fill(x + INSET, ry + ROW_H - 0.5, w - 2.0 * INSET, 1.0, 0.0, white(0x14));
            }
        }
        y += h;
        y
    }

    fn draw_add(&mut self, ui: &mut Ui, x: f32, y: f32, w: f32) -> f32 {
        let y = Self::header(ui, x, y, "Add Widget");
        let full = self.cfg.tiles.len() >= MAX_TILES;
        let (mut cx, mut cy) = (x, y);
        let h = 26.0;
        for (k, (_, name, _)) in KINDS.iter().enumerate() {
            let label = format!("+  {}", t(name));
            let cw = ui.text_w(&label, 12.0, 500) + 20.0;
            if cx + cw > x + w {
                cx = x;
                cy += h + 6.0;
            }
            let over = !full && ui.hit(ID_ADD + k as u32, cx, cy, cw, h);
            ui.fill(cx, cy, cw, h, 13.0, white(if over { 0x2C } else { 0x18 }));
            ui.text_mid(cx + 10.0, cy + h / 2.0, &label, 12.0, 500, white(if full { 0x50 } else { 0xD8 }), 0.0);
            cx += cw + 6.0;
        }
        cy + h
    }

    fn draw_selected(&mut self, ui: &mut Ui, x: f32, y: f32, w: f32) -> f32 {
        let Some(i) = self.sel.filter(|&i| i < self.cfg.tiles.len()) else {
            let y = Self::header(ui, x, y, "Widget");
            ui.fill(x, y, w, 58.0, GROUP_R, white(0x0F));
            ui.text_wrap(x + INSET, y + 12.0, t("Pick a widget on the left to set its colour and options."), 12.5, 400, white(0x80), w - 2.0 * INSET);
            return y + 58.0;
        };
        let tile = self.cfg.tiles[i].clone();
        let mut y = Self::header(ui, x, y, widget_cfg::kind_name(&tile.kind));
        let fields = Self::fields(&tile.kind);
        let notes = matches!(tile.kind.as_str(), "notes" | "tasks");
        let mut h = 64.0 + fields.len() as f32 * 58.0 + if notes { 46.0 } else { 0.0 };
        if tile.kind == "countdown" {
            h += 40.0;
        }
        ui.fill(x, y, w, h, GROUP_R, white(0x0F));
        ui.text(x + INSET, y + 10.0, t("Colour"), 12.0, 500, white(0xB0), 0.0);
        let step = ((w - 2.0 * INSET) / ACCENTS.len() as f32).min(26.0);
        for (j, _) in ACCENTS.iter().enumerate() {
            let c = if j == 0 { widget_cfg::default_accent(&tile.kind) } else { ACCENTS[j] };
            let (cx, cy) = (x + INSET + step * (j as f32 + 0.5), y + 42.0);
            ui.hit(ID_SWATCH + j as u32, cx - step / 2.0, cy - 12.0, step, 24.0);
            if tile.accent as usize == j {
                ui.circle(cx, cy, 10.5, white(0xF0));
                ui.circle(cx, cy, 8.5, (0x26, 0x26, 0x2A, 255));
            }
            ui.circle(cx, cy, 7.5, (c.0, c.1, c.2, 255));
        }
        let mut fy = y + 64.0;
        for (f, (label, hint)) in fields.iter().enumerate() {
            ui.text(x + INSET, fy, t(label), 12.0, 500, white(0xB0), 0.0);
            let (focused, value) = match &self.edit {
                Some((ef, buf)) if *ef as usize == f => (true, buf.clone()),
                _ => (false, if f == 0 { tile.text.clone() } else { tile.date.clone() }),
            };
            self.field(ui, ID_FIELD + f as u32, x + INSET, fy + 20.0, w - 2.0 * INSET, &value, hint, focused);
            fy += 58.0;
        }
        if tile.kind == "countdown" {
            ui.text_wrap(x + INSET, fy - 4.0, t("No date counts down to Christmas. MM-DD comes back every year."), 11.5, 400, white(0x80), w - 2.0 * INSET);
            fy += 40.0;
        }
        if notes {
            button(ui, ID_NOTEPAD, x + INSET, fy, w - 2.0 * INSET, t("Open in Notepad"), false);
        }
        y += h;
        y
    }

    fn draw_layout(&mut self, ui: &mut Ui, x: f32, y: f32, w: f32) -> f32 {
        let y = Self::header(ui, x, y, "Layout");
        let h = 4.0 * 56.0 + 36.0;
        ui.fill(x, y, w, h, GROUP_R, white(0x0F));
        let (ix, iw) = (x + INSET, w - 2.0 * INSET);
        let mut ry = y + 8.0;
        let label = |ui: &mut Ui, ry: f32, s: &str, val: &str| {
            ui.text(ix, ry, t(s), 12.0, 500, white(0xB0), 0.0);
            if !val.is_empty() {
                let vw = ui.text_w(val, 12.0, 400);
                ui.text(ix + iw - vw, ry, val, 12.0, 400, white(0x8C), 0.0);
            }
        };
        label(ui, ry, "Columns", "");
        Self::segments(ui, ID_COLS + 1, ix, ry + 20.0, iw, &["1", "2", "3", "4"], Some(self.cfg.columns.clamp(1, 4) - 1));
        ry += 56.0;
        let sc = self.scale_drag.unwrap_or(self.cfg.scale);
        label(ui, ry, "Size", &format!("{:.0}%", sc * 100.0));
        slider(ui, ID_SCALE, ix, ry + 24.0, iw, (sc - SCALE.0) / (SCALE.1 - SCALE.0));
        ry += 56.0;
        label(ui, ry, "Glass", "");
        Self::segments(ui, ID_GLASS, ix, ry + 20.0, iw, &GLASS_NAMES, GLASSES.iter().position(|g| *g == self.cfg.glass));
        ry += 56.0;
        let cur = POSITIONS.iter().position(|p| *p == self.cfg.position);
        label(ui, ry, "Corner", if cur.is_none() { t("Moved by hand") } else { "" });
        // a 2x2 of corners, as they sit on the screen
        Self::segments(ui, ID_POS, ix, ry + 20.0, iw, &["Top Left", "Top Right"], cur.filter(|&c| c < 2));
        Self::segments(ui, ID_POS + 2, ix, ry + 52.0, iw, &["Bottom Left", "Bottom Right"], cur.filter(|&c| c >= 2).map(|c| c - 2));
        y + h
    }
}

impl Content for EditWidgets {
    fn width(&self) -> f32 {
        W
    }

    fn padding(&self) -> (f32, f32) {
        (20.0, 14.0)
    }

    fn drag_area(&self, _x: f32, y: f32) -> bool {
        y < TITLE_H + 4.0
    }

    fn redraw_on_move(&self) -> bool {
        true // the rows, chips and swatches light up under the mouse
    }

    fn draw(&mut self, ui: &mut Ui) -> f32 {
        self.sync();
        let cw = ui.w;
        let col = (cw - COL_GAP) / 2.0;
        traffic_lights(ui, TITLE_H / 2.0);
        let title = t("Edit Widgets");
        let tw = ui.text_w(title, 13.0, 600);
        ui.text_mid((cw - tw) / 2.0, TITLE_H / 2.0, title, 13.0, 600, white(0xD9), 0.0);
        let top = TITLE_H + 14.0;
        let mut ly = self.draw_list(ui, 0.0, top, col);
        ly = self.draw_add(ui, 0.0, ly + 18.0, col);
        let x = col + COL_GAP;
        let mut ry = self.draw_selected(ui, x, top, col);
        ry = self.draw_layout(ui, x, ry + 18.0, col);
        ry += 18.0;
        let bw = (col - 10.0) / 2.0;
        if self.confirm_reset {
            button_red(ui, ID_RESET, x, ry, bw, t("Click again to reset"));
        } else {
            button(ui, ID_RESET, x, ry, bw, t("Reset Widgets"), false);
        }
        button(ui, ID_DONE, x + bw + 10.0, ry, bw, t("Done"), true);
        ly.max(ry + 30.0)
    }

    fn press(&mut self, id: u32, fx: f32) {
        self.sync();
        if id == ID_SCALE {
            self.commit_and_apply();
            let v = SCALE.0 + fx.clamp(0.0, 1.0) * (SCALE.1 - SCALE.0);
            self.scale_drag = Some((v * 20.0).round() / 20.0);
        }
    }

    fn drag(&mut self, id: u32, fx: f32) {
        if id == ID_SCALE {
            let v = SCALE.0 + fx.clamp(0.0, 1.0) * (SCALE.1 - SCALE.0);
            self.scale_drag = Some((v * 20.0).round() / 20.0);
        }
    }

    fn release(&mut self, id: u32, fx: f32) {
        if id == ID_SCALE {
            self.drag(id, fx);
            if let Some(v) = self.scale_drag.take() {
                if (v - self.cfg.scale).abs() > 0.001 {
                    self.cfg.scale = v;
                    self.apply();
                }
            }
        }
    }

    fn click(&mut self, id: u32, _fx: f32) -> Cmd {
        self.sync();
        let confirming = std::mem::take(&mut self.confirm_reset);
        // a click anywhere but the field being typed in ends the typing
        let in_field = (ID_FIELD..ID_FIELD + 2).contains(&id);
        if !in_field || self.edit.as_ref().is_some_and(|e| ID_FIELD + e.0 as u32 != id) {
            if self.commit() {
                self.apply();
            }
        }
        let n = self.cfg.tiles.len();
        let changed = match id {
            ID_CLOSE | ID_DONE => return Cmd::Close,
            ID_MIN => return Cmd::Minimize,
            ID_ZOOM => return Cmd::Zoom,
            ID_RESET if !confirming => {
                self.confirm_reset = true;
                false
            }
            ID_RESET => {
                self.cfg = WidgetCfg::default();
                self.sel = None;
                self.pos_changed = true;
                true
            }
            ID_NOTEPAD => {
                match self.sel.and_then(|i| self.cfg.tiles.get(i)).map(|t| t.kind.as_str()) {
                    Some("tasks") => widget_data::edit_file(&widget_data::tasks_path(), widget_data::TASKS_HEADER),
                    Some("notes") => widget_data::edit_file(&widget_data::notes_path(), ""),
                    _ => {}
                }
                false
            }
            _ if (ID_TILE..ID_TILE + 10 * n as u32).contains(&id) => {
                let (i, part) = (((id - ID_TILE) / 10) as usize, (id - ID_TILE) % 10);
                match part {
                    0 => {
                        self.sel = if self.sel == Some(i) { None } else { Some(i) };
                        false
                    }
                    1..=3 => {
                        let sz = Size::ALL[part as usize - 1];
                        let ch = self.cfg.tiles[i].size != sz;
                        self.cfg.tiles[i].size = sz;
                        self.sel = Some(i);
                        ch
                    }
                    4 | 5 => {
                        let j = if part == 4 { i.wrapping_sub(1) } else { i + 1 };
                        if j < n {
                            self.cfg.tiles.swap(i, j);
                            self.sel = Some(j);
                            true
                        } else {
                            false
                        }
                    }
                    6 => {
                        self.cfg.tiles.remove(i);
                        self.sel = match self.sel {
                            Some(s) if s == i => None,
                            Some(s) if s > i => Some(s - 1),
                            s => s,
                        };
                        true
                    }
                    _ => false,
                }
            }
            _ if (ID_SWATCH..ID_SWATCH + ACCENTS.len() as u32).contains(&id) => match self.sel.and_then(|i| self.cfg.tiles.get_mut(i)) {
                Some(tile) => {
                    tile.accent = (id - ID_SWATCH) as u8;
                    true
                }
                None => false,
            },
            _ if in_field => {
                if self.edit.is_none() {
                    if let Some(tile) = self.sel.and_then(|i| self.cfg.tiles.get(i)) {
                        let f = (id - ID_FIELD) as u8;
                        self.edit = Some((f, if f == 0 { tile.text.clone() } else { tile.date.clone() }));
                    }
                }
                false
            }
            _ if (ID_ADD..ID_ADD + KINDS.len() as u32).contains(&id) => {
                if n < MAX_TILES {
                    self.cfg.tiles.push(Tile::new(KINDS[(id - ID_ADD) as usize].0));
                    self.sel = Some(self.cfg.tiles.len() - 1);
                    true
                } else {
                    false
                }
            }
            _ if (ID_COLS + 1..=ID_COLS + 4).contains(&id) => {
                let c = (id - ID_COLS) as usize;
                let ch = self.cfg.columns != c;
                self.cfg.columns = c;
                ch
            }
            _ if (ID_GLASS..ID_GLASS + GLASSES.len() as u32).contains(&id) => {
                let g = GLASSES[(id - ID_GLASS) as usize];
                let ch = self.cfg.glass != g;
                self.cfg.glass = g.into();
                ch
            }
            _ if (ID_POS..ID_POS + POSITIONS.len() as u32).contains(&id) => {
                self.cfg.position = POSITIONS[(id - ID_POS) as usize].into();
                self.cfg.offset = None;
                self.pos_changed = true;
                true
            }
            _ => false,
        };
        if changed {
            self.apply();
        }
        Cmd::None
    }

    fn char(&mut self, c: char) -> Cmd {
        let Some((f, buf)) = self.edit.as_mut() else { return Cmd::None };
        let max = if *f == 0 { 60 } else { 10 };
        match c {
            '\r' => self.commit_and_apply(),
            '\t' => {
                // to the next field of this tile, if it has one
                let next = (*f + 1) as usize;
                self.commit_and_apply();
                let tile = self.sel.and_then(|i| self.cfg.tiles.get(i));
                if let Some(tile) = tile.filter(|t| next < Self::fields(&t.kind).len()) {
                    self.edit = Some((next as u8, if next == 0 { tile.text.clone() } else { tile.date.clone() }));
                }
            }
            '\u{8}' => {
                buf.pop();
            }
            c if !c.is_control() && buf.chars().count() < max => buf.push(c),
            _ => {}
        }
        Cmd::None
    }

    fn escape(&mut self) -> Cmd {
        if self.edit.take().is_some() {
            return Cmd::None; // Esc in a field drops the typing, a second one closes
        }
        Cmd::Close
    }

    fn closing(&mut self) {
        self.commit_and_apply();
    }
}

impl EditWidgets {
    fn commit_and_apply(&mut self) {
        if self.commit() {
            self.apply();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore]
    fn edit_widgets_snapshot_zh() {
        crate::i18n::set("zh");
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let mut e = EditWidgets::new(0);
        e.cfg = WidgetCfg::default();
        e.cfg.tiles.push(Tile { kind: "countdown".into(), size: Size::Wide, accent: 1, text: "圣诞节".into(), date: String::new() });
        e.cfg.tiles.push(Tile::new("weather"));
        e.sel = Some(4);
        e.edit = Some((1, "12-2".into()));
        let (w, h, px) = crate::flyout::snapshot(&mut e, 1.5);
        assert!(crate::gfx::save_png("target/edit_widgets_zh.png", w, h, &px));
        crate::i18n::set("en");
    }

    #[test]
    #[ignore]
    fn edit_widgets_snapshot() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let mut e = EditWidgets::new(0);
        e.cfg = WidgetCfg::default();
        e.cfg.tiles.push(Tile { kind: "countdown".into(), size: Size::Wide, accent: 1, text: "Christmas".into(), date: String::new() });
        e.cfg.tiles.push(Tile::new("weather"));
        e.sel = Some(4);
        e.edit = Some((1, "12-2".into()));
        let (w, h, px) = crate::flyout::snapshot(&mut e, 1.5);
        assert!(crate::gfx::save_png("target/edit_widgets.png", w, h, &px));
    }
}
