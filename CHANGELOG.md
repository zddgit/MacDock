# Changelog

All notable changes to MacDock are listed here, newest first. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and versions follow [Semantic Versioning](https://semver.org/).
Each release on GitHub uses its section from this file as its notes.

## [Unreleased]

### Fixed
- Windows: apps that draw their own title bar now get the genie minimize animation too. Their minimize button answers WM_NCHITTEST as client area, so the check for the system minimize button never took a snapshot; MacDock now treats a click in the top-right caption corner as a possible minimize and keeps that snapshot for the event.
- Windows: custom title bar apps no longer flash their bare minimize frame before the genie. The prepared snapshot is now shown as soon as the window turns iconic instead of waiting for the asynchronous minimize event.
- Windows: clicking a dock icon for an app that hid its main window in the notification area (for example SodaMusic still playing after its close button was clicked) now opens that hidden window again. The dock had treated the app as not running and launched it a second time, which a single-instance app ignores; showing the window directly left an Electron renderer frozen, so those apps are now restored through their tray menu's open command.

## [0.8.9] - 2026-12-20

### Fixed
- Running apps whose name and icon are resolved on the background worker now receive the result on the next refresh. The worker result used to be consumed only while a running item was first created, so the placeholder kept no icon and left a blank tile in the dock.

## [0.8.8] - 2026-12-20

### Changed
- Windows 10: the menu bar chevron now opens Windows' own hidden-icons pane (the same pane Muelle uses) and puts it under the chevron. It is the classic notification area that already has every tray icon, so MacDock no longer re-registers them and the icon-swapping and click stutter of the hosted tray flyout are gone. Windows 11 keeps the existing tray flyout.

## [0.8.7] - 2026-12-20

### Fixed
- Clicking a tray icon no longer stutters the cursor. Closing the tray flyout broadcast the taskbar-created message to 189 windows and repainted the menu bar before the click finished (~20 ms in the click handler), and a full screenshot was grabbed 300 ms after every foreground change and again every 6 s (40-100 ms each). The broadcast and repaint now happen after the click, and windows are only captured while a minimize button is held or right before the dock minimizes them.
- The rest of the tray-click stall: the menu bar resolved the foreground app's name and the dock resolved a newly running app's name and icon on the UI thread, and the shell's AppsFolder display-name bind plus icon extraction take tens of milliseconds (up to ~56 ms for the bar and ~60 ms for the dock). Both now show a cheap provisional name/icon at once and resolve the real ones on a worker thread, posting a refresh to swap them in, so the cursor never waits on the shell.

## [0.8.6] - 2026-12-19

### Fixed
- Tray icons no longer turn into another program's icon. The scaled-icon cache keyed images by their memory address and a sparse sample of pixels; at 32x32 the sample was only the transparent left column, so a reused image buffer hit the previous program's cached icon. The cache now hashes every pixel.

## [0.8.5] - 2026-12-19

### Changed
- Auto-hide follows the foreground window: the dock stays out while the desktop (or Show Desktop) is in front and slides away when an app comes forward. The screen edge still peeks it out over an app.

### Fixed
- Auto-hide: minimizing windows no longer peeks the dock out while another app is in front, so minimizing apps one after another no longer makes it show, hide and show again before the desktop brings it back.
- Windows 10: menu bar and flyout icons (search, apps, Wi-Fi, the tray chevron) draw again. When Segoe Fluent Icons is missing, MacDock falls back to Segoe MDL2 Assets instead of letting GDI substitute a text font.
- Windows 10: live window capture is no longer started (it has no borderless capture there) and the wallpaper is read directly instead of through PrintWindow, which could block the UI thread for seconds and hang the desktop. The dock and widget glass stay on the wallpaper frost.
- A flyout that is deactivated while the click that opened it is still finishing no longer disappears at once; it stays while the pointer is on it or on the menu bar that opened it.
- Windows 10: the genie minimize/restore animation is smooth again. There its GPU overlay stalled in Present and DwmFlush waited 20-30 ms per frame; the genie now uses the CPU raster path, is paced by the monitor refresh, and the dock skips its own frame work while the genie is running.
- Windows 10: a quick click on a window's minimize button no longer shows the normal window for a frame before the genie starts. The UI loop waits for a refresh or queued input instead of an uninterruptible DwmFlush, the snapshot is reused while the window has not moved and copied with BitBlt, and a release that lands while the snapshot is still being taken is held until the preview is on screen.
- Restoring a maximized window from the dock keeps it maximized instead of putting it back into its normal window placement.

## [0.8.4] - 2026-12-17

### Added
- Settings → Dock → "Dock position screen" (`DockPosition`, default `"bottom"`): Left, Bottom or Right.
  A side dock stacks its icons vertically and magnifies them toward the middle of the screen. The menu bar stays on top.
  Auto-hide and full-screen reveal slide off that edge. The genie, window fan, and previews open inward.
  Beside a side dock the window fan's cards stand upright, so their titles read normally, and the Previews row stays
  open while the pointer moves over to it.
  The wireless-battery tile stays a wide chip on the bottom dock and becomes one square icon on a side dock.
  A left dock is only on the leftmost monitor, and a right dock only on the rightmost. A bottom dock still appears on every monitor when "Bottom dock on every monitor" is on.

## [0.8.3] - 2026-12-17

### Added
- Spring loading: hold dragged files over a running app's icon in the dock for a moment and its window comes up (out of the dock if minimized), so they can be dropped into it, as the Windows taskbar does (#34).
- Settings → Animations → "Keep bouncing until a waiting app is opened" (`BounceUntilOpened` in config.json, off by default): an app asking for attention, such as a chat with a new message, keeps bouncing in the dock until you open it, instead of five times (#32).

### Fixed
- Settings minimized with its yellow light no longer stays on screen as a picture that takes no clicks (it looked frozen); it now goes away and comes back working (#33).
- The window fan shows a picture for a window wider than 2560 px (maximized on a 4K screen, or stretched over two) instead of a grey card with only the app's icon (#36).
- With "Solid menu bar when a window is maximized" on, the bar stays solid while a small window, a dialog or the Start menu is in front of the maximized app, instead of turning clear until it closes (#37).

## [0.8.2] - 2026-12-15

### Added
- Control Center shows an Energy Saver tile on laptops, lit while Windows has it on (#26). Clicking it opens
  Settings → Energy saver: Windows has no supported call to switch it from code, so the tile does not toggle it.
- Settings → "Alt+Space opens Spotlight" (`SpotlightHotkey`, on as before): turn it off to give Alt+Space to Flow Launcher and
  similar launchers, which clash with it (#28). Turning it back on takes effect at once, without a restart.
- Alt+` (the key under Esc) switches between the windows of the app in front while the Mac-style Alt+Tab is on, Alt+Shift+`
  going back (`AltBacktick`, on by default; Settings → "Alt+` switches between an app's windows"). Minimized windows are
  skipped unless all of them are minimized.

### Fixed
- On a network that needs a web sign-in (hotel or campus Wi-Fi), the Wi-Fi flyout now shows "Sign in to this network" under the joined network, which opens the sign-in page and closes the flyout (#27).

## [0.8.1] - 2026-12-15

Window picker, new windows from the dock and the full-screen options, from @sayfsaleem in #14.

### Added
- The dock can come up over full-screen apps (`FullscreenReveal`, off by default: Settings → Dock → "Show dock
  over full-screen apps"). With it on and a browser in F11, a full-screen video or a borderless game in front,
  resting the pointer on the bottom edge of that screen for a quarter of a second slides the dock up over it, and
  it slides away again once the pointer has left it (after the usual hide delay). The app keeps the focus, the
  menu bar stays away, and the dock's window is only on screen while it is up. It does not come up over exclusive
  full screen (a Direct3D game that owns the display: nothing can be drawn there), while a mouse button is held (a
  drag that ends on the edge), or while the app has hidden or confined the pointer. With it off, a full-screen
  window in front hides the dock as before.
- A window picker, as an option next to the fan of cards (Settings → Dock → "Windows on hover", `WindowPreview`
  = `"picker"`; the fan stays the default): resting on an app with two or more windows shows them in a row above
  its icon, in the dock's dark glass. Each has its title and a live picture drawn by Windows itself (a video keeps
  playing in it; a minimized window shows the picture taken when it went into the dock). A click brings that
  window up, out of the icon with the genie if it was minimized; the × that shows on the one under the pointer, or
  a middle click, closes just that window and the row closes up, the picker staying open for the next one while
  the pointer rests where it was. Windows keep their place in the row from one look to the next.
- New windows from the dock: a middle click or Shift+click on a running app, or New Window in its menu, opens
  another window. Browsers and editors get their own switch for it (`--new-window`, in the same browser profile),
  an app that names a relaunch command is started with that, and everything else (Explorer, packaged apps) is
  started again. An app that only ever has one window just comes to the front.
- An app's menu has Show All Windows (those on screen come forward, minimized ones come out of the icon),
  Minimize All and Close All Windows when it has two or more. Close All Windows asks first when the app has three
  or more windows.
- Settings → Dock → "Click cycles through an app's windows" (`ClickCycles`, off by default): with it on,
  clicking the icon of the app in front goes to its next window when it has several, round and round, instead of
  minimizing them all (Minimize All is in the menu). An app with one window minimizes on a click either way.
- Settings → Dock → "A dot for each window" (`WindowDots`, off by default): a running dot per window, up to three,
  which move apart as a window opens.
- The menu bar can stay visible, on top, while a full-screen app is in front (a browser in F11, a full-screen
  video), instead of going away with the dock: Settings → Menu Bar → "Menu bar over full-screen apps"
  (`MenuBarFullscreen`, off by default). There it is drawn on a dark strip of its own with white content:
  straight on the app, as it sits on the wallpaper, its text would be black on a dark video one moment and white
  on a bright page the next. A game in exclusive full screen still sends it away.
- A folder can be pinned to the dock (its path in `Pinned`): it shows its folder icon, and a click opens it.

### Changed
- Leaving a full-screen app for another window brings dock and menu bar back at once (it took up to 3 seconds),
  and opening the dock's menu or Settings while a full-screen app is behind them no longer counts as leaving it.

## [0.8.0] - 2026-12-12

### Added
- Control Center pages: clicking the text of a tile opens its page inside the panel (back with the chevron or Esc),
  instead of Windows Settings.
  - Power Mode: Efficiency, Balanced and Performance with a check, and a note while Energy Saver holds the mode.
  - Sound: volume and the list of output devices; a click makes one the default (speakers, headphones, a monitor).
  - Display: the built-in screen's brightness and a slider for each external monitor that supports DDC/CI, plus
    Dark Mode. On a desktop PC the Display tile now appears too and dims the external monitors.
  - Bluetooth: an on/off switch and your paired devices, connected ones first, with battery level when known.
- Settings → Dock → "Distance from the screen edge" (0 to 24 px, `DockGap` in config.json), so the dock can sit on
  the bottom edge (#16). It stays at 6 px by default.
- Settings → Menu Bar → "Solid menu bar when a window is maximized" (`MenuBarSolidWhenMaximized`), off by default (#23).
- Alt+Tab can show one entry per window instead of one per app (`SwitcherPerWindow`), off by default (#15).

### Fixed
- MacDock could crash when the screen resolution changed, for example when leaving a full-screen game.

## [0.7.2] - 2026-12-12

### Changed
- Settings is now a sidebar with one page at a time (Dock, Appearance, Menu Bar, Desktop, Animation, General), like
  System Settings on the Mac, instead of four groups on one long page. Rows that do nothing in the current setup are
  hidden: tint colour and strength while the tint is off, the menu bar's options while the menu bar is off, and so on.
- Tint colour is a row of colour dots, and the last one opens the Windows colour picker, so the tint can be any colour.

### Fixed
- A colour tint showed red and blue swapped on the dock (blue looked orange).

## [0.7.1] - 2026-12-12

### Added
- Settings → Dock → "Glass tint" lays a colour over the dock's glass: None (clear, the default), Auto (dark in
  Windows dark mode, light otherwise), Dark, Light, or a colour (blue, purple, pink, orange, green), with a
  "Tint strength" slider. In config.json: `DockTint`, `DockTintColor` (a name or any `#RRGGBB`) and
  `DockTintStrength` (0 to 1).
- Simplified Chinese interface (thanks to vrix, #9), and an "Interface font" picker in Settings.
- Settings → Animations → "Bounce icons while apps open" (`LaunchBounce` in config.json) turns off the launch
  bounce. It stays on by default (#18).

### Fixed
- The menu bar clock and the clock widgets follow the Windows time format, so a 12-hour setting shows "11:42 PM"
  instead of 23:42 (#21).
- "Open MacDock at Login" works again when Task Manager's Startup apps had turned MacDock off, and the menu no longer
  shows it as on in that case. If macdock.exe was moved, the login entry now points at the new place the next time
  it starts (#25).
- After a wallpaper change, the widgets take a fresh picture of the desktop instead of one from the middle of the
  fade, so they no longer keep the old wallpaper's glass (#22).

## [0.7.0] - 2026-12-06

### Added
- Spotlight works out sums as you type (`12*12`, `(4+6)/3`, `2^10`, `15%`, with `x` and `÷` too): Enter copies the
  result. It also finds System Settings pages by English or Indonesian words ("display", "dark mode", "layar",
  "mode gelap", "bluetooth") and lists files and folders you opened lately. Results come in groups (apps,
  settings, files) ordered by how well each matches, and apps you opened lately come first among equals.

### Changed
- Frosted glass is drawn about 3.5 times faster, pixel for pixel the same: the blur under Alt+Tab, Spotlight
  and the other panels, the widgets and the menu shadows (a wide Alt+Tab panel took 32 ms to blur, now 9 ms).
- App search in Spotlight, Launchpad and the Apps panel also finds apps by their initials ("vsc" for Visual
  Studio Code, "ps" for PowerShell) and by a near miss with a letter left out ("chrme" for Chrome), after the
  closer matches. Upper and lower case no longer matter anywhere in the name.
- Alt+Tab opens as soon as its short tap delay is over (about 90 ms, was about 150 ms): the frosted glass is made in
  the background from the moment Alt+Tab is pressed, and icons load in the background, so an app opened since the
  last Alt+Tab no longer holds the panel up (its tile fills in a moment later). The panel fades in and the
  selection glides from app to app, the name under it moving along; Reduce motion turns both off.

### Fixed
- The dock could freeze when the Downloads folder sits on a drive that went away or on a network share: it
  checked the folder every 0.7 seconds on the thread that draws the dock (seen in hang.log on 0.6.3). The Trash
  and Downloads tiles are now looked up in the background, and the Downloads list is read in the background too.
- Clicking a dock icon, Alt+Tab or the menu bar no longer waits on an app that is not responding: restoring and
  raising its window no longer waits for the app, and minimizing skips the snapshot of a hung window (it waits at
  most 0.6 s for any window). The dock also no longer waits on a hung Explorer when it redraws the glass or hides
  the taskbar.
- Less work at every dock refresh: each window's app identity is looked up once and then every few seconds, not
  every 0.7 seconds.
- Memory: the copy of the desktop kept after a wallpaper change (16-28 MB on a big screen) is released after 3
  seconds, and AI usage forgets logs that fell out of its 7-day window instead of keeping one entry per session
  for as long as the dock runs.

## [0.6.3] - 2026-12-06

### Fixed
- The dock could still freeze after 0.6.2: starting a live glass capture could wait forever on the graphics
  device a stuck capture held. All live glass capture now runs on its own thread with its own graphics device,
  so the dock never waits on it. A capture thread stuck for 3 seconds is replaced (the glass shows the plain
  wallpaper meanwhile), and after a few of those live glass stays off until the next start.
- Changing displays (plugging in a monitor, resolution or scaling changes) reloaded every app icon of every
  dock from disk and could make the dock stop answering for a while; icons already loaded are now reused.
- hang.log now also records where the capture threads are, and logs a replaced capture thread.
- The dock glass could keep showing an old wallpaper for minutes after a slideshow or live wallpaper app
  changed it (#13): the wallpaper is now checked every 5 seconds, and redrawn at least once a minute.
- Alt+Tab opened on the main monitor after a click on the empty desktop of another one; it now opens on the
  screen under the pointer then.

### Added
- Alt+Tab per screen and per virtual desktop, like separate workspaces: the switcher opens on the monitor you
  are working on and lists only the apps on the current virtual desktop. **Settings → Desktop → Alt+Tab:
  windows on this screen only** also limits it to the windows on that monitor.
- **Settings → Dock → Show windows through the glass** turns the live window capture behind the dock off,
  leaving a wallpaper-only glass, for graphics chips that struggle with it (#12). `"DockLiquidGlass": false`
  in config.json is read as this setting too.

## [0.6.2] - 2026-12-03

### Fixed
- The dock and menu bar could freeze for good and get closed by Windows ("stopped interacting"). Stopping the
  live glass capture of a window that left the area behind the dock could block the UI forever inside Windows'
  capture API; captures are now stopped on a separate thread.

### Added
- The exe now carries its name, version, publisher and copyright (Properties → Details), which also makes it
  look less like an anonymous binary to antivirus heuristics (#8, #10).
- `UpdateCheck` in config.json turns off the automatic update check; **Check for Updates** in the menu still works.
- README: Uninstall steps, a Privacy section listing everything MacDock sends over the network, and a code
  signing policy ahead of signing releases through SignPath.

## [0.6.1] - 2026-12-02

### Added
- A Batteries widget in the dock, before Downloads: a wide Liquid Glass chip with, per wireless device (up to
  four), the device's glyph in a battery ring and its percentage, no names. The ring is green, orange at 20% or
  less, red at 10% or less, grey while the device sleeps, with a bolt while it charges. Hover shows the name and
  level, a click lists every device. It reads, for any brand:
  - devices that report their battery the standard HID way (Battery Strength, or Battery System state of charge);
  - Logitech mice, keyboards and headsets over HID++ 2.0 (Unifying, Bolt, Lightspeed or direct);
  - Xbox-compatible (XInput) gamepads: their level when they report one, otherwise just that they are connected;
  - mice on an EWEADN 2.4 GHz receiver (089D:062F) through their vendor protocol (from HaloBattery), keeping the
    last level while the mouse sleeps;
  - connected Bluetooth devices whose level Windows already knows (the number in Settings › Bluetooth).
  It reads once a minute (every two on battery), on its own thread. Right-click › Remove from Dock, the plate's
  menu or Settings › Dock › Wireless device batteries turn it off.
- When MacDock stops responding for 2 seconds it writes what it was doing and where it was stuck to
  `%APPDATA%\MacDock\hang.log`, so a freeze that Windows closes ("stopped interacting with Windows") can be traced.
- A fifth widget style, Vivid (Edit Widgets › Glass): every tile becomes a card in its own accent colour, with a
  soft gloss and a lit rim; the weather tile takes the colour of the sky (blue when clear, grey-blue in rain, deep
  blue at night, violet in a storm).

### Changed
- The weather widget's art has volume now: a glowing sun, a moon, clouds lit from above with a soft shadow, and
  rain drops. It names the rain more exactly (light drizzle, drizzle, light / heavy rain, showers) and says when
  rain is likely in the next 12 hours ("Rain likely at 17:00", from the hourly forecast at 50% or more), so a
  drizzle icon on a hot day explains itself.

### Fixed
- A widget removed from its right-click menu while Edit Widgets was open came back the next time a widget was
  added in the editor: the editor now picks up layout changes made on the desktop.

## [0.6.0] - 2026-12-01

### Added
- A Christmas theme, on through December by default (Settings › General › Christmas theme: December, On or Off):
  - snow drifts through the menu bar and fades out just under it. It is click-through, pauses while a
    fullscreen app is in front, stays off with Reduce motion, and can be turned off on its own ("Snow in the menu
    bar"). It costs about 2 ms of CPU a second (0.2% of one core);
  - the dock's running dots turn into red, green and gold fairy lights;
  - the calendar panel counts down the days to Christmas and marks 25 December;
  - snow lies along the top of the dock. The pointer ploughs it like a snowplough on a road: it clears the snow
    under it and pushes it into a growing bank ahead, and snow pushed past either end of the dock tumbles off.
    The cleared stretch slowly snows over again. On a light background the snow gets a soft outline and a cool
    shade so it stays visible. It uses no CPU while you leave it alone.
- Desktop widgets, rebuilt and much more customisable (Settings › Edit Widgets…):
  - twelve kinds: analog clock, digital clock, date, calendar, battery, system, countdown, now playing, AI usage,
    notes, daily tasks and weather, each small, wide or large;
  - an Edit Widgets panel to add, remove, reorder and resize tiles, pick each tile's colour or tinted glass, and set
    the number of columns, the scale and the corner of the screen they sit in;
  - widgets pause while a fullscreen app is in front.

## [0.5.4] - 2026-11-30

### Fixed
- Opening the menu bar's tray icons made Lively Wallpaper quit with "Windows Explorer restarted twice in the last
  30 seconds" ([#11](https://github.com/GodrezJr2/MacDock/issues/11)). Lively reads the signal that asks apps to
  hand over their tray icons as an Explorer restart. MacDock no longer sends it to Lively, so Lively's own icon
  stays with Windows and does not show in the panel.

### Changed
- The network icon shows when there is no internet. A Wi-Fi or Ethernet connection without internet (a network
  with no internet access, or a sign-in page you haven't filled in yet) gets a "!" next to its icon. With nothing
  connected, the Wi-Fi icon is crossed out instead of only dimmed.

## [0.5.3] - 2026-11-27

### Fixed
- The running-app dot was hard to see on a light background ([#8](https://github.com/GodrezJr2/MacDock/issues/8)). Its
  colour was picked once from the wallpaper, so a white window behind the dock still got light dots. Each dot
  now reads the glass right under it: dark on light glass, light on dark glass.

## [0.5.2] - 2026-11-27

### Fixed
- A dock icon bounced whenever that app changed its window title in the background, as if it were asking for
  attention. A terminal with a spinner in its title (Claude Code, for one) bounced without end and kept the dock
  redrawing every frame. Only a real taskbar flash bounces now, and a request that keeps flashing bounces a few
  times and stops, as on macOS.

- Window fan cards looked soft and jagged: tilted cards now have smooth edges, and the window picture is
  shrunk by averaging its pixels instead of skipping them, so text and detail stay sharp.

### Changed
- The window fan and the menu bar panels (Control Center, Wi-Fi and the rest) animate once per screen refresh.
  They ran on a 64 Hz timer, which skipped a few frames a second on a 60 Hz screen and used under half the frames
  on a 144-165 Hz one.
- Lighter when idle: the dock no longer renders the whole desktop every 30 seconds to see if the wallpaper changed
  (it checks the wallpaper files first), AI usage re-reads only recent logs between its once-a-minute folder walk,
  and the menu bar reads the network state on its own thread instead of the one that draws the dock.

## [0.5.1] - 2026-11-27

### Added
- **Window fan**: rest the pointer on a dock app that has two or more windows and pictures of them fan out above
  its icon like a hand of cards on an arc. Hovering a card lifts it in front of the others; clicking it brings
  that window up (a minimized one comes back with the genie). Minimized windows show the picture saved when they
  went into the dock, or the app icon. Can be turned off in Settings (**Fan out windows on hover**, `WindowFan`).
- **Reset to Defaults** in Settings puts every setting of that window back to its default (click twice to
  confirm). Pinned apps, picked icons and the widget layout stay as they are.
- **Windows key opens Spotlight** (Settings › Desktop, `WinKeySpotlight`, off by default): a tap of the Windows key
  on its own opens Spotlight instead of Start. Win with another key (Win+E, Win+Shift+S, Win+L…) works as before,
  and Ctrl+Esc still opens Start. Tapping it again (or Esc) closes Spotlight, so a stray press is undone with
  one more tap.
- The Wi-Fi menu has a refresh button next to the switch, and shows a spinner there while it scans, also when you
  are already connected (it used to say "Searching…" only with no network joined). It scans again every 15 seconds
  while it stays open, and its text follows the interface language.

### Changed
- Each time the window fan opens it notes what each card was made from in `%APPDATA%\MacDock\fan.log` (kept under
  256 KB), to track down an empty card that sometimes shows up.

### Fixed
- Minimizing several windows of one app from the dock (a few Chrome windows, say) gives every one of them its genie
  again, and they come back with it too. Only the newest window's picture fitted in the snapshot memory, and Chrome
  draws covered windows black, so the others went into the dock and came back without the animation. Older
  pictures are now kept at half size instead of dropped, and a window that can't be pictured falls back to its
  earlier picture if it hasn't moved.

## [0.5.0] - 2026-11-26

### Added
- Desktop widgets can be arranged: each of the four slots shows a clock, a digital clock, the date, battery or system
  stats, or nothing (right-click a tile), and the widgets can be dragged anywhere, snapping to a screen corner when
  dropped near one. The layout is saved as `WidgetItems`, `WidgetPosition` and `WidgetOffset` in config.json.
  Clicks still open the tile's app; a drag starts only once the mouse has moved a few pixels, the last visible tile
  can't be hidden (so the right-click menu that brings tiles back stays reachable), and widgets put somewhere that a
  monitor or scale change has moved off-screen come back inside the work area. Thanks to @shekhaw. (#6)
- A **Digital Clock** tile, laid out like the date tile: the day, the time in large type and the date. (#6)
- A Settings button in Launchpad, a Settings result in app search and a **MacDock Settings…** item in the dock's
  menus all open MacDock's own Settings window, which "Edit config" used to open as raw config.json in Notepad. (#6)
- Updates install from the menu: **Update Available** downloads the new `macdock.exe`, checks its SHA-256 against the
  release's `macdock.exe.sha256`, swaps it in for the running exe (in whatever folder it is) and restarts MacDock.
  Before, the menu only opened the release page and the exe had to be replaced by hand.
  This works from 0.5.0 onward: updating to 0.5.0 itself is still done by hand. A download that breaks off is
  rejected rather than installed, a second click while one is running does nothing, and the old exe is kept as
  `macdock.exe.update-old` until the next start removes it.

### Fixed
- `config.json` is written to a temporary file and then swapped in, so a crash or power cut while saving can no
  longer leave a half-written file that the next start reads as no settings at all. The dock and the widgets each
  save only their own settings, so neither overwrites what the other just changed.
- The battery tile shows **AC Power** on a PC without a battery instead of a full ring.

## [0.4.5] - 2026-11-25

### Fixed
- Settings no longer runs off the bottom of short screens (1080p at 150% scale is 720 DIPs tall): the window stops above
  the dock and its content scrolls with the mouse wheel or the touchpad, edges fading where there is more. (#7)
- Moving the mouse over Settings no longer repaints the whole window on every move, only when the row under it
  changes, so the dock stays smooth beside it on integrated graphics. (#7)
- Quitting or restarting MacDock could leave its process spinning at 100% of a CPU core, impossible to end and
  blocking every later start until Windows restarted. MacDock now ends its process itself once its clean-up is done,
  and a new start only waits for a copy that is really still running.
- The dock's glass could look dark or show the wrong picture: it was painted from the wallpaper file, which is stale,
  missing or a different one with a slideshow, Windows Spotlight, a solid colour, a picture per monitor or a live
  wallpaper app. The glass (and the menu bar, widgets and Launchpad) now shows what the desktop really draws, on each
  monitor, and notices a slideshow or Spotlight change within 30 seconds.
- An invisible window behind the dock (an overlay faded all the way out, or one that draws nothing) no longer
  turns the glass black.

## [0.4.4] - 2026-11-25

### Added
- Docks on secondary monitors: every extra display gets its own dock, with its own reserved screen space and drag-and-drop.
  On by default; turn it off with **Docks on secondary monitors** in Settings (`SecondaryDocks` in config.json). (#5)

### Fixed
- Pinned shortcuts for different browser profiles (Brave, Chrome with `--profile-directory`) each show only their own
  profile's windows and running indicator, instead of all of them landing on the first pin. (#4)
- Alt+Tab no longer crashes MacDock when only one app is open and its name is long.
- MacDock only talks to the real Explorer taskbar when reserving screen space, never to another window that borrows its name.

## [0.4.3] - 2026-11-24

### Fixed
- Restore the dock and menu bar's reserved screen space after Windows Explorer restarts, so maximized windows
  no longer slide behind them.

## [0.4.2] - 2026-11-22

### Changed
- Genie: animation time follows the display's refresh clock (DWM vblank), so every frame steps evenly instead of
  juddering, with a finer mesh and a softer landing.
- Genie: snapshots are kept at full resolution (up to 2560 px wide), so a restore no longer turns from blurry to sharp
  at the end.
- Genie: when the dock minimizes or restores all of an app's windows, each window gets its own animation, cascading
  into (and out of) the icon with the front window on top. Before, only the front window animated and the rest
  vanished or popped in.
- Genie: windows have rounded corners and a soft drop shadow during the animation, the way Windows 11 draws them,
  so nothing pops at the start or the end.

### Fixed
- Genie: a restore no longer freezes on its last frame while the app handles the restore; the animation dissolves
  into the real window.
- Genie: windows restored together land in the same stacking order the animation shows them in.
- Alt+Tab: switching to an app whose windows the dock minimized together brings all of them back, not just one.

## [0.4.1] - 2026-11-22

### Fixed
- Alt+Tab: a quick second Alt+Tab sometimes opened the Windows switcher instead of MacDock's. The keyboard hook now
  runs on a thread of its own, so it always answers in time.

## [0.4.0] - 2026-11-22

### Added
- Apps window, as in macOS 26 (which replaced Launchpad with it): a Liquid Glass window with a search field that
  takes typing as soon as it opens, category chips (Utilities, Productivity & Finance, Entertainment, Social,
  Creativity, Developer Tools, Games, ...), a row of recent apps and every installed app. Arrow keys, Enter, Esc;
  right-click an app to keep it in the dock. ([#3])
- An Apps icon in the dock (after File Explorer) and in the menu bar opens it. The full-screen Launchpad is still
  there: Settings > All apps > Full screen. ([#3])
- Spotlight: the menu bar's magnifier, or Alt+Space, opens a glass capsule that grows into results as you type, apps
  first and a web search last. It replaces the Windows Search shortcut.
- Settings: a floating Mac-style window with traffic lights holding every option, animation speeds included, and the
  language (English or Indonesian). ([#2])

### Changed
- Menu bar panels fade and grow in and out; Control Center and the Launchpad open without waiting.
- Lighter: the full-screen Launchpad background is only built when that style is used (a fresh start measured about
  75 MB private on Windows 11).

### Fixed
- The Windows taskbar no longer flashes for 1-2 s after leaving fullscreen or minimizing. ([#1])
- Files with no registered app (for example .json on a stock Windows 10) open in Notepad instead of stalling about
  30 s.

## [0.3.1] - 2026-11-21

### Fixed
- Show Desktop (Win+D, or the three-finger swipe down on a touchpad) no longer hides the dock, the menu bar and the
  desktop widgets; before, only the wallpaper was left.
- Windows 10 (untested): Liquid Glass no longer captures the windows behind the dock where Windows cannot hide the
  yellow capture frame; the dock keeps its wallpaper glass there.

## [0.3.0] - 2026-11-21

### Added
- Alt+Tab opens a macOS-style app switcher: one icon per app in recent-use order on frosted glass. Tab, Shift+Tab and
  the arrows move, releasing Alt switches, Esc cancels, Q quits the app, H hides it; hover and click work too. A
  quick tap switches without showing the panel. Turn it off with `"AppSwitcher": false` in config.json.
- Drag files onto a dock icon to open them with that app (desktop apps get the files as arguments, Store apps
  through file activation). Drop them on the Trash to move them to the Recycle Bin.
- Releases are mirrored to Gitea.

### Changed
- Liquid Glass and the genie animation share one Direct3D device: about 30 MB less memory and 20 fewer threads after
  a minimize-all.

### Fixed
- The hover label hides while a dock menu is open.

## [0.2.0] - 2026-11-20

### Added
- Desktop widgets: four macOS-style widgets at the top right of the desktop (analog clock, today's date, battery
  ring, CPU / memory / disk bars) on frosted Liquid Glass made from the wallpaper. They sit under every window; a
  click opens Clock, Calendar, battery settings or Task Manager. Turn them off with `"DesktopWidgets": false`.
- Calendar on the clock: clicking the menu bar clock drops a month calendar (the arrows or the wheel change month,
  the title jumps back to today) with rows for Notifications and Date & Time settings.
- Update check: MacDock asks GitHub for the latest release at start and every 6 hours. A newer version puts a blue
  dot on the menu bar logo and an Update Available item in its menu that opens the release page; otherwise the menu
  offers Check for MacDock Updates. Nothing is downloaded or installed by itself.
- Menu bar switches: battery percentage, AI usage and tray icons can be turned on or off from the Windows-logo menu.

### Changed
- Liquid Glass dock: the dock plate shows the real windows behind it through a glass lens, and costs less CPU with
  a video playing behind it or while hovering at 144 Hz.

## [0.1.2] - 2026-11-14

### Fixed
- The Control Center brightness slider changes the built-in panel. It used to go through WMI, which was denied; it
  now uses the `\\.\LCD` brightness IOCTL.

## [0.1.1] - 2026-11-11

### Changed
- Releases are built by GitHub Actions.

### Fixed
- The genie animation releases its GPU buffers when it finishes. After minimizing a maximized window, memory used to
  stay at about 150 MB private (on an Intel iGPU, GPU memory is system RAM); it now drops back to about 70 MB.
- The dock and the menu bar hide for Chrome fullscreen started from a maximized window.
- Control Center's Power Mode shows the mode you picked.
- The dock restores minimized Administrator windows.

## [0.1.0] - 2026-11-10

First public release: a macOS-style dock (magnification, genie minimize and restore, auto-hide, unread badges,
attention bounce, recent apps and a Downloads stack) and menu bar (battery, Wi-Fi, Control Center, tray icons and
AI usage flyouts) for Windows 11, written in Rust.

[Unreleased]: https://github.com/zddgit/MacDock/compare/v0.8.9...HEAD
[0.8.9]: https://github.com/zddgit/MacDock/compare/v0.8.8...v0.8.9
[0.8.8]: https://github.com/zddgit/MacDock/compare/v0.8.7...v0.8.8
[0.8.7]: https://github.com/zddgit/MacDock/compare/v0.8.6...v0.8.7
[0.8.6]: https://github.com/zddgit/MacDock/compare/v0.8.5...v0.8.6
[0.8.5]: https://github.com/zddgit/MacDock/compare/22c6498d3637e7d3de081573e7df2db1c25d77f4...v0.8.5
[0.8.4]: https://github.com/GodrezJr2/MacDock/compare/v0.8.3...v0.8.4
[0.8.3]: https://github.com/GodrezJr2/MacDock/compare/v0.8.2...v0.8.3
[0.8.2]: https://github.com/GodrezJr2/MacDock/compare/v0.8.1...v0.8.2
[0.8.1]: https://github.com/GodrezJr2/MacDock/compare/v0.8.0...v0.8.1
[0.8.0]: https://github.com/GodrezJr2/MacDock/compare/v0.7.2...v0.8.0
[0.7.2]: https://github.com/GodrezJr2/MacDock/compare/v0.7.1...v0.7.2
[0.7.1]: https://github.com/GodrezJr2/MacDock/compare/v0.7.0...v0.7.1
[0.7.0]: https://github.com/GodrezJr2/MacDock/compare/v0.6.3...v0.7.0
[0.6.3]: https://github.com/GodrezJr2/MacDock/compare/v0.6.2...v0.6.3
[0.6.2]: https://github.com/GodrezJr2/MacDock/compare/v0.6.1...v0.6.2
[0.6.1]: https://github.com/GodrezJr2/MacDock/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/GodrezJr2/MacDock/compare/v0.5.4...v0.6.0
[0.5.4]: https://github.com/GodrezJr2/MacDock/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/GodrezJr2/MacDock/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/GodrezJr2/MacDock/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/GodrezJr2/MacDock/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/GodrezJr2/MacDock/compare/v0.4.5...v0.5.0
[0.4.5]: https://github.com/GodrezJr2/MacDock/compare/v0.4.4...v0.4.5
[0.4.4]: https://github.com/GodrezJr2/MacDock/compare/v0.4.3...v0.4.4
[0.4.3]: https://github.com/GodrezJr2/MacDock/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/GodrezJr2/MacDock/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/GodrezJr2/MacDock/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/GodrezJr2/MacDock/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/GodrezJr2/MacDock/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/GodrezJr2/MacDock/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/GodrezJr2/MacDock/compare/v0.1.2...v0.2.0
[0.1.2]: https://github.com/GodrezJr2/MacDock/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/GodrezJr2/MacDock/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/GodrezJr2/MacDock/releases/tag/v0.1.0
[#1]: https://github.com/GodrezJr2/MacDock/issues/1
[#2]: https://github.com/GodrezJr2/MacDock/issues/2
[#3]: https://github.com/GodrezJr2/MacDock/issues/3
[#15]: https://github.com/GodrezJr2/MacDock/issues/15
[#16]: https://github.com/GodrezJr2/MacDock/issues/16
[#23]: https://github.com/GodrezJr2/MacDock/issues/23
