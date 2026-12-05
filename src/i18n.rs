//! Interface language: English (the source strings), Indonesian or Simplified Chinese. Strings stay English in
//! the code and go through `t` where they are shown; anything missing from the table shows in English.

use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lang {
    En,
    Id,
    Zh,
}

static LANG: AtomicU8 = AtomicU8::new(0);

/// Config value ("auto", "en", "id", "zh") → the language to show. Auto follows the Windows display language.
pub fn resolve(setting: &str) -> Lang {
    match setting {
        "id" => Lang::Id,
        "zh" | "zh-CN" | "zh-Hans" => Lang::Zh,
        "en" => Lang::En,
        _ => {
            let ui = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
            match ui & 0x3FF {
                0x21 => Lang::Id, // LANG_INDONESIAN
                0x04 => Lang::Zh, // LANG_CHINESE, both simplified and traditional
                _ => Lang::En,
            }
        }
    }
}

pub fn set(setting: &str) {
    LANG.store(resolve(setting) as u8, Ordering::Relaxed);
}

pub fn lang() -> Lang {
    match LANG.load(Ordering::Relaxed) {
        1 => Lang::Id,
        2 => Lang::Zh,
        _ => Lang::En,
    }
}

/// `s` in the interface language.
pub fn t(s: &str) -> &str {
    match lang() {
        Lang::En => s,
        Lang::Id => id(s).unwrap_or(s),
        Lang::Zh => zh(s).unwrap_or(s),
    }
}

/// A template with one `{}` (e.g. "Hide {}"), translated, then filled in.
pub fn fill(template: &str, v: &str) -> String {
    t(template).replacen("{}", v, 1)
}

/// A template with two `{}` placeholders, translated, then filled in in order.
pub fn fill2(template: &str, a: &str, b: &str) -> String {
    t(template).replacen("{}", a, 1).replacen("{}", b, 1)
}

/// A template with three `{}` placeholders, translated, then filled in in order.
pub fn fill3(template: &str, a: &str, b: &str, c: &str) -> String {
    t(template).replacen("{}", a, 1).replacen("{}", b, 1).replacen("{}", c, 1)
}

pub fn is_zh() -> bool {
    lang() == Lang::Zh
}

/// Split text into lines no wider than `max_w` (measured by `measure`): at spaces first, then between
/// characters for words wider than a line — Chinese has no spaces, so every label needs the second pass.
pub fn wrap_lines(s: &str, max_w: f32, measure: impl Fn(&str) -> f32) -> Vec<String> {
    let mut out = Vec::new();
    for para in s.lines() {
        let mut cur = String::new();
        for word in para.split_whitespace() {
            let next = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if !cur.is_empty() && measure(&next) > max_w {
                out.push(std::mem::replace(&mut cur, word.to_string()));
            } else {
                cur = next;
            }
            while !cur.is_empty() && measure(&cur) > max_w {
                let mut take = cur.chars().count();
                while take > 1 && measure(&cur.chars().take(take).collect::<String>()) > max_w {
                    take -= 1;
                }
                let head: String = cur.chars().take(take).collect();
                cur = cur.chars().skip(take).collect();
                out.push(head);
            }
        }
        if !cur.is_empty() || out.is_empty() {
            out.push(cur);
        }
    }
    out
}

const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December",
];
const MONTHS_SHORT: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const DAYS_SHORT: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// Full month name, 1 = January ("December", "12月").
pub fn month(m: i32) -> &'static str {
    if is_zh() {
        ZH_MONTHS[(m.clamp(1, 12) - 1) as usize]
    } else {
        t(MONTHS[(m.clamp(1, 12) - 1) as usize])
    }
}

pub fn month_short(m: i32) -> &'static str {
    if is_zh() {
        ZH_MONTHS[(m.clamp(1, 12) - 1) as usize]
    } else {
        MONTHS_SHORT[(m.clamp(1, 12) - 1) as usize]
    }
}

/// Full weekday name, 0 = Sunday ("Friday", "周五").
pub fn weekday(w: usize) -> &'static str {
    if is_zh() {
        ZH_DAYS[w % 7]
    } else {
        DAYS[w % 7]
    }
}

pub fn weekday_short(w: usize) -> &'static str {
    if is_zh() {
        ZH_DAYS[w % 7]
    } else {
        DAYS_SHORT[w % 7]
    }
}

/// The calendar's column heads, Sunday first.
pub fn weekday_heads() -> [&'static str; 7] {
    if is_zh() {
        ["日", "一", "二", "三", "四", "五", "六"]
    } else {
        ["S", "M", "T", "W", "T", "F", "S"]
    }
}

const ZH_MONTHS: [&str; 12] = ["1月", "2月", "3月", "4月", "5月", "6月", "7月", "8月", "9月", "10月", "11月", "12月"];
const ZH_DAYS: [&str; 7] = ["周日", "周一", "周二", "周三", "周四", "周五", "周六"];

/// "December 2026" / "2026年12月"
pub fn month_year(m: i32, y: i32) -> String {
    if is_zh() {
        format!("{y}年{}", month(m))
    } else {
        format!("{} {y}", month(m))
    }
}

/// "5 December" / "12月5日"
pub fn day_month(d: i32, m: i32) -> String {
    if is_zh() {
        format!("{}{d}日", month(m))
    } else {
        format!("{d} {}", month(m))
    }
}

/// "25 December 2026" / "2026年12月25日"
pub fn date_ymd(y: i32, m: i32, d: i32) -> String {
    if is_zh() {
        format!("{y}年{}{d}日", month(m))
    } else {
        format!("{d} {} {y}", month(m))
    }
}

/// "Friday, 5 December 2026" / "2026年12月5日 周五"
pub fn full_date(w: usize, y: i32, m: i32, d: i32) -> String {
    if is_zh() {
        format!("{y}年{}{d}日 {}", month(m), weekday(w))
    } else {
        format!("{}, {d} {} {y}", weekday(w), month(m))
    }
}

/// The menu bar clock: "Fri 5 Dec   09:51" / "周五 12月5日   09:51"
pub fn clock(w: usize, m: i32, d: i32, hour: u16, min: u16) -> String {
    if is_zh() {
        format!("{} {}{d}日   {hour:02}:{min:02}", weekday_short(w), month(m))
    } else {
        format!("{} {d} {}   {hour:02}:{min:02}", weekday_short(w), month_short(m))
    }
}

/// A provider's rate-limit window ("5-hour", "Weekly", "30-day", "300-min") for display.
pub fn limit_label(label: &str) -> String {
    let zh = is_zh();
    let num = |s: &str, suffix: &str| s.strip_suffix(suffix).and_then(|n| n.parse::<i64>().ok());
    if let Some(n) = num(label, "-day") {
        return if zh { format!("{n} 天") } else { label.into() };
    }
    if let Some(n) = num(label, "-hour") {
        return if zh { format!("{n} 小时") } else { label.into() };
    }
    if let Some(n) = num(label, "-min") {
        return if zh { format!("{n} 分钟") } else { label.into() };
    }
    match label {
        "Weekly" => t("Weekly").into(),
        "Limit" => t("Limit").into(),
        _ => label.into(),
    }
}

/// The dialog offering an update.
pub fn update_offer(v: &str, cur: &str) -> String {
    if is_zh() {
        format!(
            "MacDock {v} 可用（当前版本 {cur}）。\n\n立即安装？MacDock 会下载并校验更新，然后重新启动。\n\n是：安装并重新启动\n否：打开发布页面"
        )
    } else {
        format!(
            "MacDock {v} is available (you have {cur}).\n\nInstall it now? MacDock downloads it, checks it and restarts.\n\nYes: install and restart\nNo: open the release page"
        )
    }
}

/// The dialog shown when an update download could not be installed.
pub fn update_failed(v: &str, e: &str) -> String {
    if is_zh() {
        format!("无法安装 MacDock {v}：{e}。\n\n要打开下载页面手动更新吗？")
    } else {
        format!("Could not install MacDock {v}: {e}.\n\nOpen the release page to update by hand?")
    }
}

/// The warning shown when the exe sits in a low-integrity folder.
pub fn low_integrity_warning() -> &'static str {
    if is_zh() {
        "MacDock 正以低完整性级别运行，无法预留屏幕空间或保存设置。

请把 macdock.exe 复制到普通文件夹（例如 %LOCALAPPDATA%\\Programs\\MacDock）后再启动。"
    } else {
        "MacDock is running at low integrity, so it cannot reserve screen space or save settings.

Copy macdock.exe to a normal folder (for example %LOCALAPPDATA%\\Programs\\MacDock) and start it from there."
    }
}

fn id(s: &str) -> Option<&'static str> {
    Some(match s {
        // menu bar
        "File" => "File",
        "Edit" => "Edit",
        "View" => "Tampilan",
        "Window" => "Jendela",
        "Help" => "Bantuan",
        "Hide {}" => "Sembunyikan {}",
        "Quit {}" => "Keluar dari {}",
        "{} Help" => "Bantuan {}",
        "Update Available: MacDock {}…" => "Pembaruan Tersedia: MacDock {}…",
        "About This PC" => "Tentang PC Ini",
        "Check for MacDock Updates…" => "Periksa Pembaruan MacDock…",
        "System Settings…" => "Pengaturan Sistem…",
        "MacDock Settings…" => "Pengaturan MacDock…",
        "Force Quit…" => "Paksa Keluar…",
        "Sleep" => "Tidur",
        "Restart…" => "Mulai Ulang…",
        "Shut Down…" => "Matikan…",
        "Lock Screen" => "Kunci Layar",
        "Quit MacDock" => "Keluar dari MacDock",
        "Open MacDock at Login" => "Buka MacDock saat Login",
        "Automatically Hide Dock" => "Sembunyikan Dock Otomatis",
        "Show AI Usage" => "Tampilkan Pemakaian AI",
        "Show Battery Percentage" => "Tampilkan Persentase Baterai",
        "Show Tray Icons" => "Tampilkan Ikon Tray",
        "Hide Others" => "Sembunyikan Lainnya",
        "New Window" => "Jendela Baru",
        "New Tab" => "Tab Baru",
        "Open…" => "Buka…",
        "Open" => "Buka",
        "Save" => "Simpan",
        "Save As…" => "Simpan Sebagai…",
        "Print…" => "Cetak…",
        "Close Window" => "Tutup Jendela",
        "Undo" => "Urungkan",
        "Redo" => "Ulangi",
        "Cut" => "Potong",
        "Copy" => "Salin",
        "Paste" => "Tempel",
        "Select All" => "Pilih Semua",
        "Find…" => "Cari…",
        "Emoji & Symbols" => "Emoji & Simbol",
        "Zoom In" => "Perbesar",
        "Zoom Out" => "Perkecil",
        "Actual Size" => "Ukuran Asli",
        "Enter Full Screen" => "Masuk Layar Penuh",
        "Minimize" => "Minimalkan",
        "Zoom" => "Zoom",
        "Move to Left Half" => "Pindah ke Separuh Kiri",
        "Move to Right Half" => "Pindah ke Separuh Kanan",
        "Windows Tips" => "Tips Windows",
        // dock
        "Turn Hiding On" => "Nyalakan Sembunyi Otomatis",
        "Turn Hiding Off" => "Matikan Sembunyi Otomatis",
        "Show Recent Apps" => "Tampilkan App Terbaru",
        "Show Downloads Stack" => "Tampilkan Tumpukan Unduhan",
        "Dock Settings…" => "Pengaturan Dock…",
        "Keep in Dock" => "Simpan di Dock",
        "Remove from Dock" => "Hapus dari Dock",
        "Remove from Recents" => "Hapus dari Terbaru",
        "Change Icon…" => "Ubah Ikon…",
        "Reset Icon" => "Kembalikan Ikon",
        "Quit" => "Keluar",
        "Open in Explorer" => "Buka di Explorer",
        "Show in Explorer" => "Tampilkan di Explorer",
        "Open Downloads" => "Buka Unduhan",
        "No files" => "Tidak ada file",
        "Empty Recycle Bin" => "Kosongkan Recycle Bin",
        "Batteries" => "Baterai",
        "charging" => "mengisi daya",
        "asleep" => "tidur",
        "Show Batteries" => "Tampilkan Baterai",
        "Bluetooth & devices…" => "Bluetooth & perangkat…",
        "No wireless devices found" => "Tidak ada perangkat nirkabel",
        "Wireless device batteries" => "Baterai perangkat nirkabel",
        "Rain likely at" => "Kemungkinan hujan pukul",
        "Heavier at" => "Lebih deras pukul",
        "Clearing up soon" => "Segera reda",
        "Light Drizzle" => "Gerimis ringan",
        "Freezing Drizzle" => "Gerimis beku",
        "Light Rain" => "Hujan ringan",
        "Heavy Rain" => "Hujan lebat",
        "Freezing Rain" => "Hujan beku",
        "Light Showers" => "Hujan lokal ringan",
        "Heavy Showers" => "Hujan lokal lebat",
        "Vivid" => "Cerah",
        // launchpad
        "Search" => "Cari",
        "Loading apps…" => "Memuat app…",
        "No Results" => "Tidak Ada Hasil",
        // the Apps window and its categories
        "Applications" => "Aplikasi",
        "Apps" => "Apps",
        "Spotlight Search" => "Cari dengan Spotlight",
        "Application" => "Aplikasi",
        "Search the Web for" => "Cari di web",
        "Utilities" => "Utilitas",
        "Productivity & Finance" => "Produktivitas & Keuangan",
        "Entertainment" => "Hiburan",
        "Information & Reading" => "Informasi & Bacaan",
        "Social" => "Sosial",
        "Creativity" => "Kreativitas",
        "Developer Tools" => "Alat Developer",
        "Games" => "Game",
        "Other" => "Lainnya",
        "All apps" => "Semua app",
        "Apps window" => "Jendela Apps",
        "Apps window size" => "Ukuran jendela Apps",
        "Small" => "Kecil",
        "Medium" => "Sedang",
        "Large" => "Besar",
        "Full screen" => "Layar penuh",
        // settings
        "MacDock Settings" => "Pengaturan MacDock",
        "Dock" => "Dock",
        "Size" => "Ukuran",
        "Magnification" => "Pembesaran",
        "Off" => "Mati",
        "Automatically hide the dock" => "Sembunyikan dock otomatis",
        "Show recent apps" => "Tampilkan app terbaru",
        "Show Downloads stack" => "Tampilkan tumpukan Unduhan",
        "Icons on rounded tiles" => "Ikon di atas kotak bulat",
        "Notification badges" => "Lencana notifikasi",
        "Menu Bar & Desktop" => "Menu Bar & Desktop",
        "Hide the Windows taskbar" => "Sembunyikan taskbar Windows",
        "Menu bar" => "Menu bar",
        "Battery percentage" => "Persentase baterai",
        "Docks on secondary monitors" => "Dock di monitor sekunder",
        "AI usage in the menu bar" => "Pemakaian AI di menu bar",
        "Claude limits from your Claude login" => "Batas Claude dari login Claude",
        "Tray icons in the menu bar" => "Ikon tray di menu bar",
        "Desktop widgets" => "Widget desktop",
        "Mac-style Alt+Tab" => "Alt+Tab ala Mac",
        "restart" => "restart",
        "Animation" => "Animasi",
        "Genie effect when minimizing" => "Efek Genie saat minimize",
        "Minimize duration" => "Durasi minimize",
        "Magnification speed" => "Kecepatan pembesaran",
        "Dock show / hide speed" => "Kecepatan muncul dock",
        "Hide delay" => "Jeda sembunyi",
        "Reduce motion" => "Kurangi gerakan",
        "Reduce motion snaps the dock instead of animating it. Turn the Genie effect off to minimize with the Windows animation." => "Kurangi gerakan membuat dock langsung berubah tanpa animasi. Matikan efek Genie untuk memakai animasi minimize bawaan Windows.",
        "Language" => "Bahasa",
        "Auto" => "Otomatis",
        "General" => "Umum",
        "Restart MacDock to apply the menu bar, widgets and Alt+Tab changes." => "Restart MacDock untuk menerapkan perubahan menu bar, widget dan Alt+Tab.",
        "Changes apply right away and are saved to config.json." => "Perubahan langsung berlaku dan tersimpan di config.json.",
        "Restart MacDock" => "Restart MacDock",
        "Reset Animations" => "Reset Animasi",
        "Reset to Defaults" => "Reset ke Default",
        "Click again to reset" => "Klik lagi untuk reset",
        "Fan out windows on hover" => "Kipas jendela saat hover",
        "Windows key opens Spotlight" => "Tombol Windows membuka Spotlight",
        // Wi-Fi
        "Wi-Fi is off" => "Wi-Fi mati",
        "Searching…" => "Mencari…",
        "No networks found" => "Tidak ada jaringan",
        "Other Networks" => "Jaringan Lain",
        "Wi-Fi Settings…" => "Pengaturan Wi-Fi…",
        "Connected" => "Terhubung",
        "Password" => "Kata sandi",
        "Join" => "Gabung",
        "Wrong password." => "Kata sandi salah.",
        "Not connected · using Ethernet" => "Tidak terhubung · memakai Ethernet",
        "Open config.json" => "Buka config.json",
        // Christmas
        "Christmas theme" => "Tema Natal",
        "December" => "Desember",
        "On" => "Nyala",
        "Snow in the menu bar" => "Salju di menu bar",
        "days until Christmas" => "hari lagi menuju Natal",
        "1 day until Christmas" => "Besok Natal",
        "Merry Christmas!" => "Selamat Natal!",
        _ => return None,
    })
}

fn zh(s: &str) -> Option<&'static str> {
    Some(match s {
        // menu bar
        "File" => "文件",
        "Edit" => "编辑",
        "View" => "显示",
        "Window" => "窗口",
        "Help" => "帮助",
        "Hide {}" => "隐藏 {}",
        "Quit {}" => "退出 {}",
        "{} Help" => "{} 帮助",
        "Update Available: MacDock {}…" => "有可用更新：MacDock {}…",
        "About This PC" => "关于此电脑",
        "Check for MacDock Updates…" => "检查 MacDock 更新…",
        "System Settings…" => "系统设置…",
        "MacDock Settings…" => "MacDock 设置…",
        "Force Quit…" => "强制退出…",
        "Sleep" => "睡眠",
        "Restart…" => "重新启动…",
        "Shut Down…" => "关机…",
        "Lock Screen" => "锁定屏幕",
        "Quit MacDock" => "退出 MacDock",
        "Open MacDock at Login" => "登录时打开 MacDock",
        "Automatically Hide Dock" => "自动隐藏程序坞",
        "Show AI Usage" => "显示 AI 用量",
        "Show Battery Percentage" => "显示电池百分比",
        "Show Tray Icons" => "显示托盘图标",
        "Hide Others" => "隐藏其他",
        "New Window" => "新建窗口",
        "New Tab" => "新建标签页",
        "Open…" => "打开…",
        "Open" => "打开",
        "Save" => "存储",
        "Save As…" => "存储为…",
        "Print…" => "打印…",
        "Close Window" => "关闭窗口",
        "Undo" => "撤销",
        "Redo" => "重做",
        "Cut" => "剪切",
        "Copy" => "拷贝",
        "Paste" => "粘贴",
        "Select All" => "全选",
        "Find…" => "查找…",
        "Emoji & Symbols" => "表情与符号",
        "Zoom In" => "放大",
        "Zoom Out" => "缩小",
        "Actual Size" => "实际大小",
        "Enter Full Screen" => "进入全屏幕",
        "Minimize" => "最小化",
        "Zoom" => "缩放",
        "Move to Left Half" => "移到左半边",
        "Move to Right Half" => "移到右半边",
        "Windows Tips" => "Windows 使用技巧",
        "Mission Control" => "调度中心",
        "Microsoft Store…" => "Microsoft Store…",
        "Restart now?" => "现在重新启动？",
        "Shut down now?" => "现在关机？",
        "MacDock {} is the latest version." => "MacDock {} 已是最新版本。",
        "Could not check for updates: {}." => "检查更新失败：{}。",
        "the update check could not start" => "无法启动更新检查",
        // update download errors (shown in the update dialogs)
        "GitHub answered {}" => "GitHub 返回 {}",
        "GitHub answered {} for macdock.exe" => "GitHub 返回 {}（macdock.exe）",
        "GitHub answered {} for macdock.exe.sha256" => "GitHub 返回 {}（macdock.exe.sha256）",
        "bad answer" => "响应无效",
        "the download does not match its checksum" => "下载内容与校验和不匹配",
        "the download is not a program" => "下载内容不是可执行程序",
        "could not write next to macdock.exe ({})" => "无法写入 macdock.exe 所在目录（{}）",
        "could not move the running macdock.exe aside ({})" => "无法移开正在运行的 macdock.exe（{}）",
        "could not put the new macdock.exe in place ({})" => "无法放置新的 macdock.exe（{}）",
        "could not put the new macdock.exe in place ({}), nor the old one back ({}): rename {} to macdock.exe" => "无法放置新的 macdock.exe（{}），也无法恢复旧版本（{}）：请手动把 {} 重命名为 macdock.exe",
        // dock
        "Turn Hiding On" => "开启自动隐藏",
        "Turn Hiding Off" => "关闭自动隐藏",
        "Show Recent Apps" => "显示最近使用的应用",
        "Show Downloads Stack" => "显示下载堆栈",
        "Dock Settings…" => "程序坞设置…",
        "Keep in Dock" => "保留在程序坞",
        "Remove from Dock" => "从程序坞中移除",
        "Remove from Recents" => "从最近使用中移除",
        "Change Icon…" => "更改图标…",
        "Choose an icon" => "选择图标",
        "Icons and images" => "图标和图像",
        "All files" => "所有文件",
        "Reset Icon" => "恢复图标",
        "Quit" => "退出",
        "Open in Explorer" => "在资源管理器中打开",
        "Show in Explorer" => "在资源管理器中显示",
        "Open Downloads" => "打开下载文件夹",
        "No files" => "没有文件",
        "Empty Recycle Bin" => "清空回收站",
        "Batteries" => "电池",
        "charging" => "正在充电",
        "asleep" => "已休眠",
        "Show Batteries" => "显示电池",
        "Bluetooth & devices…" => "蓝牙和其他设备…",
        "No wireless devices found" => "未找到无线设备",
        "Wireless device batteries" => "无线设备电池",
        "Launchpad" => "启动台",
        "Downloads" => "下载",
        "Recycle Bin" => "回收站",
        "File Explorer" => "文件资源管理器",
        // weather
        "Rain likely at" => "预计降雨时间：",
        "H:{}  L:{}" => "最高 {}  最低 {}",
        "Heavier at" => "雨势加大时间：",
        "Clearing up soon" => "即将转晴",
        "Light Drizzle" => "小毛毛雨",
        "Freezing Drizzle" => "冻毛毛雨",
        "Light Rain" => "小雨",
        "Heavy Rain" => "大雨",
        "Freezing Rain" => "冻雨",
        "Light Showers" => "小阵雨",
        "Heavy Showers" => "强阵雨",
        "Vivid" => "鲜艳",
        "Clear Sky" => "晴朗",
        "Mostly Clear" => "大部晴朗",
        "Partly Cloudy" => "局部多云",
        "Cloudy" => "多云",
        "Fog" => "有雾",
        "Drizzle" => "毛毛雨",
        "Rain" => "有雨",
        "Snow" => "有雪",
        "Showers" => "阵雨",
        "Snow Showers" => "阵雪",
        "Thunderstorm" => "雷暴",
        "Weather" => "天气",
        "Can't get the weather" => "无法获取天气",
        "Loading…" => "正在载入…",
        "Loading apps…" => "正在载入应用…",
        "Set a city in Edit Widgets" => "在“编辑小组件”中设置城市",
        "Set a date in Edit Widgets" => "在“编辑小组件”中设置日期",
        // launchpad
        "Search" => "搜索",
        "No Results" => "无结果",
        "Applications" => "应用程序",
        "Apps" => "应用",
        "Spotlight Search" => "Spotlight 搜索",
        "Application" => "应用程序",
        "Search the Web for" => "在网页中搜索",
        "Utilities" => "实用工具",
        "Productivity & Finance" => "效率与财务",
        "Entertainment" => "娱乐",
        "Information & Reading" => "信息与阅读",
        "Social" => "社交",
        "Creativity" => "创意",
        "Developer Tools" => "开发者工具",
        "Games" => "游戏",
        "Other" => "其他",
        "All apps" => "所有应用",
        "Apps window" => "应用窗口",
        "Apps window size" => "应用窗口大小",
        "Medium" => "中",
        "Full screen" => "全屏幕",
        // settings
        "MacDock Settings" => "MacDock 设置",
        "Dock" => "程序坞",
        "Size" => "大小",
        "Magnification" => "放大",
        "Off" => "关闭",
        "On" => "开启",
        "Automatically hide the dock" => "自动隐藏程序坞",
        "Show recent apps" => "显示最近使用的应用",
        "Show Downloads stack" => "显示下载堆栈",
        "Icons on rounded tiles" => "圆角图标底板",
        "Notification badges" => "通知标记",
        "Menu Bar & Desktop" => "菜单栏与桌面",
        "Hide the Windows taskbar" => "隐藏 Windows 任务栏",
        "Menu bar" => "菜单栏",
        "Battery percentage" => "电池百分比",
        "Docks on secondary monitors" => "在副显示器上显示程序坞",
        "AI usage in the menu bar" => "在菜单栏显示 AI 用量",
        "Claude limits from your Claude login" => "通过 Claude 登录获取 Claude 限额",
        "Tray icons in the menu bar" => "在菜单栏显示托盘图标",
        "Desktop widgets" => "桌面小组件",
        "Mac-style Alt+Tab" => "Mac 风格 Alt+Tab",
        "restart" => "需重启",
        "Animation" => "动画",
        "Genie effect when minimizing" => "最小化时使用精灵效果",
        "Minimize duration" => "最小化时长",
        "Magnification speed" => "放大速度",
        "Dock show / hide speed" => "程序坞显示/隐藏速度",
        "Hide delay" => "隐藏延迟",
        "Reduce motion" => "减少动态效果",
        "Reduce motion snaps the dock instead of animating it. Turn the Genie effect off to minimize with the Windows animation." => "减少动态效果时，程序坞会直接切换而不播放动画。关闭精灵效果即可使用 Windows 自带的最小化动画。",
        "Language" => "语言",
        "Auto" => "自动",
        "General" => "通用",
        "Restart MacDock to apply the menu bar, widgets and Alt+Tab changes." => "重新启动 MacDock 以应用菜单栏、小组件和 Alt+Tab 的更改。",
        "Changes apply right away and are saved to config.json." => "更改会立即生效并保存到 config.json。",
        "Restart MacDock" => "重新启动 MacDock",
        "Reset Animations" => "重置动画",
        "Reset to Defaults" => "恢复默认设置",
        "Click again to reset" => "再次点击以重置",
        "Fan out windows on hover" => "悬停时展开窗口",
        "Windows key opens Spotlight" => "Windows 键打开 Spotlight",
        "Edit Widgets…" => "编辑小组件…",
        // Wi-Fi
        "Wi-Fi is off" => "Wi-Fi 已关闭",
        "Searching…" => "正在搜索…",
        "No networks found" => "未找到网络",
        "Other Networks" => "其他网络",
        "Wi-Fi Settings…" => "Wi-Fi 设置…",
        "Connected" => "已连接",
        "Password" => "密码",
        "Join" => "加入",
        "Wrong password." => "密码错误。",
        "Not connected · using Ethernet" => "未连接 · 正在使用以太网",
        "Open config.json" => "打开 config.json",
        "Turning on…" => "正在开启…",
        "No access to Wi-Fi. Allow location for desktop apps in Settings › Privacy › Location." => "无法访问 Wi-Fi。请在“设置 › 隐私和安全性 › 位置”中允许桌面应用访问位置。",
        "Joining {}…" => "正在加入 {}…",
        "{} is out of range." => "{} 不在范围内。",
        "Couldn't join ({})." => "无法加入（{}）。",
        "Couldn't join {} ({})." => "无法加入 {}（{}）。",
        "Not connected" => "未连接",
        "Not connected · Ethernet" => "未连接 · 以太网",
        // control center
        "Wi-Fi" => "Wi-Fi",
        "Bluetooth" => "蓝牙",
        "Dark Mode" => "深色模式",
        "Power Mode" => "电源模式",
        "Display" => "显示器",
        "Sound" => "声音",
        "Unavailable" => "不可用",
        "Efficiency" => "能效",
        "Balanced" => "平衡",
        "Performance" => "高性能",
        "Saver" => "节能模式",
        "{} · Saver" => "{} · 节能模式",
        // battery
        "No battery" => "无电池",
        "Charging" => "正在充电",
        "Plugged in" => "已接通电源",
        "Low" => "电量低",
        "On battery" => "使用电池",
        "Battery" => "电池",
        "{} until full" => "{} 后充满",
        "{} remaining" => "剩余 {}",
        "Charging…" => "正在充电…",
        "Fully charged" => "已充满",
        "Holding charge" => "保持电量",
        "Estimating…" => "正在估算…",
        "DC in" => "直流输入",
        "Total draw" => "总功耗",
        "From battery" => "电池输出",
        "Into battery" => "电池输入",
        "adapter" => "适配器",
        "unplugged" => "未接电源",
        "discharging" => "放电中",
        "idle" => "空闲",
        "measured" => "实测",
        "estimated" => "估算",
        "GPU off" => "GPU 关闭",
        "Rest" => "其他",
        "Rest —" => "其他 —",
        "{}% wear" => "损耗 {}%",
        "{} cycles" => "{} 次循环",
        "Reading sensors…" => "正在读取传感器…",
        "Total draw measured at the battery. Rest = everything besides CPU and GPU (screen, RAM, SSD, fans)." => "总功耗由电池端实测。其他 = CPU 和 GPU 之外的所有部件（屏幕、内存、固态硬盘、风扇）。",
        "On the adapter nothing measures the input, so it is CPU + GPU sensors plus the rest, learned while on battery." => "接通电源时无法测量输入功率，因此以 CPU + GPU 传感器加上其他部件的功耗估算，其他部分在使用电池时学习。",
        "Estimated: CPU + GPU sensors plus a default for the rest. Run on battery with this open for a minute to calibrate." => "估算值：CPU + GPU 传感器功耗加上其他部件的默认值。在使用电池时打开本面板一分钟即可校准。",
        // AI usage
        "AI Usage" => "AI 用量",
        "active now" => "正在活动",
        "{} ago" => "{}前",
        "5 min" => "5 分钟",
        "30 min" => "30 分钟",
        "Today" => "今天",
        "Sessions" => "会话",
        "Reading logs…" => "正在读取日志…",
        "Burning" => "高频使用",
        "Idle" => "空闲",
        "24 h ago" => "24 小时前",
        "now" => "现在",
        "No Claude Code or Codex logs from the last 7 days." => "最近 7 天没有 Claude Code 或 Codex 日志。",
        "Limits: {}" => "限额：{}",
        "5-hour block  ·  {} tokens  ·  ends in {}" => "5 小时时段 · {} 个令牌 · 剩余 {}",
        "{} limit" => "{}限额",
        "{} / 5 min  ·  {} / 30 min" => "{} / 5 分钟 · {} / 30 分钟",
        "  ·  resets in {}" => "  ·  {} 后重置",
        "At this pace it lasts until the reset" => "按此速度可维持到重置",
        "At this pace the limit is hit in {}" => "按此速度将在 {} 后达到上限",
        "{} working  ·  {} in 30 min" => "{} 个正在使用 · 30 分钟内 {} 个",
        "{} in 30 min" => "30 分钟内 {} 个",
        "idle {}" => "空闲 {}",
        "+{} more" => "另外 {} 个",
        "last 5 min  ·  30-min average {} tok/s" => "最近 5 分钟 · 30 分钟平均 {} tok/s",
        "peak {} tok/h" => "峰值 {} tok/h",
        "5-hour" => "5 小时",
        "Weekly" => "每周",
        "30-day" => "30 天",
        "Limit" => "限额",
        "Read from local logs. Claude Code logs no limit: turn on ClaudeUsageOAuth in config.json for its real 5-hour and weekly limits, or set ClaudeLimit5h for an estimate." => "数据读取自本地日志。Claude Code 不记录限额：在 config.json 中开启 ClaudeUsageOAuth 可获取真实的 5 小时和每周限额，或设置 ClaudeLimit5h 进行估算。",
        "Tokens from local logs. Claude limits from Anthropic's usage endpoint (your Claude Code login), Codex limits from its own reports." => "令牌数来自本地日志。Claude 限额来自 Anthropic 的用量接口（使用你的 Claude Code 登录），Codex 限额来自其自身报告。",
        "Read from local logs. Codex limits are its own server reports; Claude's percentage is estimated from ClaudeLimit5h." => "数据读取自本地日志。Codex 限额来自其服务器报告；Claude 的百分比由 ClaudeLimit5h 估算。",
        // calendar
        "January" => "1月",
        "February" => "2月",
        "March" => "3月",
        "April" => "4月",
        "May" => "5月",
        "June" => "6月",
        "July" => "7月",
        "August" => "8月",
        "September" => "9月",
        "October" => "10月",
        "November" => "11月",
        "December" => "12月",
        "Sunday" => "周日",
        "Monday" => "周一",
        "Tuesday" => "周二",
        "Wednesday" => "周三",
        "Thursday" => "周四",
        "Friday" => "周五",
        "Saturday" => "周六",
        "SUNDAY" => "周日",
        "MONDAY" => "周一",
        "TUESDAY" => "周二",
        "WEDNESDAY" => "周三",
        "THURSDAY" => "周四",
        "FRIDAY" => "周五",
        "SATURDAY" => "周六",
        // widget tile menu
        "Move Earlier" => "上移",
        "Move Later" => "下移",
        "Remove Widget" => "移除小组件",
        "Reset Widgets Layout" => "重置小组件布局",
        "Snap: Top Left" => "吸附到左上",
        "Snap: Top Right" => "吸附到右上",
        "Snap: Bottom Left" => "吸附到左下",
        "Snap: Bottom Right" => "吸附到右下",
        "Notifications" => "通知",
        "Date & Time Settings…" => "日期和时间设置…",
        // Christmas
        "Christmas theme" => "圣诞主题",
        "Snow in the menu bar" => "菜单栏下雪",
        "days until Christmas" => "天后就是圣诞节",
        "1 day until Christmas" => "明天就是圣诞节",
        "Merry Christmas!" => "圣诞快乐！",
        "Christmas" => "圣诞节",
        // tray
        "Background apps" => "后台应用",
        "The notification area could not be hosted." => "无法承载通知区域。",
        "Nothing running in the background." => "后台没有正在运行的应用。",
        // widgets
        "Click to add tasks" => "点击添加任务",
        "Click to write a note" => "点击写下备忘录",
        "Countdown" => "倒计时",
        "Not Playing" => "未在播放",
        "Notes" => "备忘录",
        "Now Playing" => "正在播放",
        "System" => "系统",
        "Tasks" => "任务",
        "Turn on AI usage in the menu bar settings" => "在菜单栏设置中开启 AI 用量",
        "day ago" => "天前",
        "day to go" => "天后",
        "days ago" => "天前",
        "days to go" => "天后",
        "more" => "更多",
        "tokens today" => "今日令牌",
        "CPU" => "CPU",
        "Memory" => "内存",
        "Disk C:" => "磁盘 C:",
        "Plugged In" => "已接通电源",
        "AC Power" => "交流电源",
        // widget names and the Edit Widgets window
        "Analog Clock" => "指针时钟",
        "Digital Clock" => "数字时钟",
        "Date" => "日期",
        "Calendar" => "日历",
        "Daily Tasks" => "每日任务",
        "Widget" => "小组件",
        "Widgets" => "小组件",
        "Small" => "小",
        "Wide" => "宽",
        "Large" => "大",
        "Frosted" => "磨砂",
        "Clear" => "透明",
        "Dark" => "深色",
        "Tinted" => "着色",
        "No widgets yet. Add one below." => "还没有小组件，请在下方添加。",
        "Add Widget" => "添加小组件",
        "Pick a widget on the left to set its colour and options." => "在左侧选择小组件以设置其颜色和选项。",
        "Colour" => "颜色",
        "Label" => "标签",
        "City" => "城市",
        "MM-DD or YYYY-MM-DD" => "MM-DD 或 YYYY-MM-DD",
        "e.g. Jakarta" => "例如：上海",
        "No date counts down to Christmas. MM-DD comes back every year." => "未设置日期时默认倒计时到圣诞节。MM-DD 格式每年重复。",
        "Open in Notepad" => "在记事本中打开",
        "Layout" => "布局",
        "Columns" => "列数",
        "Glass" => "玻璃效果",
        "Corner" => "角落",
        "Moved by hand" => "手动移动",
        "Top Left" => "左上",
        "Top Right" => "右上",
        "Bottom Left" => "左下",
        "Bottom Right" => "右下",
        "Reset Widgets" => "重置小组件",
        "Done" => "完成",
        "Edit Widgets" => "编辑小组件",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translations_and_dates() {
        // one test: the language is process-wide, so parallel tests would race on it
        set("id");
        assert_eq!(t("Copy"), "Salin");
        assert_eq!(t("Something new"), "Something new");
        assert_eq!(fill("Hide {}", "Chrome"), "Sembunyikan Chrome");
        set("en");
        assert_eq!(t("Copy"), "Copy");
        assert_eq!(fill("Quit {}", "Chrome"), "Quit Chrome");
        assert_eq!(full_date(5, 2026, 12, 25), "Friday, 25 December 2026");
        set("zh");
        assert_eq!(t("Copy"), "拷贝");
        assert_eq!(t("Something new"), "Something new");
        assert_eq!(fill("Hide {}", "Chrome"), "隐藏 Chrome");
        assert_eq!(full_date(5, 2026, 12, 25), "2026年12月25日 周五");
        assert_eq!(month_year(12, 2026), "2026年12月");
        assert_eq!(clock(5, 12, 25, 9, 5), "周五 12月25日   09:05");
        assert_eq!(limit_label("30-day"), "30 天");
        assert_eq!(limit_label("5-hour"), "5 小时");
        set("en");
    }

    #[test]
    fn wraps_chinese_by_character() {
        // Chinese has no spaces: a whole sentence is one "word" and must be cut to fit
        let lines = wrap_lines("在菜单栏设置中开启 AI 用量", 40.0, |s| s.chars().count() as f32 * 10.0);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|l| l.chars().count() <= 4));
    }
}