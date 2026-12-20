//! Shell glue: app windows, process identity, display names, icons, launching and activation.
//! A port of Shell.cs, same rules for which windows count as apps.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;

use tiny_skia::{IntSize, Pixmap};
use windows::core::{Interface, BSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{DeleteObject, GetObjectW, BITMAP, HBITMAP};
use windows::Win32::Storage::EnhancedStorage::{PKEY_AppUserModel_ID, PKEY_AppUserModel_RelaunchCommand, PKEY_Link_TargetParsingPath};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, AttachThreadInput,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT};
use windows::Win32::UI::Shell::PropertiesSystem::{
    IPropertyStore, SHGetPropertyStoreForWindow, SHGetPropertyStoreFromParsingName, GPS_DEFAULT, PROPERTYKEY,
};
use windows::Win32::UI::Shell::{
    IExtractIconW, IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, ShellExecuteW, BHID_SFUIObject,
    SIGDN_NORMALDISPLAY, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::*;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

pub fn eq_ic(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

// ------------------------------------------------------------------ property stores

fn read_string(ps: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let pv = ps.GetValue(key).ok()?;
        let s = BSTR::try_from(&pv).ok()?.to_string();
        (!s.is_empty()).then_some(s)
    }
}

fn store_string(parsing: &str, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let w = wide(parsing);
        let ps: IPropertyStore = SHGetPropertyStoreFromParsingName(PCWSTR(w.as_ptr()), None, GPS_DEFAULT).ok()?;
        read_string(&ps, key)
    }
}

pub fn link_target(parsing: &str) -> Option<String> {
    store_string(parsing, &PKEY_Link_TargetParsingPath)
}
pub fn item_aumid(parsing: &str) -> Option<String> {
    store_string(parsing, &PKEY_AppUserModel_ID)
}

/// Extract Chromium's explicitly selected profile directory from launch arguments.
fn profile_directory(args: &str) -> Option<String> {
    let mut args = args.trim().chars().peekable();
    while args.peek().is_some() {
        while args.peek().is_some_and(|c| c.is_whitespace()) { args.next(); }
        let mut token = String::new();
        let mut quote = None;
        while let Some(&c) = args.peek() {
            if let Some(q) = quote {
                args.next();
                if c == q { quote = None; } else { token.push(c); }
            } else if c == '"' || c == '\'' {
                quote = Some(c);
                args.next();
            } else if c.is_whitespace() {
                break;
            } else {
                token.push(c);
                args.next();
            }
        }
        if let Some((key, value)) = token.split_once('=') {
            if key.eq_ignore_ascii_case("--profile-directory") && !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod profile_argument_tests {
    #[test]
    fn extracts_chromium_profile_argument() {
        assert_eq!(super::profile_directory(r#"--profile-directory="Profile 1" --no-first-run"#).as_deref(), Some("Profile 1"));
        assert_eq!(super::profile_directory("--profile-directory=Default").as_deref(), Some("Default"));
        assert_eq!(super::profile_directory("--incognito").as_deref(), None);
    }
}

/// Read a shortcut's app identity and browser profile, if explicitly set in its arguments.
pub fn shortcut_identity(parsing: &str) -> (Option<String>, Option<String>) {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    unsafe {
        let Ok(link) = CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER) else {
            return (None, None);
        };
        let w = wide(parsing);
        let Ok(persist) = link.cast::<windows::Win32::System::Com::IPersistFile>() else {
            return (None, None);
        };
        if persist.Load(PCWSTR(w.as_ptr()), windows::Win32::System::Com::STGM_READ).is_err() {
            return (None, None);
        }
        let aumid = link.cast::<IPropertyStore>().ok().and_then(|store| read_string(&store, &PKEY_AppUserModel_ID));
        let mut args = [0u16; 2048];
        let args = link.GetArguments(&mut args).ok().map(|_| from_wide(&args));
        (aumid, args.as_deref().and_then(profile_directory))
    }
}

pub fn window_identity(h: HWND) -> (Option<String>, Option<String>) {
    unsafe {
        let Ok(ps) = SHGetPropertyStoreForWindow::<_, IPropertyStore>(h) else { return (None, None) };
        (read_string(&ps, &PKEY_AppUserModel_ID), read_string(&ps, &PKEY_AppUserModel_RelaunchCommand))
    }
}

pub fn window_aumid(h: HWND) -> Option<String> {
    window_identity(h).0
}

pub fn display_name(parsing: &str) -> Option<String> {
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        let p = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s.filter(|s| !s.trim().is_empty())
    }
}

// ------------------------------------------------------------------ icons

/// The shell's own icon for anything parseable (shell:AppsFolder\…, .lnk, .exe), as premultiplied BGRA.
/// Shrunk to `max_px` so the cache holds what is drawn, not 256 px originals.
pub fn icon(parsing: &str, max_px: u32) -> Option<Pixmap> {
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        // Prefer native resources: the image factory can pad a small preview inside a bordered canvas.
        if let Some(pm) = resource_icon(&item, parsing, max_px) {
            return Some(pm);
        }
        let f: IShellItemImageFactory = item.cast().ok()?;
        let ask = if max_px > 128 { 256 } else { 128 };
        let hbm = f.GetImage(SIZE { cx: ask, cy: ask }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK).ok()?;
        let pm = hbitmap_pixels(hbm);
        let _ = DeleteObject(hbm);
        let pm = pm?;
        if pm.width() <= max_px {
            return Some(pm);
        }
        let mut small = Pixmap::new(max_px, max_px)?;
        let s = max_px as f32 / pm.width() as f32;
        small.draw_pixmap(
            0,
            0,
            pm.as_ref(),
            &tiny_skia::PixmapPaint { quality: tiny_skia::FilterQuality::Bicubic, ..Default::default() },
            tiny_skia::Transform::from_scale(s, s),
            None,
        );
        Some(small)
    }
}

/// Use a packaged logo or the icon group specified by the shell item.
unsafe fn resource_icon(item: &IShellItem, parsing: &str, max_px: u32) -> Option<Pixmap> {
    let x: IExtractIconW = item.BindToHandler(None, &BHID_SFUIObject).ok()?;
    let mut buf = [0u16; 1024];
    let (mut idx, mut flags) = (0i32, 0u32);
    x.GetIconLocation(0, &mut buf, &mut idx, &mut flags).ok()?;
    let loc = from_wide(&buf);
    let lower = loc.to_ascii_lowercase();
    if let Some(cut) = lower.rfind(".png").filter(|&i| {
        let suffix = &lower[i + 4..];
        suffix.is_empty() || suffix.starts_with('-')
    }) {
        return best_logo(&loc[..cut + 4], max_px).and_then(|p| crate::gfx::image_file(&p, max_px));
    }
    if !(lower.ends_with(".exe") || lower.ends_with(".dll") || lower.ends_with(".ico")) {
        return None;
    }
    // With GIL_NOTFILENAME the index can be a shell cache token. Only use group zero
    // when the returned location is the executable this item actually launches.
    if flags & windows::Win32::UI::Shell::GIL_NOTFILENAME != 0 {
        let target = parsing.strip_prefix(r"shell:AppsFolder\").unwrap_or(parsing);
        if !lower.ends_with(".exe") || !(loc.eq_ignore_ascii_case(target)
            || link_target(parsing).is_some_and(|exe| loc.eq_ignore_ascii_case(&exe))) {
            return None;
        }
        idx = 0;
    }
    let px = max_px.clamp(1, 256);
    let mut hicon = HICON::default();
    let result = windows::Win32::UI::Shell::SHDefExtractIconW(PCWSTR(buf.as_ptr()), idx, 0, Some(&mut hicon), None, px);
    if hicon.0.is_null() { return None; }
    let image = result.ok().ok().and_then(|_| crate::gfx::icon_pixmap(hicon, px));
    let _ = DestroyIcon(hicon);
    image
}

/// Pick the best MRT variant of `stem.png`: transparent ("unplated") target sizes first, then scales.
/// Prefers the smallest image at least `want` px wide, else the largest one there is.
fn best_logo(png: &str, want: u32) -> Option<String> {
    let path = std::path::Path::new(png);
    let dir = path.parent()?;
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    // nominal size from names like Square44x44Logo; plain logos are taken as 44
    let base: u32 = stem
        .find('x')
        .and_then(|i| {
            let d: String = stem[..i].chars().rev().take_while(|c| c.is_ascii_digit()).collect();
            d.chars().rev().collect::<String>().parse().ok()
        })
        .unwrap_or(44);
    let mut best: Option<(bool, bool, u32, String)> = None; // (big enough, unplated, size, path)
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let n = name.to_ascii_lowercase();
        if !n.ends_with(".png") || !(n.starts_with(&format!("{stem}.")) ) || n.contains("contrast") || n.contains("lightunplated") {
            continue;
        }
        let quals = n.get(stem.len() + 1..n.len() - 4).unwrap_or("");
        let num = |key: &str| -> Option<u32> {
            let i = quals.find(key)? + key.len();
            quals[i..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok()
        };
        let size = num("targetsize-").or_else(|| num("scale-").map(|s| base * s / 100)).unwrap_or(base);
        let unplated = quals.contains("unplated");
        let cand = (size >= want, unplated, size, e.path().to_string_lossy().to_string());
        let better = match &best {
            None => true,
            Some(b) => match (cand.0, b.0) {
                (true, false) => true,
                (false, true) => false,
                (true, true) => (cand.2, !cand.1) < (b.2, !b.1),
                (false, false) => (cand.2, cand.1) > (b.2, b.1),
            },
        };
        if better {
            best = Some(cand);
        }
    }
    best.map(|b| b.3)
}

/// The image factory hands back a premultiplied 32 bpp DIB, usually bottom-up.
unsafe fn hbitmap_pixels(hbm: HBITMAP) -> Option<Pixmap> {
    let mut bm = BITMAP::default();
    if GetObjectW(hbm, size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) == 0
        || bm.bmBits.is_null()
        || bm.bmBitsPixel != 32
    {
        return None;
    }
    let (w, h, stride) = (bm.bmWidth as usize, bm.bmHeight.unsigned_abs() as usize, bm.bmWidthBytes as usize);
    let mut v = vec![0u8; w * h * 4];
    let src = bm.bmBits as *const u8;
    for y in 0..h {
        let sy = if bm.bmHeight > 0 { h - 1 - y } else { y };
        std::ptr::copy_nonoverlapping(src.add(sy * stride), v.as_mut_ptr().add(y * w * 4), w * 4);
    }
    // some icons come back with colour above alpha; clamp so the premultiplied invariant holds
    for p in v.chunks_exact_mut(4) {
        let a = p[3];
        p[0] = p[0].min(a);
        p[1] = p[1].min(a);
        p[2] = p[2].min(a);
    }
    Pixmap::from_vec(v, IntSize::from_wh(w as u32, h as u32)?)
}

// ------------------------------------------------------------------ windows

#[derive(Clone)]
pub struct AppWindow {
    pub hwnd: HWND,
    pub pid: u32,
    pub exe: Option<String>,
    pub aumid: Option<String>,
    pub window_aumid: Option<String>,
    pub profile_directory: Option<String>,
    /// the command the window says starts another one like it (System.AppUserModel.RelaunchCommand)
    pub relaunch: Option<String>,
    pub title: String,
}

#[derive(Default)]
pub struct Shell {
    procs: HashMap<u32, (Option<String>, Option<String>)>,
    /// window_identity per window: (first seen, last asked, AUMID, relaunch command)
    idents: HashMap<isize, (std::time::Instant, std::time::Instant, Option<String>, Option<String>)>,
}

impl Shell {
    pub fn process_info(&mut self, pid: u32) -> (Option<String>, Option<String>) {
        if let Some(c) = self.procs.get(&pid) {
            return c.clone();
        }
        let mut r = (None, None);
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let mut buf = [0u16; 1024];
                let mut n = buf.len() as u32;
                if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).is_ok() {
                    r.0 = Some(from_wide(&buf[..n as usize]));
                }
                let mut ab = [0u16; 512];
                let mut len = ab.len() as u32;
                if GetApplicationUserModelId(h, &mut len, PWSTR(ab.as_mut_ptr())).is_ok() {
                    r.1 = Some(from_wide(&ab));
                }
                let _ = CloseHandle(h);
            }
        }
        self.procs.insert(pid, r.clone());
        r
    }

    /// Top-level windows that would get a taskbar button, in z-order (front first).
    pub fn app_windows(&mut self) -> Vec<AppWindow> {
        if self.procs.len() > 400 {
            self.procs.clear();
        }
        let now = std::time::Instant::now();
        let mut seen: Vec<isize> = Vec::new();
        let mut all: Vec<HWND> = Vec::new();
        unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> windows::Win32::Foundation::BOOL {
            (*(l.0 as *mut Vec<HWND>)).push(h);
            true.into()
        }
        unsafe {
            let _ = EnumWindows(Some(collect), LPARAM(&mut all as *mut _ as isize));
        }
        let me = unsafe { GetCurrentProcessId() };
        let mut out = Vec::new();
        let mut cls = [0u16; 256];
        for h in all {
            unsafe {
                if !IsWindowVisible(h).as_bool() {
                    continue;
                }
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
                let app_win = ex & WS_EX_APPWINDOW.0 != 0;
                let owned = GetWindow(h, GW_OWNER).map(|o| !o.is_invalid()).unwrap_or(false);
                if !app_win && (ex & WS_EX_TOOLWINDOW.0 != 0 || owned) {
                    continue;
                }
                let mut cloaked = 0u32;
                if DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut c_void, 4).is_ok() && cloaked != 0 {
                    continue;
                }
                let mut tb = [0u16; 512];
                let tn = GetWindowTextW(h, &mut tb);
                if tn <= 0 {
                    continue;
                }
                let title = String::from_utf16_lossy(&tb[..tn as usize]);
                let n = GetClassNameW(h, &mut cls) as usize;
                let class = String::from_utf16_lossy(&cls[..n]);
                if matches!(class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Windows.UI.Core.CoreWindow") {
                    continue;
                }
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut pid));
                if pid == me {
                    continue;
                }
                let (mut exe, paumid) = self.process_info(pid);
                let frame = class == "ApplicationFrameWindow";
                let (waumid, window_relaunch) = self.identity(h, now);
                seen.push(h.0 as isize);
                let mut aumid = waumid.clone().or(paumid);
                if frame {
                    // the real app lives in a child CoreWindow owned by another process
                    let mut inner = (pid, 0u32);
                    unsafe extern "system" fn child(c: HWND, l: LPARAM) -> windows::Win32::Foundation::BOOL {
                        let st = &mut *(l.0 as *mut (u32, u32));
                        let mut cp = 0u32;
                        GetWindowThreadProcessId(c, Some(&mut cp));
                        if cp != st.0 {
                            st.1 = cp;
                            return false.into();
                        }
                        true.into()
                    }
                    let _ = EnumChildWindows(h, Some(child), LPARAM(&mut inner as *mut _ as isize));
                    if inner.1 != 0 {
                        let ip = self.process_info(inner.1);
                        exe = ip.0;
                        aumid = aumid.or(ip.1);
                    }
                    if aumid.is_none() {
                        continue;
                    }
                }
                let profile_directory = window_relaunch.as_deref().and_then(profile_directory);
                out.push(AppWindow { hwnd: h, pid, exe, aumid, window_aumid: waumid, profile_directory, relaunch: window_relaunch, title });
            }
        }
        self.idents.retain(|k, _| seen.contains(k));
        out
    }

    /// window_identity, asked again only every few seconds once the window has settled (an app such as Chrome sets
    /// its per-profile AUMID just after the window appears) and never while the window's app is hung, since the
    /// lookup runs on the UI thread at every dock refresh.
    fn identity(&mut self, h: HWND, now: std::time::Instant) -> (Option<String>, Option<String>) {
        let key = h.0 as isize;
        if let Some(e) = self.idents.get(&key) {
            let young = now.duration_since(e.0).as_secs_f64() < 6.0;
            let fresh = now.duration_since(e.1).as_secs_f64() < 5.0;
            if (!young && fresh) || unsafe { IsHungAppWindow(h) }.as_bool() {
                return (e.2.clone(), e.3.clone());
            }
        } else if unsafe { IsHungAppWindow(h) }.as_bool() {
            return (None, None);
        }
        let (aumid, relaunch) = window_identity(h);
        let first = self.idents.get(&key).map_or(now, |e| e.0);
        self.idents.insert(key, (first, now, aumid.clone(), relaunch.clone()));
        (aumid, relaunch)
    }
}

/// Electron tray apps hide their main window instead of destroying it. Showing that HWND from outside, or firing
/// their tray "click" handler, still leaves the renderer frozen (SodaMusic became a still picture); only their
/// own "open" menu command fully restores it. NotifyIconHost, class `Electron_NotifyIconHostWindow`, takes
/// `WM_APP + 1`; `WM_RBUTTONDOWN` in LPARAM pops the context menu, whose first item is "open". Electron's menu is
/// a Chromium view rather than an HMENU, so pick that item with posted Down + Enter. The host's first icon id is
/// 3 (kBaseIconId 2 + the first id 1).
fn electron_tray_menu(pid: u32, target: HWND) -> bool {
    struct Find {
        pid: u32,
        host: Option<HWND>,
    }
    unsafe extern "system" fn find(h: HWND, l: LPARAM) -> BOOL {
        unsafe {
            let f = &mut *(l.0 as *mut Find);
            if f.host.is_none() {
                let mut p = 0u32;
                GetWindowThreadProcessId(h, Some(&mut p));
                if p == f.pid {
                    let mut cls = [0u16; 64];
                    let n = GetClassNameW(h, &mut cls) as usize;
                    if eq_ic(&String::from_utf16_lossy(&cls[..n]), "Electron_NotifyIconHostWindow") {
                        f.host = Some(h);
                    }
                }
            }
        }
        true.into()
    }
    let mut ctx = Find { pid, host: None };
    unsafe {
        let _ = EnumWindows(Some(find), LPARAM(&mut ctx as *mut _ as isize));
    }
    let Some(host) = ctx.host else { return false };
    if unsafe { PostMessageW(host, WM_APP + 1, WPARAM(3), LPARAM(WM_RBUTTONDOWN as isize)) }.is_err() {
        return false;
    }
    let mut menu = None;
    for _ in 0..50 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        let fg = unsafe { GetForegroundWindow() };
        if !fg.is_invalid() && fg != target && window_pid(fg) == pid {
            menu = Some(fg);
            break;
        }
    }
    let Some(menu) = menu else { return false };
    unsafe {
        let _ = PostMessageW(menu, WM_KEYDOWN, WPARAM(0x28), LPARAM(1));
    }
    std::thread::sleep(std::time::Duration::from_millis(80));
    unsafe {
        let _ = PostMessageW(menu, WM_KEYUP, WPARAM(0x28), LPARAM(0xC000_0001));
    }
    std::thread::sleep(std::time::Duration::from_millis(80));
    unsafe {
        let _ = PostMessageW(menu, WM_KEYDOWN, WPARAM(0x0D), LPARAM(1));
    }
    std::thread::sleep(std::time::Duration::from_millis(80));
    unsafe {
        let _ = PostMessageW(menu, WM_KEYUP, WPARAM(0x0D), LPARAM(0xC000_0001));
    }
    for _ in 0..150 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        if unsafe { IsWindowVisible(target) }.as_bool() {
            return true;
        }
    }
    false
}

/// A window the user closed with X while its app kept running (SodaMusic and other tray apps hide their main
/// window instead of destroying it). `app_windows` only sees visible windows, so the dock thinks the app is not
/// running and calls `launch`; a single-instance app only forwards that start to its own hidden window and shows
/// nothing. Find the hidden main window and show it instead — through Electron's tray menu when possible.
pub fn show_hidden_window(exe: &str) -> bool {
    let want = exe.rsplit(['\\', '/']).next().unwrap_or(exe);
    struct Best {
        h: HWND,
        area: i64,
    }
    struct Pick {
        want: String,
        best: Option<Best>,
    }
    unsafe extern "system" fn pick(h: HWND, l: LPARAM) -> windows::Win32::Foundation::BOOL {
        unsafe {
            if IsWindowVisible(h).as_bool() {
                return true.into();
            }
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
            if ex & WS_EX_TOOLWINDOW.0 != 0 {
                return true.into();
            }
            if GetWindow(h, GW_OWNER).map(|o| !o.is_invalid()).unwrap_or(false) {
                return true.into();
            }
            let mut cloaked = 0u32;
            if DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut c_void, 4).is_ok() && cloaked != 0 {
                return true.into();
            }
            let mut title = [0u16; 512];
            if GetWindowTextW(h, &mut title) <= 0 {
                return true.into();
            }
            let pid = window_pid(h);
            let ctx = &mut *(l.0 as *mut Pick);
            if pid == 0 || pid == GetCurrentProcessId() || !exe_name(pid).is_some_and(|n| eq_ic(&n, &ctx.want)) {
                return true.into();
            }
            let mut r = RECT::default();
            if GetWindowRect(h, &mut r).is_err() {
                return true.into();
            }
            let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
            if area <= 0 {
                return true.into();
            }
            if ctx.best.as_ref().map_or(true, |b| area > b.area) {
                ctx.best = Some(Best { h, area });
            }
        }
        true.into()
    }
    let mut pick_ctx = Pick { want: want.to_string(), best: None };
    unsafe {
        let _ = EnumWindows(Some(pick), LPARAM(&mut pick_ctx as *mut _ as isize));
    }
    let Some(Best { h, .. }) = pick_ctx.best else { return false };
    if electron_tray_menu(window_pid(h), h) {
        activate_restored(h);
        return true;
    }
    unsafe {
        let _ = if IsIconic(h).as_bool() { ShowWindowAsync(h, SW_RESTORE) } else { ShowWindowAsync(h, SW_SHOW) };
    }
    activate_restored(h);
    true
}

pub fn friendly_name(exe: Option<&str>, aumid: Option<&str>, fallback: &str) -> String {
    if let Some(a) = aumid {
        if let Some(n) = display_name(&format!("shell:AppsFolder\\{a}")) {
            return n;
        }
    }
    if let Some(e) = exe {
        if let Some(n) = display_name(e) {
            return n.trim_end_matches(".exe").to_string();
        }
        return std::path::Path::new(e).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    }
    fallback.to_string()
}

// ------------------------------------------------------------------ actions

pub fn launch(target: &str) {
    unsafe {
        let open = wide("open");
        if target.len() > 6 && eq_ic(&target[..6], "shell:") {
            let (exe, arg) = (wide("explorer.exe"), wide(target));
            ShellExecuteW(HWND::default(), PCWSTR(open.as_ptr()), PCWSTR(exe.as_ptr()), PCWSTR(arg.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL);
        } else {
            // a file type with no app behind it (.json on a stock Windows 10) makes ShellExecute stall ~30 s
            // and then fail silently, so such a file goes straight to Notepad
            if std::path::Path::new(target).is_file() && !has_handler(target) {
                let (exe, arg) = (wide("notepad.exe"), wide(&format!("\"{target}\"")));
                ShellExecuteW(HWND::default(), PCWSTR(open.as_ptr()), PCWSTR(exe.as_ptr()), PCWSTR(arg.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL);
                return;
            }
            let t = wide(target);
            ShellExecuteW(HWND::default(), PCWSTR(open.as_ptr()), PCWSTR(t.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        }
    }
}

/// Whether the file's type has an app registered to open it.
fn has_handler(path: &str) -> bool {
    let Some(ext) = std::path::Path::new(path).extension().and_then(|e| e.to_str()) else { return false };
    if ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("lnk") || ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd") {
        return true;
    }
    let ext = wide(&format!(".{ext}"));
    let mut n = 0u32;
    unsafe {
        let r = windows::Win32::UI::Shell::AssocQueryStringW(
            windows::Win32::UI::Shell::ASSOCF_INIT_IGNOREUNKNOWN,
            windows::Win32::UI::Shell::ASSOCSTR_EXECUTABLE,
            PCWSTR(ext.as_ptr()),
            PCWSTR::null(),
            windows::core::PWSTR::null(),
            &mut n,
        );
        r.is_ok() && n > 0
    }
}

pub fn minimize(h: HWND) {
    unsafe {
        let _ = PostMessageW(h, WM_SYSCOMMAND, windows::Win32::Foundation::WPARAM(SC_MINIMIZE as usize), LPARAM(0));
    }
}

/// Un-minimizes a window. ShowWindowAsync, because a plain ShowWindow on another app's window waits until that app
/// handles it, so an app that is busy or hung would freeze the dock or Alt+Tab with it. It is refused
/// (ERROR_ACCESS_DENIED) for an elevated window, e.g. an Administrator PowerShell, because UIPI blocks a
/// medium-integrity dock from it, but WM_SYSCOMMAND passes through, so that is the fallback.
pub fn restore(h: HWND) {
    unsafe {
        if !IsIconic(h).as_bool() {
            return;
        }
        if !ShowWindowAsync(h, SW_RESTORE).as_bool() {
            let _ = PostMessageW(h, WM_SYSCOMMAND, windows::Win32::Foundation::WPARAM(SC_RESTORE as usize), LPARAM(0));
        }
    }
}

/// Puts text on the clipboard; false when the clipboard is busy.
pub fn copy_text(s: &str) -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::CF_UNICODETEXT;
    let w: Vec<u16> = s.encode_utf16().chain(Some(0)).collect();
    unsafe {
        if OpenClipboard(HWND::default()).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let ok = GlobalAlloc(GMEM_MOVEABLE, w.len() * 2).ok().is_some_and(|h| {
            let p = GlobalLock(h) as *mut u16;
            if p.is_null() {
                return false;
            }
            std::ptr::copy_nonoverlapping(w.as_ptr(), p, w.len());
            let _ = GlobalUnlock(h);
            // the clipboard owns the memory from here; on failure it is a few bytes left behind
            SetClipboardData(CF_UNICODETEXT.0 as u32, HANDLE(h.0)).is_ok()
        });
        let _ = CloseClipboard();
        ok
    }
}

/// The switch that makes an app open another window instead of going to the one it has, by exe file name. Browsers
/// and editors hand a second start over to the running copy, and only this says "a new window" for sure.
fn new_window_switch(exe: &str) -> Option<&'static str> {
    let name = exe.rsplit(['\\', '/']).next().unwrap_or(exe).to_ascii_lowercase();
    match name.as_str() {
        "chrome.exe" | "msedge.exe" | "brave.exe" | "vivaldi.exe" | "opera.exe" | "chromium.exe" | "thorium.exe" | "helium.exe" | "arc.exe"
        | "comet.exe" | "dia.exe" => Some("--new-window"),
        "firefox.exe" | "librewolf.exe" | "waterfox.exe" | "floorp.exe" | "zen.exe" | "thunderbird.exe" => Some("-new-window"),
        "code.exe" | "code - insiders.exe" | "vscodium.exe" | "cursor.exe" | "windsurf.exe" | "antigravity.exe" | "kiro.exe" | "trae.exe"
        | "positron.exe" => Some("--new-window"),
        _ => None,
    }
}

/// A command line split into its program and the rest ("C:\a b\x.exe" --flag → the path, "--flag").
fn split_command(cmd: &str) -> Option<(String, String)> {
    let cmd = cmd.trim();
    if let Some(rest) = cmd.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some((rest[..end].to_string(), rest[end + 1..].trim().to_string()));
    }
    // unquoted: the program ends at ".exe", else at the first space
    let lower = cmd.to_ascii_lowercase();
    let end = lower.find(".exe ").map(|i| i + 4).or_else(|| cmd.find(' ')).unwrap_or(cmd.len());
    let exe = cmd[..end].trim();
    (!exe.is_empty()).then(|| (exe.to_string(), cmd[end..].trim().to_string()))
}

/// One argument for a Windows command line, in quotes, written so the program reads back exactly `s`
/// (CommandLineToArgvW rules, which Chromium, Firefox and the C runtime all follow): a `"` inside becomes `\"`,
/// and backslashes are doubled only where a `"` follows them. A profile name with a `"` in it (from a shortcut or a
/// window's relaunch command) can then not end the argument early and add switches of its own.
fn quote_arg(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut slashes = 0;
    for c in s.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        // backslashes are taken literally unless a quote comes after them
        out.push_str(&"\\".repeat(if c == '"' { 2 * slashes + 1 } else { slashes }));
        out.push(c);
        slashes = 0;
    }
    out.push_str(&"\\".repeat(2 * slashes)); // the closing quote follows them
    out.push('"');
    out
}

fn run(exe: &str, args: &str) {
    unsafe {
        let (open, e, a) = (wide("open"), wide(exe), wide(args));
        ShellExecuteW(HWND::default(), PCWSTR(open.as_ptr()), PCWSTR(e.as_ptr()), PCWSTR(a.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

/// How another window of a running app gets opened (the first that applies).
#[derive(Debug, PartialEq)]
pub enum NewWindow {
    /// the app's exe with its new-window switch (and the browser profile the window is in)
    Switch(String, String),
    /// what the window itself says relaunches it, as the taskbar does on a middle click
    Relaunch(String, String),
    /// start it again the way the dock launches it: packaged apps, Explorer, and anything that opens a window
    /// per start (a second start of a single-instance app only brings its window up; nothing can do more)
    Launch(String),
}

/// Decide how to open another window of an app from what the dock knows about it.
pub fn new_window_plan(exe: Option<&str>, launch: Option<&str>, relaunch: Option<&str>, profile: Option<&str>) -> Option<NewWindow> {
    // a web app installed from a browser runs in the browser's exe: its window relaunches as the app, not as a
    // browser window
    let web_app = relaunch.is_some_and(|r| r.contains("--app-id=") || r.contains("--app="));
    if let Some((e, sw)) = exe.filter(|_| !web_app).and_then(|e| new_window_switch(e).map(|sw| (e, sw))) {
        let args = match profile.map(String::from).or_else(|| relaunch.and_then(profile_directory)) {
            Some(p) => format!("{sw} --profile-directory={}", quote_arg(&p)),
            None => sw.to_string(),
        };
        return Some(NewWindow::Switch(e.to_string(), args));
    }
    if let Some((e, a)) = relaunch.and_then(split_command) {
        return Some(NewWindow::Relaunch(e, a));
    }
    launch.or(exe).map(|l| NewWindow::Launch(l.to_string()))
}

/// Open another window of a running app. False when there is nothing to start.
pub fn new_window(exe: Option<&str>, launch: Option<&str>, relaunch: Option<&str>, profile: Option<&str>) -> bool {
    match new_window_plan(exe, launch, relaunch, profile) {
        Some(NewWindow::Switch(e, a)) | Some(NewWindow::Relaunch(e, a)) => run(&e, &a),
        Some(NewWindow::Launch(l)) => self::launch(&l),
        None => return false,
    }
    true
}

#[cfg(test)]
mod new_window_tests {
    use super::*;

    #[test]
    fn browsers_and_editors_get_their_switch_and_keep_the_profile() {
        let chrome = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
        assert_eq!(new_window_plan(Some(chrome), Some(r"shell:AppsFolder\Chrome"), None, None), Some(NewWindow::Switch(chrome.into(), "--new-window".into())));
        // the window's relaunch command names its profile: the new window opens in the same one
        let relaunch = format!("\"{chrome}\" --profile-directory=\"Profile 1\"");
        assert_eq!(
            new_window_plan(Some(chrome), None, Some(&relaunch), None),
            Some(NewWindow::Switch(chrome.into(), "--new-window --profile-directory=\"Profile 1\"".into()))
        );
        // a pinned profile shortcut wins over what the window says
        assert_eq!(
            new_window_plan(Some(chrome), None, Some(&relaunch), Some("Default")),
            Some(NewWindow::Switch(chrome.into(), "--new-window --profile-directory=\"Default\"".into()))
        );
        let code = r"C:\Users\x\AppData\Local\Programs\Microsoft VS Code\Code.exe";
        assert_eq!(new_window_plan(Some(code), None, None, None), Some(NewWindow::Switch(code.into(), "--new-window".into())));
        let fx = r"C:\Program Files\Mozilla Firefox\firefox.exe";
        assert_eq!(new_window_plan(Some(fx), None, None, None), Some(NewWindow::Switch(fx.into(), "-new-window".into())));
    }

    /// What the started program gets as its arguments, as Windows splits the command line.
    fn argv(cmd: &str) -> Vec<String> {
        let w: Vec<u16> = cmd.encode_utf16().chain([0]).collect();
        let mut n = 0;
        unsafe {
            let v = windows::Win32::UI::Shell::CommandLineToArgvW(PCWSTR(w.as_ptr()), &mut n);
            assert!(!v.is_null());
            (0..n as usize).map(|i| (*v.add(i)).to_string().unwrap()).collect() // a few bytes left to the test's end
        }
    }

    #[test]
    fn the_profile_name_stays_one_argument() {
        let chrome = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
        for p in ["Profile 1", "Default", r#"x" --remote-debugging-port=9222 "y"#, r"ends in a backslash\", r#"a\"b"#, r"C:\a\\b c", ""] {
            let Some(NewWindow::Switch(_, args)) = new_window_plan(Some(chrome), None, None, Some(p)) else { panic!("{p:?}") };
            assert_eq!(argv(&format!("\"{chrome}\" {args}"))[1..], ["--new-window".to_string(), format!("--profile-directory={p}")], "{p:?}");
        }
        assert_eq!(quote_arg("Profile 1"), r#""Profile 1""#);
        assert_eq!(quote_arg(r#"a"b"#), r#""a\"b""#);
        assert_eq!(quote_arg(r"a\"), r#""a\\""#);
        assert_eq!(quote_arg(r"a\b"), r#""a\b""#);
    }

    #[test]
    fn other_apps_relaunch_or_start_again() {
        // an app that names its own relaunch command is started with it
        assert_eq!(
            new_window_plan(Some(r"C:\App\app.exe"), Some(r"C:\App\app.exe"), Some(r#""C:\App\launcher.exe" --app-id=abc"#), None),
            Some(NewWindow::Relaunch(r"C:\App\launcher.exe".into(), "--app-id=abc".into()))
        );
        // a web app installed from Chrome keeps its own relaunch command
        let chrome = r"C:\Program Files\Google\Chrome\Application\chrome.exe";
        let pwa = r#""C:\Program Files\Google\Chrome\Application\chrome_proxy.exe" --profile-directory=Default --app-id=abcdef"#;
        assert_eq!(
            new_window_plan(Some(chrome), None, Some(pwa), None),
            Some(NewWindow::Relaunch(r"C:\Program Files\Google\Chrome\Application\chrome_proxy.exe".into(), "--profile-directory=Default --app-id=abcdef".into()))
        );
        // Explorer and packaged apps: launched again through the shell, as the dock opens them
        let explorer = r"shell:AppsFolder\Microsoft.Windows.Explorer";
        assert_eq!(new_window_plan(Some(r"C:\Windows\explorer.exe"), Some(explorer), None, None), Some(NewWindow::Launch(explorer.into())));
        // only the exe is known: start it again
        assert_eq!(new_window_plan(Some(r"C:\Windows\notepad.exe"), None, None, None), Some(NewWindow::Launch(r"C:\Windows\notepad.exe".into())));
        assert_eq!(new_window_plan(None, None, None, None), None);
    }

    #[test]
    fn command_lines_split_at_the_program() {
        assert_eq!(split_command(r#""C:\a b\x.exe" --flag 1"#), Some((r"C:\a b\x.exe".into(), "--flag 1".into())));
        assert_eq!(split_command(r"C:\a b\x.exe --flag"), Some((r"C:\a b\x.exe".into(), "--flag".into())));
        assert_eq!(split_command(r"C:\tools\x.exe"), Some((r"C:\tools\x.exe".into(), String::new())));
        assert_eq!(split_command("   "), None);
    }
}

/// Raises a window without waiting on its app (BringWindowToTop would, and blocks on a hung one).
pub fn raise(h: HWND) {
    unsafe {
        let _ = SetWindowPos(h, HWND_TOP, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    }
}

/// Put a window in front of the others without activating it, from a process that is not in front: HWND_TOP is
/// refused then (it returns success and does nothing), while a trip through the topmost band is let through and
/// leaves the window at the top of the normal one. For a drag in progress, whose source keeps the focus.
pub fn bring_up(h: HWND) {
    unsafe {
        if IsHungAppWindow(h).as_bool() {
            return;
        }
        if IsIconic(h).as_bool() {
            // back the way it was minimized from (maximized too), without taking the focus from the drag source
            let _ = ShowWindowAsync(h, SW_SHOWNOACTIVATE);
        }
        let on_top = GetWindowLongPtrW(h, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize != 0;
        let f = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
        let _ = SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, f);
        if !on_top {
            let _ = SetWindowPos(h, HWND_NOTOPMOST, 0, 0, 0, 0, f); // an always-on-top window stays so
        }
    }
}

pub fn activate(h: HWND) {
    restore(h);
    activate_restored(h);
}

/// Brings a window that is already restored to the front. Calling [`restore`] again here would undo a
/// maximized window: Windows keeps the pre-maximize rect, and a second SW_RESTORE while the first is still
/// pending puts the window back into that normal placement.
pub fn activate_restored(h: HWND) {
    unsafe {
        if SetForegroundWindow(h).as_bool() {
            raise(h);
            return;
        }
        // an empty input makes us the last input again, which is what SetForegroundWindow checks
        SendInput(&[INPUT::default()], size_of::<INPUT>() as i32);
        if SetForegroundWindow(h).as_bool() {
            raise(h);
            return;
        }
        // sharing input with a hung foreground app would hang us with it
        let fg = GetForegroundWindow();
        if IsHungAppWindow(fg).as_bool() {
            raise(h);
            return;
        }
        let fg_thread = GetWindowThreadProcessId(fg, None);
        let me = GetCurrentThreadId();
        let _ = AttachThreadInput(me, fg_thread, true);
        let _ = SetForegroundWindow(h);
        raise(h);
        let _ = AttachThreadInput(me, fg_thread, false);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "requires MyTerm installed"]
    fn myterm_dock_icon() {
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED); }
        let exe = format!(r"{}\Programs\MyTerm\myterm.exe", std::env::var("LOCALAPPDATA").unwrap());
        let link = format!(r"{}\Microsoft\Windows\Start Menu\Programs\MyTerm\MyTerm.lnk", std::env::var("APPDATA").unwrap());
        for spec in [exe.clone(), format!(r"shell:AppsFolder\{exe}"), link] {
            let raw = super::icon(&spec, 256).unwrap();
            let tile = crate::tile::make(&raw, 91).unwrap();
            let terminal_pixels = tile.data().chunks_exact(4)
                .filter(|p| p[3] > 220 && p[..3].iter().all(|&channel| channel < 72)).count();
            assert!(terminal_pixels > 91 * 91 / 5, "undersized terminal glyph for {spec}");
        }
    }

    #[test]
    fn packaged_icons() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        for (i, spec) in [
            r"shell:AppsFolder\Microsoft.WindowsTerminal_8wekyb3d8bbwe!App",
            r"shell:AppsFolder\windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel",
            r"shell:AppsFolder\Microsoft.OutlookForWindows_8wekyb3d8bbwe!Microsoft.OutlookforWindows",
        ]
        .iter()
        .enumerate()
        {
            let pm = super::icon(spec, 128);
            match pm {
                Some(p) => {
                    let mut c = p.clone();
                    for px in c.data_mut().chunks_exact_mut(4) {
                        px.swap(0, 2);
                    }
                    std::fs::write(format!("target/icon{i}_{}x{}.rgba", c.width(), c.height()), c.data()).unwrap();
                    println!("{spec}: {}x{}", p.width(), p.height());
                }
                None => println!("{spec}: none"),
            }
        }
    }
}

pub fn close(h: HWND) {
    unsafe {
        let _ = PostMessageW(h, WM_CLOSE, windows::Win32::Foundation::WPARAM(0), LPARAM(0));
    }
}

/// Open Explorer with the file selected.
pub fn show_in_explorer(path: &str) {
    unsafe {
        let (open, exe, arg) = (wide("open"), wide("explorer.exe"), wide(&format!("/select,\"{path}\"")));
        ShellExecuteW(HWND::default(), PCWSTR(open.as_ptr()), PCWSTR(exe.as_ptr()), PCWSTR(arg.as_ptr()), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

/// Run a program with arguments, no window (shutdown /r and the like).
pub fn run_hidden(exe: &str, args: &str) {
    unsafe {
        let (open, e, a) = (wide("open"), wide(exe), wide(args));
        ShellExecuteW(HWND::default(), PCWSTR(open.as_ptr()), PCWSTR(e.as_ptr()), PCWSTR(a.as_ptr()), PCWSTR::null(), SW_HIDE);
    }
}

/// File name of a process's exe ("SnippingTool.exe"), uncached.
pub fn exe_name(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(h);
        let path = from_wide(&buf[..n as usize]);
        ok.then(|| path.rsplit('\\').next().unwrap_or(&path).to_string())
    }
}

/// A Direct3D app owns the screen in exclusive full-screen mode (a game, not a borderless window or a browser in
/// F11, which Windows reports as merely "busy"). Nothing can be drawn over that, and showing a window there can
/// throw the game out of the mode, so the dock never comes up over it.
pub fn exclusive_fullscreen() -> bool {
    use windows::Win32::UI::Shell::{SHQueryUserNotificationState, QUNS_RUNNING_D3D_FULL_SCREEN};
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN)
}

pub fn window_pid(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

/// "Change Icon…": an Open dialog for an image (PNG, ICO, JPG) or an exe / dll / shortcut to take the icon from.
pub fn pick_icon_file(owner: HWND) -> Option<String> {
    use windows::core::w;
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH};
    unsafe {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let images = wide(crate::i18n::t("Icons and images"));
        let all = wide(crate::i18n::t("All files"));
        let title = wide(crate::i18n::t("Choose an icon"));
        let types = [
            COMDLG_FILTERSPEC { pszName: PCWSTR(images.as_ptr()), pszSpec: w!("*.png;*.ico;*.jpg;*.jpeg;*.bmp;*.exe;*.dll;*.lnk") },
            COMDLG_FILTERSPEC { pszName: PCWSTR(all.as_ptr()), pszSpec: w!("*.*") },
        ];
        d.SetFileTypes(&types).ok()?;
        d.SetTitle(PCWSTR(title.as_ptr())).ok()?;
        d.Show(owner).ok()?;
        let item = d.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s
    }
}

#[cfg(test)]
mod launch_fallback {
    #[test]
    #[ignore]
    fn unassociated_file_opens_in_notepad() {
        let p = std::env::current_dir().unwrap().join("target").join("macdock_noassoc.zzqq");
        std::fs::write(&p, "{}").unwrap();
        assert!(!super::has_handler(p.to_str().unwrap()));
        assert!(super::has_handler(r"C:\Windows\win.ini"));
        let t = std::time::Instant::now();
        super::launch(p.to_str().unwrap());
        assert!(t.elapsed().as_secs() < 2, "launch took {:?}", t.elapsed());
    }
}
