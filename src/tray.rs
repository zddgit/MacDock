//! The notification area, read the way muelle does it: UI Automation against Explorer's own tray, with
//! `Control Panel\NotifyIconSettings` supplying identity and the last icon snapshot. Explorer keeps every
//! icon registered where it always was. Nothing is re-hosted, no TaskbarCreated is broadcast, and no icon is
//! decoded on the UI thread.
//!
//! The old host made the ^ panel crawl: it put a fake Shell_TrayWnd on top and broadcast TaskbarCreated, so
//! every app re-added its icon at once. The dock then handled that whole storm (one WM_COPYDATA per icon, two
//! GDI draws each, a process lookup and a repaint per message) on its message loop. Opening the panel was a
//! burst of work, not a click.
//!
//! Clicks are `Invoke` / `ShowContextMenu` on the real UIA button, never a fabricated callback message. That
//! reaches elevated apps (a sent WM_* from a normal process never did) and cannot leave a Chromium/Electron
//! app waiting on our message loop.
//!
//! Windows stays the visibility authority: an icon is shown only when `Shell_NotifyIconGetRect` locates its
//! live button, so moving an icon to the overflow hides it here too.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use windows::core::{implement, w, GUID, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{BOOL, CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::UI::Shell::ExtractIconExW;
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, HICON};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::Ole::{SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Shell::{Shell_NotifyIconGetRect, NOTIFYICONIDENTIFIER};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumWindows, FindWindowExW, FindWindowW, GetClassNameW, GetWindowThreadProcessId, HWND_MESSAGE, PostMessageW,
};

/// One drawable cell. `id` is the NotifyIconSettings record id, which is stable across scans; the flyout keeps
/// it to route a click back to the worker.
#[derive(Clone)]
pub struct Icon {
    pub id: u64,
    pub name: String,
    pub image: Arc<Pixmap>,
    /// owned by explorer.exe: a Windows system icon (volume, network, battery), whose own flyout is anchored
    /// to the real taskbar and does not work while MacDock keeps that taskbar hidden
    pub system: bool,
    png: Arc<[u8]>,
}

type Snapshot = Arc<Vec<Icon>>;

/// The Windows 10 registry can hold the same IconSnapshot for several records (or a fully transparent one), so
/// the panel showed duplicates or blank cells. Fall back to the owning executable's own icon, which is unique
/// per app and comes straight from the file rather than from Explorer's cache.
static EXE_ICONS: Mutex<Option<HashMap<String, Option<Arc<Pixmap>>>>> = Mutex::new(None);
pub(crate) fn exe_icon(exe: Option<&Path>) -> Option<Arc<Pixmap>> {
    let exe = exe?;
    let key = exe.to_string_lossy().to_ascii_lowercase();
    // explorer.exe's own icon would turn volume/network/battery into three identical Explorer logos; those
    // keep their registry snapshots (handled below) and are otherwise left out.
    if key.ends_with("\\explorer.exe") {
        return None;
    }
    {
        let g = EXE_ICONS.lock().unwrap();
        if let Some(v) = g.as_ref().and_then(|m| m.get(&key)) {
            return v.clone();
        }
    }
    let pm = unsafe {
        let w: Vec<u16> = key.encode_utf16().chain(Some(0)).collect();
        let mut large = HICON::default();
        let n = ExtractIconExW(PCWSTR(w.as_ptr()), 0, Some(&mut large), None, 1);
        let pm = if n > 0 && !large.0.is_null() { crate::tray_host::icon_pixmap(large.0 as usize, 32) } else { None };
        if n > 0 && !large.0.is_null() {
            let _ = DestroyIcon(large);
        }
        pm
    };
    // Packaged apps and some shell-only launchers have no icon in the exe itself; the shell resolver knows
    // their AppsFolder logo. Only consulted when ExtractIconEx found nothing.
    let pm = pm.or_else(|| crate::shell::icon(&key, 64));
    let pm = pm.map(Arc::new);
    let mut g = EXE_ICONS.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if m.len() > 512 {
        m.clear();
    }
    m.insert(key, pm.clone());
    pm
}
pub(crate) fn visible(pm: &Pixmap) -> bool {
    pm.data().as_chunks::<4>().0.iter().any(|p| p[3] > 8)
}
fn digest(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Throttled diagnostics: a failed scan repeats every 1.5 s while the panel is open, and the log is more
/// useful as a few lines than as a wall.
static DIAG: Mutex<Option<Instant>> = Mutex::new(None);
/// record id -> UIA RuntimeId of the button it was last bound to. RuntimeIds survive icon reordering and the
/// taskbar's autohide slide; matching by rectangle alone could bind an icon to its neighbour when the layout
/// moved between the registry query and the UIA snapshot.
#[derive(Clone)]
struct Bound {
    runtime: Vec<i32>,
    name: String,
}
static BIND: Mutex<Option<HashMap<u64, Bound>>> = Mutex::new(None);
static LAST_BIND: Mutex<String> = Mutex::new(String::new());
fn bind_log(s: String) {
    let mut g = LAST_BIND.lock().unwrap();
    if *g != s {
        *g = s.clone();
        crate::genie::log(&format!("tray uia bind: {s}"));
    }
}
fn diag(s: &str) {
    let mut g = DIAG.lock().unwrap();
    if g.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
        *g = Some(Instant::now());
        crate::genie::log(s);
    }
}

static SNAP: Mutex<Option<Snapshot>> = Mutex::new(None);
static WORKER: Mutex<Option<Worker>> = Mutex::new(None);

struct Worker {
    signal: Signal,
    stop: Arc<AtomicBool>,
}

#[derive(Clone)]
struct Signal {
    tx: SyncSender<Cmd>,
    pending: Arc<AtomicBool>,
}

impl Signal {
    fn refresh(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) && self.tx.try_send(Cmd::Refresh).is_err() {
            self.pending.store(false, Ordering::Release);
        }
    }
    fn send(&self, cmd: Cmd) {
        let _ = self.tx.try_send(cmd);
    }
}

enum Cmd {
    Refresh,
    Invoke(u64, bool),
    Attach(isize),
    Stop,
}

/// The current icons, ready to draw. Cheap: one mutex and an Arc clone, never a shell call.
pub fn icons() -> Snapshot {
    let g = SNAP.lock().unwrap();
    g.clone().unwrap_or_else(|| Arc::new(Vec::new()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Uia,
    Native,
    Host,
}

/// 0 = not decided, 1 = UIA, 2 = native overflow, 3 = legacy host.
static MODE: AtomicU8 = AtomicU8::new(0);

/// NotifyIconSettings decides: its presence means the per-icon UIA reader works (muelle proves that on Windows
/// 10 19045 too). Without it, open Explorer's own overflow instead of re-hosting a second Shell_TrayWnd.
fn mode() -> Mode {
    let stored = MODE.load(Ordering::Relaxed);
    if stored != 0 {
        return match stored {
            1 => Mode::Uia,
            3 => Mode::Host,
            _ => Mode::Native,
        };
    }
    let settings = registry::key_exists();
    let mode = if std::env::var_os("MACDOCK_TRAY_HOST").is_some() {
        Mode::Host
    } else if std::env::var_os("MACDOCK_TRAY_UIA").is_some() || settings {
        Mode::Uia
    } else {
        Mode::Native
    };
    MODE.store(match mode { Mode::Uia => 1, Mode::Native => 2, Mode::Host => 3 }, Ordering::Relaxed);
    crate::genie::log(&format!(
        "tray: mode={} (NotifyIconSettings={settings})",
        match mode { Mode::Uia => "uia", Mode::Native => "native", Mode::Host => "host" }
    ));
    mode
}

fn host_mode() -> bool {
    mode() == Mode::Host
}
/// The native overflow path: Explorer's own hidden-icons flyout, opened from the menu-bar tray button.
pub fn native_mode() -> bool {
    mode() == Mode::Native
}
/// Native overflow and UIA both need the taskbar laid out and focusable, so they ghost it. Only the legacy
/// host keeps the old SW_HIDE.
pub fn ghost_taskbar() -> bool {
    mode() != Mode::Host
}
pub fn toggle_native(anchor: (i32, i32)) {
    crate::tray_native::toggle(anchor);
}

pub fn prewarm() {
    match mode() {
        Mode::Uia => ensure(),
        Mode::Host => crate::tray_host::prewarm(),
        Mode::Native => {}
    }
}

pub fn start(notify: isize) {
    match mode() {
        Mode::Uia => start_modern(notify),
        Mode::Host => {
            let _ = crate::tray_host::start(notify);
        }
        Mode::Native => {}
    }
}

pub fn stop() {
    match mode() {
        Mode::Uia => stop_modern(),
        Mode::Host => crate::tray_host::stop(),
        Mode::Native => {}
    }
}

pub fn invoke(id: u64, context: bool) {
    match mode() {
        Mode::Uia => invoke_modern(id, context),
        Mode::Host => crate::tray_host::invoke(id, context),
        Mode::Native => {}
    }
}

pub fn place(id: u64, rect: RECT) {
    if host_mode() {
        crate::tray_host::place(id, rect);
    }
}

pub fn owns_window(hwnd: HWND) -> bool {
    host_mode() && crate::tray_host::owns_window(hwnd)
}

pub fn shutdown() {
    match mode() {
        Mode::Uia => shutdown_modern(),
        Mode::Host => crate::tray_host::shutdown(),
        Mode::Native => {}
    }
}

/// The host publishes an immutable snapshot on its own thread; the flyout only ever clones Arcs.
pub(crate) fn publish(v: Vec<Icon>) -> bool {
    let changed = {
        let g = SNAP.lock().unwrap();
        let old = g.as_deref().map(Vec::as_slice).unwrap_or(&[]);
        v.len() != old.len() || v.iter().zip(old).any(|(a, b)| a.id != b.id || a.name != b.name || !Arc::ptr_eq(&a.image, &b.image))
    };
    if changed {
        *SNAP.lock().unwrap() = Some(Arc::new(v));
    }
    changed
}

pub(crate) fn icon(id: u64, name: String, image: Arc<Pixmap>, system: bool) -> Icon {
    Icon { id, name, image, system, png: Arc::from([]) }
}

pub(crate) fn post_data(hwnd: isize) {
    if hwnd != 0 {
        // Posting only; never wait on the UI thread from a provider.
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut _), crate::flyout::WM_FLY_DATA, WPARAM(0), LPARAM(0));
        }
    }
}

/// Start watching for a flyout window, or just retarget an already running watch. Safe to call on every open.
fn start_modern(notify: isize) {
    ensure();
    if let Some(w) = WORKER.lock().unwrap().as_ref() {
        w.signal.send(Cmd::Attach(notify));
        w.signal.refresh();
    }
}

/// Stop redrawing a flyout that has closed. The worker stays warm for the next open.
fn stop_modern() {
    if let Some(w) = WORKER.lock().unwrap().as_ref() {
        w.signal.send(Cmd::Attach(0));
    }
}

/// Process exit: the worker owns COM objects that must be released on its own thread. No broadcast is owed —
/// Explorer never lost the icons in the first place.
fn shutdown_modern() {
    if let Some(w) = WORKER.lock().unwrap().take() {
        w.stop.store(true, Ordering::Release);
        w.signal.send(Cmd::Stop);
    }
}

fn invoke_modern(id: u64, context: bool) {
    ensure();
    crate::genie::log(&format!("tray uia: queue invoke id={id} context={context}"));
    if let Some(w) = WORKER.lock().unwrap().as_ref() {
        w.signal.send(Cmd::Invoke(id, context));
    }
}

fn ensure() {
    let mut g = WORKER.lock().unwrap();
    if g.is_some() {
        return;
    }
    let (tx, rx) = mpsc::sync_channel(32);
    let signal = Signal { tx, pending: Arc::new(AtomicBool::new(false)) };
    let stop = Arc::new(AtomicBool::new(false));
    let worker_signal = signal.clone();
    let worker_stop = stop.clone();
    if std::thread::Builder::new().name("tray-icons".into()).spawn(move || run(rx, worker_signal, worker_stop)).is_ok() {
        *g = Some(Worker { signal, stop });
    }
}

fn run(rx: Receiver<Cmd>, signal: Signal, stop: Arc<AtomicBool>) {
    // UIA and WIC both belong to this thread. MTA so the structure-changed handler can post without a pump.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut client: Option<Client> = None;
    let mut notify: isize = 0;
    let mut pending: Option<(u64, bool)> = None;
    let mut old = icons();
    let mut retry = Duration::from_secs(1);
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let wait = if notify != 0 { Duration::from_millis(1500) } else { Duration::from_secs(60) };
        let first = match rx.recv_timeout(wait) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // Coalesce a burst (open + refresh + structure event) into one scan, but never drop a click.
        let mut cmd = first;
        loop {
            match cmd {
                Some(Cmd::Stop) | None if stop.load(Ordering::Acquire) => {}
                Some(Cmd::Stop) => {
                    stop.store(true, Ordering::Release);
                }
                Some(Cmd::Attach(h)) => notify = h,
                Some(Cmd::Invoke(id, ctx)) => {
                    crate::genie::log(&format!("tray uia: worker got invoke id={id} context={ctx}"));
                    pending = Some((id, ctx));
                }
                Some(Cmd::Refresh) | None => {}
            }
            if stop.load(Ordering::Acquire) {
                break;
            }
            match rx.try_recv() {
                Ok(next) => cmd = Some(next),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    stop.store(true, Ordering::Release);
                    break;
                }
            }
        }
        if stop.load(Ordering::Acquire) {
            break;
        }
        if client.is_none() {
            match Client::new(signal.clone()) {
                Ok(c) => client = Some(c),
                Err(_) => {
                    // Explorer may still be starting, or its tray provider is busy: back off and retry on the
                    // next refresh instead of spinning.
                    std::thread::sleep(retry);
                    retry = (retry * 2).min(Duration::from_secs(15));
                    continue;
                }
            }
            retry = Duration::from_secs(1);
        }
        let Some(c) = client.as_mut() else { continue };
        signal.pending.store(false, Ordering::Release);
        let asked = pending;
        match scan(c, asked, &old) {
            Some(next) => {
                // The click was delivered (or the icon is genuinely gone): do not repeat it on the next scan.
                pending = None;
                let changed = next.len() != old.len()
                    || next.iter().zip(old.iter()).any(|(a, b)| a.id != b.id || a.name != b.name || !Arc::ptr_eq(&a.image, &b.image));
                if changed {
                    if let Ok(mut s) = SNAP.lock() {
                        *s = Some(Arc::new(next.clone()));
                    }
                    old = Arc::new(next);
                    post_data(notify);
                }
            }
            None => {
                // A stale root (Explorer restarted) or a provider that timed out: reconnect on the next scan,
                // keeping a pending click so it still lands once the provider is back.
                if let Some((id, _)) = asked {
                    crate::genie::log(&format!("tray uia: scan failed while invoking id={id}; will retry"));
                }
                client = None;
            }
        }
    }
    drop(client);
    unsafe {
        CoUninitialize();
    }
}

fn scan(client: &mut Client, invoke: Option<(u64, bool)>, old: &[Icon]) -> Option<Vec<Icon>> {
    let records = registry::records();
    if records.is_empty() {
        diag(&format!("tray uia: records=0 key={}", registry::key_exists()));
        return Some(Vec::new());
    }
    let owners = registry::owners(&records);
    let buttons = match client.buttons() {
        Ok(buttons) => buttons,
        Err(error) => {
            diag(&format!("tray uia: records={} buttons failed {:?}", records.len(), error.code()));
            return None;
        }
    };
    let mut skipped_png = 0usize;
    let mut skipped_image = 0usize;
    let mut fallback_icons = 0usize;
    let mut invoked = false;
    let pngs: HashMap<u64, Vec<u8>> = records.iter().filter_map(|r| registry::snapshot(r.id).map(|p| (r.id, p))).collect();
    let mut hashes: HashMap<u64, usize> = HashMap::new();
    for png in pngs.values() {
        *hashes.entry(digest(png)).or_default() += 1;
    }
    let mut used_buttons: std::collections::HashSet<String> = std::collections::HashSet::new();
    let locations: Vec<(u64, RECT)> = records
        .iter()
        .filter_map(|r| registry::location(r, &owners).map(|rect| (r.id, rect)))
        .collect();
    let cached = BIND.lock().unwrap().clone().unwrap_or_default();
    let mut next_bind = HashMap::new();
    let mut bind_line = String::new();
    let mut out = Vec::new();
    for record in &records {
        let rect = locations.iter().find(|(id, _)| *id == record.id).map(|(_, r)| *r);
        // Prefer the UIA button this record was bound to before. A RuntimeId follows the button when the
        // taskbar reorders or slides; rectangles can shift between the registry query and the UIA snapshot and
        // bind an icon to its neighbour. A transient Shell_NotifyIconGetRect failure must not drop the icon.
        let previous = cached.get(&record.id).filter(|b| !b.runtime.is_empty()).and_then(|b| {
            // Trust the RuntimeId only while the button still carries the same accessible name, or still
            // occupies the registry rect. A recycled peer that moved to another app fails both checks.
            buttons.iter().find(|btn| {
                btn.runtime_id == b.runtime
                    && match rect {
                        Some(rect) => btn.name == b.name || contains(btn.rect, rect),
                        None => btn.name == b.name,
                    }
            })
        });
        let button = match previous {
            Some(button) => button,
            None => {
                let Some(rect) = rect else { continue };
                let mut matches = buttons.iter().filter(|b| contains(b.rect, rect));
                let Some(button) = matches.next() else { continue };
                if matches.next().is_some() {
                    continue;
                }
                // Never paint two cached records for one live button, and never guess which app a click belongs to.
                if locations.iter().filter(|(_, r)| contains(button.rect, *r)).count() != 1 {
                    continue;
                }
                button
            }
        };
        let identity = if !button.runtime_id.is_empty() {
            format!("r:{:?}", button.runtime_id)
        } else {
            format!("n:{}:{},{}", button.name, button.rect.left, button.rect.top)
        };
        if !used_buttons.insert(identity) {
            continue;
        }
        if !button.runtime_id.is_empty() {
            next_bind.insert(record.id, Bound { runtime: button.runtime_id.clone(), name: button.name.clone() });
        }
        if bind_line.len() < 900 {
            let exe = record.executable.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let png = pngs.get(&record.id).map(|p| format!("{:08x}", digest(p) as u32)).unwrap_or_else(|| "none".into());
            bind_line.push_str(&format!("{}:{}#{}->{}{};", record.id, exe, png, button.name, if previous.is_some() { "*" } else { "" }));
        }
        if let Some((id, context)) = invoke {
            if id == record.id {
                invoked = true;
                crate::genie::log(&format!("tray uia: invoking id={id} name='{}' context={context}", button.name));
                match Client::invoke(button, context) {
                    Ok(()) => {
                        crate::genie::log(&format!("tray uia: invoke id={id} returned ok"));
                        // Explorer's Invoke does not always bring the app to the foreground. After a left click,
                        // give it a moment to create/show its window, then activate it by executable path.
                        if !context {
                            if let Some(exe) = record.executable.clone() {
                                let name = exe.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
                                if name != "explorer.exe" && name != "applicationframehost.exe" {
                                    std::thread::spawn(move || {
                                        // A slow Electron app may need a few hundred ms to show its window.
                                        for _ in 0..4 {
                                            std::thread::sleep(Duration::from_millis(120));
                                            if crate::shell::activate_exe(&exe) {
                                                crate::genie::log(&format!("tray uia: activated {}", exe.display()));
                                                break;
                                            }
                                        }
                                    });
                                }
                            }
                        }
                    }
                    Err(error) => crate::genie::log(&format!("tray uia: invoke id={id} failed ({:?})", error.code())),
                }
            }
        }
        let png = pngs.get(&record.id);
        if png.is_none() {
            skipped_png += 1;
        }
        let system = record
            .executable
            .as_ref()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("explorer.exe"));
        let unique = png.is_some_and(|p| hashes.get(&digest(p)).copied().unwrap_or(0) == 1);
        let mut from_registry = None;
        // System icons (volume/network/battery) may share Explorer's snapshot; they are better than three
        // identical Explorer logos, so decode them even when the hash is not unique.
        if unique || system {
            if let Some(png) = png {
                let previous = old.iter().find(|i| i.id == record.id && i.png.as_ref() == png.as_slice());
                from_registry = previous.map(|i| i.image.clone()).or_else(|| crate::gfx::image_bytes(png, 64).map(Arc::new));
            }
        }
        let mut image = from_registry.filter(|pm| visible(pm));
        if image.is_none() {
            image = exe_icon(record.executable.as_deref());
            if image.is_some() {
                fallback_icons += 1;
            }
        }
        let Some(image) = image else {
            skipped_image += 1;
            continue;
        };
        out.push((
            // The live UIA button is the source of truth for order; the registry rect can be one cell stale.
            button.rect.left,
            Icon {
                id: record.id,
                name: button.name.clone(),
                image,
                system,
                png: if unique || system {
                    let png = png.unwrap();
                    old.iter().find(|i| i.id == record.id && i.png.as_ref() == png.as_slice()).map_or_else(|| Arc::from(png.clone()), |i| i.png.clone())
                } else {
                    Arc::from([])
                },
            },
        ));
    }
    if let Some((id, _)) = invoke {
        if !invoked {
            crate::genie::log(&format!(
                "tray uia: invoke id={id} not bound (records={} buttons={} located={})",
                records.len(),
                buttons.len(),
                locations.len()
            ));
        }
    }
    if out.is_empty() {
        diag(&format!(
            "tray uia: records={} buttons={} located={} skipped_png={} skipped_image={} exe_fallback={}",
            records.len(),
            buttons.len(),
            locations.len(),
            skipped_png,
            skipped_image,
            fallback_icons
        ));
    } else {
        diag(&format!("tray uia: records={} buttons={} located={} icons={}", records.len(), buttons.len(), locations.len(), out.len()));
    }
    *BIND.lock().unwrap() = Some(next_bind);
    if !bind_line.is_empty() {
        bind_log(bind_line);
    }
    out.sort_by_key(|(left, _)| *left);
    Some(out.into_iter().map(|(_, icon)| icon).collect())
}

// ---------------------------------------------------------------- UI Automation

#[implement(IUIAutomationStructureChangedEventHandler)]
struct Changed(Signal);
impl IUIAutomationStructureChangedEventHandler_Impl for Changed_Impl {
    fn HandleStructureChangedEvent(
        &self,
        _: Option<&IUIAutomationElement>,
        _: StructureChangeType,
        _: *const windows::Win32::System::Com::SAFEARRAY,
    ) -> windows::core::Result<()> {
        self.0.refresh();
        Ok(())
    }
}

struct Client {
    automation: IUIAutomation2,
    root: Option<IUIAutomationElement>,
    event_root: Option<IUIAutomationElement>,
    handler: IUIAutomationStructureChangedEventHandler,
}

struct Button {
    element: IUIAutomationElement,
    rect: RECT,
    name: String,
    runtime_id: Vec<i32>,
}

impl Client {
    fn new(sender: Signal) -> windows::core::Result<Self> {
        // SAFETY: The caller owns this MTA; every object stays on it until Drop.
        unsafe {
            let automation: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            // A wedged provider must not hold the tray worker forever: the worker is off the UI thread, but
            // a scan that never returns would also never pick up the next click.
            let _ = automation.SetConnectionTimeout(800);
            let _ = automation.SetTransactionTimeout(800);
            let _ = automation.SetAutoSetFocus(false);
            Ok(Self { automation, root: None, event_root: None, handler: Changed(sender).into() })
        }
    }

    fn connect(&mut self) -> windows::core::Result<IUIAutomationElement> {
        if let Some(root) = &self.root {
            return Ok(root.clone());
        }
        unsafe extern "system" fn child(window: HWND, data: LPARAM) -> BOOL {
            let result = &mut *(data.0 as *mut Vec<isize>);
            let mut class = [0u16; 128];
            // SAFETY: Fixed class-name buffer; EnumChildWindows supplies the HWND.
            let len = GetClassNameW(window, &mut class) as usize;
            if matches!(
                String::from_utf16_lossy(&class[..len]).as_str(),
                "Windows.UI.Composition.DesktopWindowContentBridge" | "Windows.UI.Input.InputSite.WindowClass"
            ) {
                result.push(window.0 as isize);
            }
            (result.len() < 8).into()
        }
        // SAFETY: Read-only traversal. The bridge exposes the real tray buttons even when Shell_TrayWnd itself
        // only exposes its legacy, empty accessibility tree.
        unsafe {
            let taskbar = match FindWindowW(w!("Shell_TrayWnd"), None) {
                Ok(h) => h,
                Err(error) => {
                    diag(&format!("tray uia: no Shell_TrayWnd ({:?})", error.code()));
                    return Err(error);
                }
            };
            let mut bridges = Vec::<isize>::new();
            let _ = EnumChildWindows(taskbar, Some(child), LPARAM((&raw mut bridges) as isize));
            if bridges.is_empty() {
                bridges.push(taskbar.0 as isize);
            }
            let condition = self.automation.CreateOrCondition(
                &self.automation.CreatePropertyCondition(UIA_AutomationIdPropertyId, &"SystemTrayIcon".into())?,
                &self.automation.CreatePropertyCondition(UIA_AutomationIdPropertyId, &"NotifyItemIcon".into())?,
            )?;
            // Shell builds can have several XAML bridges. Attach to the tray's actual provider rather than an
            // empty search/task-list root.
            let n_bridges = bridges.len();
            let root = bridges
                .into_iter()
                .find_map(|handle| {
                    let root = self.automation.ElementFromHandle(HWND(handle as _)).ok()?;
                    root.FindFirst(TreeScope_Descendants, &condition).ok()?;
                    Some(root)
                })
                .ok_or_else(|| {
                    diag(&format!("tray uia: no tray root (bridges={})", n_bridges));
                    windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL)
                })?;
            // The XAML bridge is a query fragment, not the event tree's owner. Subscribe through Shell's HWND
            // root so removal events are in scope.
            let event_root = self.automation.ElementFromHandle(taskbar)?;
            if let Err(error) = self.automation.AddStructureChangedEventHandler(&event_root, TreeScope_Subtree, None, &self.handler) {
                diag(&format!("tray uia: structure handler failed ({:?})", error.code()));
                return Err(error);
            }
            self.event_root = Some(event_root);
            self.root = Some(root.clone());
            Ok(root)
        }
    }

    fn buttons(&mut self) -> windows::core::Result<Vec<Button>> {
        let root = self.connect()?;
        // SAFETY: Batched property cache avoids one cross-process call per property.
        let result = (|| unsafe {
            let cache = self.automation.CreateCacheRequest()?;
            for property in [UIA_AutomationIdPropertyId, UIA_NamePropertyId, UIA_BoundingRectanglePropertyId, UIA_IsEnabledPropertyId] {
                cache.AddProperty(property)?;
            }
            let condition = self.automation.CreatePropertyCondition(UIA_AutomationIdPropertyId, &"NotifyItemIcon".into())?;
            let nodes = root.FindAllBuildCache(TreeScope_Descendants, &condition, &cache)?;
            let mut buttons = Vec::new();
            for index in 0..nodes.Length()?.min(64) {
                let element = nodes.GetElement(index)?;
                if !element.CachedIsEnabled()?.as_bool() {
                    continue;
                }
                // An image alone is not an actionable notification icon.
                if element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).is_err() {
                    continue;
                }
                buttons.push(Button {
                    rect: element.CachedBoundingRectangle()?,
                    name: element.CachedName()?.to_string(),
                    runtime_id: runtime_id_of(&element).unwrap_or_default(),
                    element,
                });
            }
            Ok(buttons)
        })();
        if result.is_err() {
            self.disconnect();
        }
        result
    }

    fn invoke(button: &Button, context: bool) -> windows::core::Result<()> {
        // SAFETY: Only the real, currently bound button is invoked. No fabricated callback message, keyboard
        // focus change or Explorer memory access.
        unsafe {
            if context {
                button.element.cast::<IUIAutomationElement3>()?.ShowContextMenu()
            } else {
                button.element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)?.Invoke()
            }
        }
    }

    fn disconnect(&mut self) {
        // SAFETY: Registrations and COM objects belong to this MTA.
        unsafe {
            if let Some(root) = self.event_root.take() {
                let _ = self.automation.RemoveStructureChangedEventHandler(&root, &self.handler);
            }
        }
        self.root = None;
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.disconnect();
    }
}

unsafe fn runtime_id_of(el: &IUIAutomationElement) -> Option<Vec<i32>> {
    let psa = el.GetRuntimeId().ok()?;
    if psa.is_null() {
        return None;
    }
    let lo = SafeArrayGetLBound(psa, 1).ok()?;
    let hi = SafeArrayGetUBound(psa, 1).ok()?;
    let mut id = Vec::new();
    for index in lo..=hi {
        let mut value = 0i32;
        if SafeArrayGetElement(psa, &index, &mut value as *mut i32 as *mut _).is_ok() {
            id.push(value);
        }
    }
    let _ = SafeArrayDestroy(psa);
    Some(id)
}

/// Native icon bounds must match exactly one current tray button, tolerating small rounding/layout shifts
/// (Windows 11 26H2 reports Shell_NotifyIconGetRect shifted 1 px left of UIA's NotifyItemIcon).
fn contains(button: RECT, icon: RECT) -> bool {
    const SLOP: i64 = 4;
    if icon.right <= icon.left || icon.bottom <= icon.top || button.right <= button.left || button.bottom <= button.top {
        return false;
    }
    let bl = i64::from(button.left);
    let bt = i64::from(button.top);
    let br = i64::from(button.right);
    let bb = i64::from(button.bottom);
    let il = i64::from(icon.left);
    let it = i64::from(icon.top);
    let ir = i64::from(icon.right);
    let ib = i64::from(icon.bottom);
    let cx = il + (ir - il) / 2;
    let cy = it + (ib - it) / 2;
    bl <= cx && cx < br && bt <= cy && cy < bb && il >= bl - SLOP && it >= bt - SLOP && ir <= br + SLOP && ib <= bb + SLOP
}

// ---------------------------------------------------------------- NotifyIconSettings

mod registry {
    use super::*;

    pub const PATH: PCWSTR = w!("Control Panel\\NotifyIconSettings");

    fn path_key(path: &Path) -> PathBuf {
        let path = path.to_string_lossy().replace('/', "\\");
        let normalized = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else {
            path.strip_prefix(r"\\?\").or_else(|| path.strip_prefix(r"\??\")).unwrap_or(&path).to_owned()
        };
        PathBuf::from(normalized.to_lowercase())
    }

    pub struct Record {
        pub id: u64,
        pub guid: Option<GUID>,
        pub uid: Option<u32>,
        pub executable: Option<PathBuf>,
    }

    struct Key(HKEY);
    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: This key was opened by us and has a single owner.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }

    /// windows-core 0.58's GUID::from(&str) panics on malformed input, and this string comes from the
    /// registry. Validate the shape first so one bad value cannot kill the tray worker.
    fn parse_guid(s: &str) -> Option<GUID> {
        let s = s.trim_matches(['{', '}']);
        if s.len() != 36 {
            return None;
        }
        if !s.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        }) {
            return None;
        }
        Some(GUID::from(s))
    }

    fn value(key: HKEY, name: PCWSTR, kind: REG_ROUTINE_FLAGS, limit: usize) -> Option<Vec<u8>> {
        let mut size = 0;
        // SAFETY: First obtain the required size, then supply a bounded buffer.
        unsafe {
            RegGetValueW(key, None, name, kind, None, None, Some(&mut size)).ok().ok()?;
            if size as usize > limit {
                return None;
            }
            let mut bytes = vec![0; size as usize];
            RegGetValueW(key, None, name, kind, None, Some(bytes.as_mut_ptr().cast()), Some(&mut size)).ok().ok()?;
            bytes.truncate(size as usize);
            Some(bytes)
        }
    }
    fn number(key: HKEY, name: PCWSTR) -> Option<u32> {
        Some(u32::from_le_bytes(value(key, name, RRF_RT_REG_DWORD, 4)?.try_into().ok()?))
    }
    fn text(key: HKEY, name: PCWSTR) -> Option<String> {
        let data = value(key, name, RRF_RT_REG_SZ, 65536)?;
        let units: Vec<_> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|v| u16::from_le_bytes([v[0], v[1]]))
            .take_while(|v| *v != 0)
            .collect();
        String::from_utf16(&units).ok()
    }
    fn executable(text: String) -> Option<PathBuf> {
        if text.starts_with('{') {
            let end = text.find('}')?;
            let guid = parse_guid(&text[1..end])?;
            // SAFETY: The known folder API allocates a string released below.
            let prefix = unsafe {
                let path = windows::Win32::UI::Shell::SHGetKnownFolderPath(&guid, windows::Win32::UI::Shell::KF_FLAG_DEFAULT, None).ok()?;
                let result = path.to_string().ok();
                windows::Win32::System::Com::CoTaskMemFree(Some(path.0.cast()));
                result?
            };
            Some(PathBuf::from(prefix).join(text[end + 1..].trim_start_matches(['\\', '/'])))
        } else {
            Some(PathBuf::from(text))
        }
    }

    pub fn key_exists() -> bool {
        let mut root = HKEY::default();
        // SAFETY: Read-only key probe; closed immediately.
        unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, PATH, 0, KEY_READ, &mut root).is_err() {
                return false;
            }
            let _ = RegCloseKey(root);
            true
        }
    }

    pub fn records() -> Vec<Record> {
        let mut root = HKEY::default();
        // SAFETY: Keys are read only, bounded, and closed by Key.
        unsafe {
            if RegOpenKeyExW(HKEY_CURRENT_USER, PATH, 0, KEY_READ, &mut root).is_err() {
                return Vec::new();
            }
            let root = Key(root);
            let mut records = Vec::new();
            for index in 0..4096 {
                let mut name = [0u16; 256];
                let mut len = name.len() as u32;
                if RegEnumKeyExW(root.0, index, PWSTR(name.as_mut_ptr()), &mut len, None, PWSTR::null(), None, None).is_err() {
                    break;
                }
                let Ok(id) = String::from_utf16_lossy(&name[..len as usize]).parse() else { continue };
                let mut key = HKEY::default();
                if RegOpenKeyExW(root.0, PCWSTR(name.as_ptr()), 0, KEY_READ, &mut key).is_err() {
                    continue;
                }
                let key = Key(key);
                // Visibility comes from the live tray tree, not this historical preference: Windows' own
                // default-visible icons can omit it.
                records.push(Record {
                    id,
                    guid: text(key.0, w!("IconGuid")).and_then(|s| parse_guid(&s)).filter(|g| *g != GUID::zeroed()),
                    uid: number(key.0, w!("UID")),
                    executable: text(key.0, w!("ExecutablePath")).and_then(executable),
                });
                if records.len() == 512 {
                    break;
                }
            }
            records
        }
    }

    /// The cached PNG Explorer writes for this icon. Never a live HICON, so nothing is asked of the app.
    pub fn snapshot(id: u64) -> Option<Vec<u8>> {
        let path: Vec<_> = format!("Control Panel\\NotifyIconSettings\\{id}\0").encode_utf16().collect();
        let mut key = HKEY::default();
        // SAFETY: Numeric identity and read-only access.
        unsafe {
            RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(path.as_ptr()), 0, KEY_READ, &mut key).ok().ok()?;
        }
        let key = Key(key);
        value(key.0, w!("IconSnapshot"), RRF_RT_REG_BINARY, 256 * 1024)
    }

    /// Legacy icons use (callback HWND, UID). Enumerate local handles, never read another process' memory.
    /// Message-only windows are common for tray apps.
    pub fn owners(records: &[Record]) -> HashMap<PathBuf, Vec<isize>> {
        if !records.iter().any(|r| r.guid.is_none() && r.uid.is_some()) {
            return HashMap::new();
        }
        unsafe extern "system" fn collect(window: HWND, data: LPARAM) -> BOOL {
            let list = &mut *(data.0 as *mut Vec<isize>);
            list.push(window.0 as isize);
            (list.len() < 4096).into()
        }
        let mut windows = Vec::new();
        // SAFETY: The callback borrows our vector only for this synchronous call.
        unsafe {
            let _ = EnumWindows(Some(collect), LPARAM((&raw mut windows) as isize));
            let mut previous = HWND::default();
            while windows.len() < 4096 {
                let Ok(window) = FindWindowExW(HWND_MESSAGE, previous, None, None) else { break };
                windows.push(window.0 as isize);
                previous = window;
            }
        }
        // A fresh map per scan. A global pid -> path cache looked faster, but a recycled pid then mapped the
        // record to a different process' window and Shell_NotifyIconGetRect could bind the icon to its neighbour.
        let mut paths = HashMap::<u32, Option<PathBuf>>::new();
        let mut found = HashMap::<PathBuf, Vec<isize>>::new();
        for handle in windows {
            let mut pid = 0;
            // SAFETY: Read-only identity query.
            unsafe {
                GetWindowThreadProcessId(HWND(handle as _), Some(&mut pid));
            }
            let path = paths.entry(pid).or_insert_with(|| {
                if pid == 0 {
                    return None;
                }
                // SAFETY: Query-only process handle; no activation, messages or memory reads.
                unsafe {
                    OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok().and_then(|process| {
                        let mut buffer = [0u16; 32768];
                        let mut len = buffer.len() as u32;
                        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut len).is_ok();
                        let _ = CloseHandle(process);
                        ok.then(|| path_key(Path::new(&String::from_utf16_lossy(&buffer[..len as usize]))))
                    })
                }
            });
            let Some(path) = path.as_ref() else { continue };
            if records.iter().any(|r| r.guid.is_none() && r.executable.as_ref().is_some_and(|p| path_key(p) == *path)) {
                let handles = found.entry(path.clone()).or_default();
                if handles.len() < 128 {
                    handles.push(handle);
                }
            }
        }
        found
    }

    pub fn location(record: &Record, owners: &HashMap<PathBuf, Vec<isize>>) -> Option<RECT> {
        let mut identifier = NOTIFYICONIDENTIFIER {
            cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
            ..Default::default()
        };
        if let Some(guid) = record.guid {
            identifier.guidItem = guid;
            // SAFETY: Shell validates a documented GUID identity without invoking the app.
            return unsafe { Shell_NotifyIconGetRect(&identifier).ok() };
        }
        identifier.uID = record.uid?;
        let path = path_key(record.executable.as_ref()?);
        for window in owners.get(&path)? {
            identifier.hWnd = HWND(*window as _);
            // SAFETY: Exact executable + HWND + UID, not tooltip or basename guessing.
            if let Ok(rect) = unsafe { Shell_NotifyIconGetRect(&identifier) } {
                return Some(rect);
            }
        }
        None
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn malformed_guids_are_rejected_without_panicking() {
            assert!(parse_guid("nope").is_none());
            assert!(parse_guid("{not-a-guid}").is_none());
            assert!(parse_guid("{00000000-0000-0000-0000-000000000000}").is_some());
        }

        #[test]
        fn extended_paths_match_without_a_filesystem_query() {
            assert!(path_key(Path::new(r"\\?\C:\Apps\Client.exe")) == path_key(Path::new("c:/apps/client.EXE")));
            assert!(path_key(Path::new(r"\\?\UNC\server\apps\client.exe")) == path_key(Path::new(r"\\SERVER\Apps\Client.exe")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "reads the live notification area through UIA on the signed-in desktop"]
    fn live_uia_tray_icons() {
        // Best run with MacDock closed: the taskbar is visible, so this isolates registry + UIA binding from
        // the taskbar-hiding path. cargo test tray::tests::live_uia_tray_icons -- --ignored --nocapture
        use std::time::{Duration, Instant};
        start_modern(0);
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(8) {
            let icons = icons();
            if !icons.is_empty() {
                println!("{} UIA tray icons: {:?}", icons.len(), icons.iter().map(|i| &i.name).collect::<Vec<_>>());
                shutdown_modern();
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        shutdown_modern();
        panic!("no UIA tray icon bound (see genie.log for tray uia: lines)");
    }

    #[test]
    #[ignore = "reads the live notification area on the signed-in desktop"]
    fn live_tray_icons_bind_to_explorer() {
        // Run on a real desktop: cargo test tray::tests::live_tray_icons_bind_to_explorer -- --ignored --nocapture
        use std::time::{Duration, Instant};
        start(0);
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(8) {
            let icons = icons();
            if !icons.is_empty() {
                println!("{} live tray icons: {:?}", icons.len(), icons.iter().map(|i| &i.name).collect::<Vec<_>>());
                shutdown();
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        shutdown();
        panic!("no tray icon bound to a live accessible button");
    }

    #[test]
    fn hidden_zero_bounds_never_match_a_live_button() {
        let button = RECT { left: -40, top: -20, right: 20, bottom: 20 };
        assert!(!contains(button, RECT::default()));
    }

    #[test]
    fn nearby_icon_cannot_activate_another_button() {
        let button = RECT { left: 100, top: 800, right: 140, bottom: 840 };
        let neighbor = RECT { left: 140, top: 800, right: 180, bottom: 840 };
        assert!(!contains(button, neighbor));
    }

    #[test]
    fn tolerates_one_pixel_offset_without_matching_neighbor() {
        let first = RECT { left: 2089, top: 1598, right: 2137, bottom: 1670 };
        let second = RECT { left: 2137, top: 1598, right: 2185, bottom: 1670 };
        let first_icon = RECT { left: 2088, top: 1598, right: 2136, bottom: 1670 };
        let second_icon = RECT { left: 2136, top: 1598, right: 2184, bottom: 1670 };
        assert!(contains(first, first_icon));
        assert!(!contains(second, first_icon));
        assert!(contains(second, second_icon));
        assert!(!contains(first, second_icon));
    }
}
