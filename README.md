<div align="center">

# MacDock

**A macOS-style dock and menu bar for Windows 11.**
Written from scratch in Rust on plain Win32. No Windhawk, no Explorer patching.

<img src="docs/film.webp" alt="MacDock running on Windows 11: the dock magnifies under the pointer, a window minimizes into its icon with the genie effect, then the battery and Control Center flyouts open from the menu bar" width="100%">

<sub>Every shot is a frame of one screen recording on a Windows 11 laptop. Full quality: <a href="docs/macdock.mp4">docs/macdock.mp4</a></sub>

<br>

![Windows 11](https://img.shields.io/badge/Windows-11-0078D4?logo=windows11&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-stable-CE422B?logo=rust&logoColor=white)
![Win32](https://img.shields.io/badge/UI-Win32%20%2B%20tiny--skia-6E4FB8)
![License: MIT](https://img.shields.io/badge/license-MIT-34C759)

</div>

---

## Before and after

Same laptop, same wallpaper, a minute apart.

<table>
<tr>
<td width="50%"><img src="docs/before.jpg" alt="Stock Windows 11 desktop with the default taskbar"></td>
<td width="50%"><img src="docs/after.jpg" alt="The same desktop with MacDock: menu bar on top, desktop widgets at the top right, Liquid Glass dock at the bottom"></td>
</tr>
<tr>
<td align="center"><sub>Windows 11, stock taskbar</sub></td>
<td align="center"><sub>MacDock: menu bar, desktop widgets, Liquid Glass dock</sub></td>
</tr>
</table>

## New in this round

| | |
| --- | --- |
| **Apps window** | macOS 26's replacement for Launchpad: a Liquid Glass window with a search field that has the typing at once, category chips, recent apps and every installed app. The Apps icon in the dock or the menu bar opens it; the full-screen Launchpad is still there in Settings |
| **Spotlight** | The menu bar's magnifier or **Alt+Space**: a glass capsule that grows into results as you type, apps first, then a web search |
| **Settings window** | A floating Mac-style window with traffic lights for every option, animation speeds included, in English, Indonesian or Simplified Chinese |
| **Liquid Glass dock** | The plate shows the real windows behind it (live capture), bent at the rim like macOS 26, not a blurred wallpaper copy |
| **Alt+Tab like Cmd+Tab** | One icon per app, most recent first, on a dark frosted panel. A quick tap flips to the previous app without the panel |
| **Drop files, widgets, recents** | Files dropped on an app icon open in it, on the Trash they are recycled; desktop widgets; the last 3 apps and a Downloads stack by the Trash |
| **Several windows of one app** | Middle click or Shift+click a running app for a new window; its menu has New Window, Show All Windows, Minimize All and Close All Windows. Optional, in Settings → Dock: a row of live previews on hover instead of the fan (click one to go to it, × or a middle click to close it), a dot per window on the screen-edge side of the icon, and a click on the app in front that steps through its windows |
| **Dock over full-screen apps** | Optional (Settings → Dock → "Show dock over full-screen apps"): rest the pointer on the dock's screen edge and it slides in over a browser in F11 or a full-screen video, then away again when you leave |

<img src="docs/switcher.jpg" alt="The Alt+Tab switcher: Terminal, Task Manager, Discord (selected), File Explorer and Chrome on a dark frosted panel" width="100%">

## What you get

<table>
<tr>
<td width="50%" valign="top">

### The dock
<img src="docs/dock-glass.jpg" alt="The Liquid Glass dock: pinned apps, unread badges on Chrome and Discord, recent apps after a divider, and the Trash">

- **Magnification** that follows the pointer (cosine falloff, smoothed per frame)
- **Genie** minimize into the app's icon, and back out on restore
- Launch **bounce**, and an attention bounce when an app flashes for you
- Running dots, hover labels and red **unread badges**
- Drag to reorder, drag out to remove, right-click for windows, Keep in Dock, Show in Explorer and Quit
- **Dock position**: Left, Bottom or Right (Settings → Dock → Dock position screen, `DockPosition`). A side dock stacks its icons vertically and magnifies them toward the screen, and it sits on the monitor at that edge of the desktop, not on every screen. The menu bar stays on top. The wireless-battery tile is a wide chip on the bottom and one square icon on a side dock
- **Auto-hide** follows the foreground window: the dock stays up while the desktop is in front and slides away when an app comes forward. Reaching the screen edge still peeks it out. Icons shrink once the dock reaches the screen edges, and the dock slides off whichever edge it sits on
- Icons sit on macOS-style squircle tiles; right-click → **Change Icon…** picks your own image
- **Drop files** on an app icon to open them with it, or on the Trash to recycle them
- **Recent apps** (the last 3 you quit) after a divider, and a **Downloads stack** next to the Trash

</td>
<td width="50%" valign="top">

### The genie
<img src="docs/genie.png" alt="A Visual Studio Code window bending into its dock icon mid-minimize">

The window you minimize is snapshotted at full resolution and drawn on the GPU as a 128-row mesh (Direct3D 11,
4x MSAA, mipmapped), with rounded corners and a soft shadow like the real window, then squeezed and poured into
its icon. From a side dock the window pours in from that edge. Every frame is timed to the display's refresh, so it steps evenly at 144 Hz. When the dock minimizes
or restores all of an app's windows, each one gets its own genie, cascading into (and out of) the icon. Restore
from the dock plays it backwards and dissolves into the real window. Windows' own minimize animation is
switched off while MacDock runs and comes back when it quits.

</td>
</tr>
<tr>
<td width="50%" valign="top">

### Battery, with real numbers
<img src="docs/battery.png" alt="Battery flyout: 7 percent, 55 W total draw measured at the battery, split into CPU 12 W, GPU off and rest 43 W">

Charge, time left, wear and cycles, plus where the power goes: CPU package power from Windows' energy
meter (RAPL, no admin), NVIDIA GPU power from NVML, and the rest. On battery the total is measured; on
the adapter it is estimated from a "rest" value MacDock learns while you are unplugged.

</td>
<td width="50%" valign="top">

### Control Center
<img src="docs/control-center.png" alt="Control Center flyout with Wi-Fi, Bluetooth, Dark Mode, Power Mode, display brightness and volume">

Wi-Fi and Bluetooth radios, Dark Mode, Windows power mode, brightness and volume, plus now-playing
media. Next to it: a Wi-Fi menu that scans and joins networks, and a `^` item that hosts your
notification-area icons (Discord, Steam, …).

</td>
</tr>
</table>

### The menu bar

- The app in front, in bold, with **File / Edit / View / Window / Help** menus that send the real
  shortcuts (Ctrl+S, Ctrl+Z, …) to that app
- System menu with Automatically Hide Dock, Quit MacDock and **Check for MacDock Updates…**. MacDock asks
  GitHub for the latest release at start and every 6 hours (only `api.github.com`, nothing is downloaded by
  itself); when a newer one is out, a blue dot sits on the logo and the menu shows **Update Available**. Click it
  to install: MacDock downloads the release's `macdock.exe`, checks it against `macdock.exe.sha256`, puts it in
  place of the running one (wherever that is) and restarts. **No** opens the release page instead
- Battery, Wi-Fi, **Spotlight** search, Control Center and the clock, which drops a **calendar** (month view, arrows or the
  wheel step months, rows for the notification center and date & time settings)
- **AI usage** for Claude Code and Codex: a ring with the limit closest to running out and the live
  burn rate in tok/s. Its flyout shows tok/s over 5 and 30 minutes, the last 24 hours, each limit with the
  points used per 5 / 30 minutes, when the current pace would hit it, and every session that burned
  tokens in the last 30 minutes (title, project, model, branch, its own tok/s). Read from the agents' local logs
  (`~/.claude/projects`, `~/.codex/sessions`); by default nothing is sent anywhere. Codex reports its own limits.
  Claude Code logs none: turn on `ClaudeUsageOAuth` to read its real 5-hour and weekly limits from Anthropic
  with Claude Code's own login (every 2 minutes, only to api.anthropic.com; MacDock never refreshes the token),
  or set `ClaudeLimit5h` for an estimate from local tokens.

### Alt+Tab, the macOS way

- Hold Alt and press Tab (Shift+Tab or the arrow keys go back), release Alt to switch. One icon per app,
  not per window, most recently used first, with the app's name under the selection
- **Esc** cancels, **Q** quits the selected app, **H** minimizes it; the mouse selects on hover and switches on click
- A quick tap switches to the previous app without ever showing the panel
- Runs on its own thread with a low-level keyboard hook, so the dock never makes it lag. Turn it off with
  `"AppSwitcher": false` to get the Windows switcher back

### Desktop widgets

<img src="docs/widgets.jpg" alt="Desktop widgets: analog clock, Saturday 21 November, battery ring at 53% charging, CPU memory and disk bars, under the menu bar">


- Four small macOS-style widgets at the top right of the desktop: an analog clock, today's date, a battery
  ring and CPU / memory / disk bars, on frosted Liquid Glass made from your wallpaper
- They live under every window, like on macOS; a click opens Clock, Calendar, battery settings or Task Manager
- Redrawn every 5 seconds, and only when a value on them changed

### It stays out of the way

- Dock and menu bar are real **AppBars**: maximized windows stop at them.
- A game in exclusive full screen hides both, puts the render loop to sleep and removes the mouse hook. On the
  author's laptop that measured 0.00% CPU and a 17 MB working set while a game was in front.
- With `MenuBarFullscreen` on, the menu bar stays up, on top, over a full-screen app that is a window (a
  browser in F11, a full-screen video), on a dark strip of its own so it reads over whatever the app shows.
  Off (the default), it goes away with the dock until that app leaves.
- With `FullscreenReveal` on, resting the pointer on the dock's screen edge for a quarter of a second over a
  full-screen app that is a window (a browser in F11, a full-screen video, a borderless game) slides the dock in
  over it, as on macOS; it slides away again when the pointer leaves. The app keeps the focus and the dock's
  window is only there while it is up. It never comes up over exclusive full screen (a Direct3D game that owns
  the display), while a mouse button is held, or while the app has hidden or confined the pointer. Off (the
  default), the dock stays away until that app leaves.
- Idle on the desktop: 0.03% of the CPU (about 1% of one core) and about 117 MB private memory (0.5.2, one
  monitor; 0.8.4 on three monitors uses 160-170 MB). Most of that memory is the one Direct3D device the live Liquid Glass and the GPU genie share (the Intel iGPU driver alone
  reserves ~50 MB for it); the 13 MB of 0.1 had no live glass. Nothing redraws unless something is moving
  (see [Performance](#performance)).

## Install

**Download:** grab `macdock.exe` from the [latest release](https://github.com/GodrezJr2/MacDock/releases/latest)
and run it. Windows 11 only, nothing else to install. Each release is built by GitHub Actions from its tag;
what changed in each version is in [CHANGELOG.md](CHANGELOG.md).

**Build from source:** you need Windows 11 and Rust. Follow these steps in order:

1. Install Rust from [rustup.rs](https://rustup.rs) (run `rustup-init.exe`, accept the defaults).
2. Switch to the GNU toolchain, so you don't need Visual Studio Build Tools:
   ```powershell
   rustup default stable-x86_64-pc-windows-gnu
   ```
3. Open a new terminal, then build and run:
   ```powershell
   git clone https://github.com/GodrezJr2/MacDock.git
   cd MacDock
   cargo build --release
   .\target\release\macdock.exe
   ```

The first build takes a few minutes because it compiles the dependencies.

The result is one ~2.6 MB exe with no runtime to install; copy it wherever you like.

**Build from Ubuntu on WSL:** the checkout can live in Ubuntu on WSL2. MacDock still runs on Windows 11. WSL only compiles it. Keep the default Rust toolchain as the Linux host. Add the Windows target with `rustup target add`; `stable-x86_64-pc-windows-gnu` as the default toolchain is a Windows `rustc`, and it does not run in Ubuntu.

1. Install the MinGW linker and Rust, then add the Windows target:
   ```bash
   sudo apt update
   sudo apt install -y gcc-mingw-w64-x86-64
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
   . "$HOME/.cargo/env"
   rustup target add x86_64-pc-windows-gnu
   ```
2. Point Cargo at that linker in `~/.cargo/config.toml` (your user config, not this repository):
   ```toml
   [target.x86_64-pc-windows-gnu]
   linker = "x86_64-w64-mingw32-gcc"
   ```
3. Build and start the exe. WSL hands it to Windows, which opens it on the desktop:
   ```bash
   cargo build --release --locked --target x86_64-pc-windows-gnu
   ./target/x86_64-pc-windows-gnu/release/macdock.exe
   ```

The first WSL build takes a few minutes while the dependencies compile.

If Windows will not start an exe that lives on the Linux filesystem, copy it to a normal Windows folder and run that copy. Use the same folder if you turn on **Open MacDock at Login**. A `\\wsl$\` path is a poor login target.

```bash
dest="$(wslpath "$(cmd.exe /c 'echo %LOCALAPPDATA%' | tr -d '\r')")/Programs/MacDock"
mkdir -p "$dest"
cp target/x86_64-pc-windows-gnu/release/macdock.exe "$dest/"
"$dest/macdock.exe"
```

Quit from the menu-bar Windows logo, or run `macdock.exe --restore` if the taskbar stays hidden.

`cargo test` uses the same target and runs the test exe on Windows:

```bash
cargo test --locked --target x86_64-pc-windows-gnu
```

Many tests are logic-only. The ignored ones need a live Windows desktop.

MacDock hides the Windows taskbar while it runs and restores it when you quit.

- **Quit:** Windows logo in the menu bar → **Quit MacDock**
- **If it was killed** and the taskbar is still hidden: `macdock.exe --restore`
- **Start with Windows:** Windows logo in the menu bar → **Open MacDock at Login**
- **Uninstall:** quit MacDock (the taskbar comes back), turn off **Open MacDock at Login** first if you enabled it,
  then delete `macdock.exe` and the `%APPDATA%\MacDock` folder (settings and logs). It installs no services,
  drivers or registry keys beyond the optional login entry.

## Configure

Settings live in `%APPDATA%\MacDock\config.json`, created on first run.

| Key | Default | What it does |
| --- | --- | --- |
| `Pinned` | Explorer, Apps, Chrome, Outlook, Terminal, VS Code, Discord, Settings | Dock items: `shell:AppsFolder\<AppID>`, a `.lnk`, an `.exe`, a folder (a click opens it), or `macdock:apps` for the Apps item |
| `LaunchpadStyle` | `"apps"` | What the Apps icon opens: `"apps"` (the macOS 26 Apps window) or `"classic"` (full-screen Launchpad) |
| `IconSize` | `52` | Icon size at rest, in pixels |
| `DockPosition` | `"bottom"` | Dock edge: `"left"`, `"bottom"` or `"right"`. Left and right stack icons vertically and magnify them inward, and the dock is only on the monitor at that edge of the desktop. The wireless-battery tile is a wide chip on the bottom and one square icon on a side |
| `Magnify` | `1.75` | Size of the icon under the pointer, relative to rest |
| `AutoHide` | `false` | Slide the dock away until the pointer touches its screen edge |
| `Genie` | `true` | Genie minimize and restore |
| `IconTiles` | `true` | Put every icon on a squircle tile |
| `Badges` | `true` | Red unread badges |
| `MenuBar` | `true` | Show the menu bar |
| `TrayIcons` | `true` | Host notification-area icons behind the `^` item (Windows 10 opens its own hidden-icons pane instead) |
| `HideTaskbar` | `true` | Hide the Windows taskbar while MacDock runs |
| `DesktopWidgets` | `true` | Clock, date, battery and system widgets on the desktop |
| `DownloadsStack` | `true` | Downloads folder item next to the Trash |
| `SecondaryDocks` | `true` | A bottom dock on every monitor (Settings → "Bottom dock on every monitor"). A left or right dock stays on the outer monitor either way |
| `DownloadsFolder` | your Downloads | Folder the stack lists, if it is not the Windows Downloads folder |
| `ShowRecents` | `true` | The last 3 apps you quit, after a divider |
| `AppSwitcher` | `true` | macOS-style Alt+Tab (off = the Windows switcher) |
| `FullscreenReveal` | `false` | Resting the pointer on the dock's screen edge brings it up over a full-screen app |
| `MenuBarFullscreen` | `false` | The menu bar stays visible, on top, while a full-screen app is in front |
| `WindowFan` | `true` | Resting on an app with two or more windows shows them inward from its icon: above a bottom dock, beside a side dock |
| `WindowPreview` | `"fan"` | How they are shown: `"fan"` (the hand of cards) or `"picker"` (a row of live previews with titles and close buttons) |
| `WindowDots` | `false` | A running dot per window, up to three, on the screen-edge side of the icon (off = always one) |
| `ClickCycles` | `false` | Clicking the icon of the app in front goes to its next window (off = it minimizes them all) |
| `IconOverrides` | `{}` | Item → image or exe used as its icon (set with right-click → Change Icon…) |
| `AiUsage` | `true` | Claude Code / Codex usage item in the menu bar (shown once either has logs) |
| `ClaudeUsageOAuth` | `false` | Read Claude's real 5-hour / weekly limits from `api.anthropic.com/api/oauth/usage` with the login in `~/.claude/.credentials.json` |
| `ClaudeLimit5h` | `null` | Tokens per 5-hour Claude block that count as 100% (input + cache writes + output) |

A crash writes `%APPDATA%\MacDock\panic.log` and still puts the taskbar back.

## How it works

<details>
<summary><b>Liquid Glass without a blur API</b></summary>

Windows ignores window regions for layered windows, so accent blur behind a rounded plate showed up as a
black or grey square. MacDock draws the glass itself: the windows under the plate are captured live with
Windows Graphics Capture (one capture per window, wallpaper where there is none), and the plate shows them
nearly sharp, bent inward near the rim like a lens, with a light edge on top. Captures repaint at most 30 times
a second, so a video playing behind the dock costs about 0.1 s of CPU per second.
</details>

<details>
<summary><b>A genie with no flash</b></summary>

For a title-bar minimize, a low-level mouse hook (on its own thread) sees the press on the minimize button
and MacDock pre-draws the first frame from a fresh snapshot; on release the overlay is shown from the hook
itself, so the animation is already up when the window disappears. The mesh is drawn into a DirectComposition
swap chain, and animation time comes from DWM's vblank clock rather than when the frame happened to run, so
no frame lands early or late. Windows covered by others are read with `PrintWindow` (about 12-22 ms each, in
parallel) so a minimize-all can animate them too. Snapshots of minimized windows are saved to disk, so windows
minimized before a restart still animate on restore.
</details>

<details>
<summary><b>Unread badges</b></summary>

The taskbar keeps app badges to itself, so the count is the larger of a `(N)` prefix in the window title
and the Action Center toasts that arrived since you last had the app in front (read from the notification
database through the system's own `winsqlite3.dll`).
</details>

<details>
<summary><b>Battery power on a laptop that does not report it</b></summary>

The battery driver only knows the battery side. On battery its discharge rate is the whole system's draw;
on the adapter nothing measures the input. MacDock reads CPU package energy through Windows' Energy Meter
Interface and GPU power through NVML, and learns the rest (screen, RAM, SSD, fans) while unplugged. Sensors
are read off the UI thread, and a sleeping NVIDIA GPU is left asleep instead of being woken every second.
</details>

## Known limits

- Built and tested on one machine: a Windows 11 laptop at 2560×1600, 125% scale, with an NVIDIA GPU.
  Other setups may show rough edges; issues are welcome.
- The menu bar lives on the primary monitor. A bottom dock appears on the other monitors when **Bottom dock on every monitor** is on. A left dock is only on the leftmost monitor, and a right dock only on the rightmost. Other monitors have no taskbar while MacDock runs.
- On Windows 11, while the `^` tray flyout is open, a WinUI 3 app started at that moment can fail to start, because the
  tray host registers its own `Shell_TrayWnd`. The host only runs while that flyout is open.
- GPU power needs an NVIDIA GPU; without one the breakdown shows CPU and the rest.

## Performance

MacDock started as C# / WPF on .NET 10 and was rewritten in Rust (plain Win32, tiny-skia, WinRT through the
`windows` crate) to make it lighter. Measured on the same laptop (32 logical cores, on AC power): a fresh start,
20 s idle, then a 10 s scripted pointer sweep over the dock. CPU is a share of the whole machine, as Task
Manager shows it; with 32 cores that number is small, so the brackets give the same load as a share of one core
(on a 4-core laptop, Task Manager would show about 8 times the first number).

| | C# / WPF | Rust 0.1 | Rust 0.4.2 | Rust 0.5.1 | Rust 0.5.2 |
| --- | --- | --- | --- | --- | --- |
| Private memory | 320-379 MB | 12.9 MB | 91.7 MB | 117 MB | 117 MB |
| CPU idle | 0.04-0.6% (1-19% of a core) | 0% | 0.03% (1% of a core) | 0.05-0.09% (1.5-3% of a core) | 0.03-0.04% (0.9-1.2% of a core) |
| CPU while magnifying | 2.0-2.3% (64-74% of a core) | 1.65% (53% of a core) | 1.38% (44% of a core) | 1.50-1.58% (48-50% of a core) | 1.39-1.52% (45-49% of a core) |
| Threads | 21-26 | 11 | 38 | 27-28 | 28-29 |
| On disk | 30 MB + .NET runtime | 1.1 MB exe | 1.66 MB exe | 1.79 MB exe | 1.81 MB exe |

0.5.1 and 0.5.2 were measured back to back on
27 Nov 2026, two runs each, with the same apps open. 0.5.2 no longer renders the whole desktop every 30 s to
check the wallpaper, re-reads only recent AI usage logs between folder walks, and reads the network state off the
dock's thread. The biggest change does not show in this table: in 0.5.1, any app in the background whose window
title kept changing (a terminal with a spinner, such as Claude Code at work) bounced its dock icon without end,
and the dock drew every frame for it, about 264 ms of CPU a second (a quarter of a core). With the fix that is
about 5 ms a second.

0.4.2 does a lot more than 0.1: live Liquid Glass and the GPU genie (one Direct3D device, most of the memory),
the Alt+Tab switcher and its keyboard hook, desktop widgets, the Apps window and Spotlight. Each of those that
waits on Windows runs on its own thread, which is where the extra threads come from.

The genie, from `genie.log` on a 144 Hz panel with a 1920x960 window: a minimize runs 68-78 frames at 7.0-7.9 ms
apart on average, and presenting a frame costs the CPU about 0.1 ms (the mesh is drawn on the GPU).

0.8.4, measured on 17 Dec 2026 on three monitors with a side dock and a video playing behind it, two runs each
against the build before its fan and Previews changes: 112 MB working set, 162-172 MB private memory, 40-41
threads, and 11-12% of one core, both builds alike. That CPU is the live glass following the video at 30 frames a
second; turn off Live glass in Settings and the plate uses the still frosted wallpaper instead. The exe is 2.6 MB.

The C# version is kept at the tag [`csharp-final`](https://github.com/GodrezJr2/MacDock/tree/csharp-final).

## Credits

- Built by [@GodrezJr2](https://github.com/GodrezJr2) with Claude Code as an AI pair programmer.
- macOS and the Dock are trademarks of Apple Inc. MacDock is an independent project, not affiliated with or endorsed by Apple.

## Privacy

MacDock has no telemetry and no account. It only goes online for these, each of which can be turned off in
`%APPDATA%\MacDock\config.json`:

- **Update check** (`UpdateCheck`, on by default): asks `api.github.com` for the latest MacDock release at start
  and every 6 hours. Nothing is downloaded or installed unless you click **Update Available**.
- **Weather widget** (only when you add one): sends the city you typed to `open-meteo.com` for its forecast.
- **Claude limits** (`ClaudeUsageOAuth`, off by default): asks `api.anthropic.com` for your own Claude Code
  usage, with Claude Code's existing login on this PC.

The AI usage meter, battery, Wi-Fi and every other reading stay on your machine.

## Code signing policy

Free code signing provided by [SignPath.io](https://about.signpath.io), certificate by [SignPath Foundation](https://signpath.org).

- Committers and reviewers: [GodrezJr2](https://github.com/GodrezJr2)
- Approvers: [GodrezJr2](https://github.com/GodrezJr2)

Every release is built by GitHub Actions from its tag and each signing request is approved by hand. Changes
from outside contributors are reviewed before they are merged. See [Privacy](#privacy) for what MacDock sends
over the network.

## License

[MIT](LICENSE)
