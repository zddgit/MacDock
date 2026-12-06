# MacDock — agent instructions

macOS-style dock + menu bar for **Windows 10 and 11**, written from scratch in Rust on plain Win32
(`windows` crate 0.58, tiny-skia, GDI text, DirectComposition/D3D11 for the genie and live glass).
No Explorer patching, no external runtime. Single exe, `#![windows_subsystem = "windows"]`.

## Commands

- Build: `cargo build` (dev) / `cargo build --release` (LTO, `panic = "abort"`, stripped).
  Releases use the GNU toolchain: `rustup default stable-x86_64-pc-windows-gnu`.
  `build.rs` embeds the manifest + VERSIONINFO itself on GNU targets (no windres needed).
- Tests: `cargo test` (~53 fast tests). Snapshot tests are `#[ignore]`; run one at a time, e.g.
  `cargo test widgets_snapshot_zh -- --ignored`. They write PNGs to `target/` (`SNAP_DIR` overrides
  for some). A few need an interactive desktop or network and stay ignored.
- Lint: `cargo clippy` (pre-existing warnings exist; don't "fix" unrelated ones).
- **Do not run the app to test changes without asking**: it hides the Windows taskbar, registers
  AppBars and takes a singleton mutex (`MacDock.Singleton`). While it runs,
  `target/release/macdock.exe` is locked and `cargo build --release` fails with os error 5 —
  build to another `--target-dir` or copy the existing exe instead.

## Layout (src/)

- `main.rs` — event loop/orchestrator; `dock.rs` — dock window, items, badges, drag/drop;
  `menubar.rs` — menu bar, menus, clock, update dialogs; `taskbar.rs` — taskbar hide + AppBar guards.
- `flyout.rs` — immediate-mode `Ui` (text/measure/hit spots) shared by all `fly_*.rs` panels
  (settings, Wi-Fi, battery, control center, AI usage, calendar, tray, widgets editor).
- `launchpad.rs` / `apps.rs` / `spotlight.rs` / `switcher.rs` — app surfaces.
- `widgets.rs` + `widget_cfg.rs` + `widget_data.rs` — desktop widgets (workers post `WM_WIDGET_DATA`).
- `genie.rs` / `genie_gpu.rs` — minimize animation; `backdrop.rs` — live window capture for glass;
  `gfx.rs` — GDI text rendering with per-thread caches, D3D helpers; `i18n.rs` — languages.
- `config.rs` — JSON config at `%APPDATA%\MacDock\config.json` (logs `genie.log`, `hang.log`,
  `fan.log` live beside it). `update.rs` — GitHub release updater. `hang.rs` — UI-thread watchdog.
- `docs/2026-12-04-handle-leak.md` — read before touching AppBar/genie input/backdrop code.

## Rules that matter for edits

### i18n (English / Indonesian / Simplified Chinese)
- Source strings stay **English**; every shown string goes through `crate::i18n::t()` /
  `fill()` / `fill2()` / `fill3()`. Menu entries are translated automatically in `menu::Entry::item`.
- New UI text: add the English key to the `id()` and `zh()` tables in `src/i18n.rs`. Missing keys
  fall back to English. Language setting: `"auto" | "en" | "id" | "zh"` (auto follows Windows UI language).
- Dates/clocks/durations: use the helpers in `i18n.rs` (`month_year`, `day_month`, `full_date`,
  `clock`, `limit_label`), not ad-hoc `format!` with English month names.
- Wrapping: `Ui::text_wrap` uses `i18n::wrap_lines` (character-level breaks for CJK). Keep
  `fly_settings::note_h` in sync with it. Language is a process-wide atomic — never write parallel
  tests that call `i18n::set`.

### Windows 10 compatibility / handle leaks (see the docs report)
- No global hooks: the genie watches the minimize button with **raw input** (`RIDEV_INPUTSINK`),
  never `WH_MOUSE_LL` (leaked kernel Section/ALPC pairs per mouse event).
- Never re-register the AppBar on `ABN_POSCHANGED` (leaks handles per taskbar auto-hide tick);
  re-reserve only on display/DPI change, shell restart, or explicit `ensure_reservation`.
- Live glass needs borderless capture: gate on `genie::borderless_capture()` (build ≥ 20348).
  On Win10 the dock frosts the wallpaper instead; don't install capture hooks/D3D there.
- Icons: always `gfx::icon_face()` (probes Segoe Fluent Icons, falls back to Segoe MDL2 Assets on
  Win10). Never reference `gfx::ICONS` directly from UI code. Text face is `gfx::UI`.

### General
- Match surrounding style: dense single-line statements, `//!`/`///` comments explaining *why*,
  English commit subjects in imperative mood ("Stop the kernel handle leak…").
- UI panels return their drawn height from `Content::draw`; heights are dynamic — never hardcode
  panel sizes for localized text.
- `taskbar::appbar_message` validates the receiver is Explorer's (or our tray host) before calling
  `SHAppBarMessage`; keep that guard.

## Repo / release facts

- `origin` = `https://github.com/zddgit/MacDock.git` (your fork — this is the push target),
  working branch **master**. `upstream` = `https://github.com/GodrezJr2/MacDock.git` (the fork
  source to sync from); `src/update.rs` `REPO` points at its releases. GitHub still reports
  zddgit/MacDock's parent as `gadgetcue/MacDock` (old project home) — that badge is server-side
  and cannot be repointed from local git.
- `dist/macdock.exe` is a **committed release binary**; don't regenerate/commit it casually.
- Releases: GitHub release assets must include **both** `macdock.exe` and `macdock.exe.sha256`
  (the updater verifies the checksum). Current release: `v0.6.2`. CI: `.github/workflows/release.yml`
  (`cargo build --release --locked`); helper scripts in `tools/`.
- `.gitignore` covers `target/`, `testenv/`, `.claude/`, `NOTES.md`. `.zcode/` is untracked tooling —
  never commit it. Pre-existing unrelated working-tree changes: commit only what the task touched.