//! What the desktop widgets show that takes more than a cheap call: now playing (a media session read on a
//! worker every 2 s, only while a Now Playing tile exists), the weather (Open-Meteo, no key, fetched on a worker
//! at most every 30 minutes per city), and the notes and daily tasks, which are plain text files beside
//! config.json (notes.txt, tasks.txt) so any editor can change them; they are read again only when the
//! file's time changes. Workers post WM_WIDGET_DATA to the widget window when something new arrived.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use tiny_skia::Pixmap;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_WIDGET_DATA: u32 = WM_APP + 7;

static NOTIFY: AtomicIsize = AtomicIsize::new(0);
static PAUSED: AtomicBool = AtomicBool::new(false);

/// The widget window, told when a worker has something new.
pub fn set_notify(hwnd: HWND) {
    NOTIFY.store(hwnd.0 as isize, Ordering::Relaxed);
}

/// A game is fullscreen: the workers stop reading.
pub fn set_paused(on: bool) {
    PAUSED.store(on, Ordering::Relaxed);
}

fn notify() {
    let h = NOTIFY.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut _), WM_WIDGET_DATA, WPARAM(0), LPARAM(0));
        }
    }
}

fn com() {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
}

// ------------------------------------------------------------------ now playing

#[derive(Clone)]
pub struct Media {
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub art: Option<Arc<Pixmap>>,
}

static MEDIA: Mutex<Option<Media>> = Mutex::new(None);
static MEDIA_GEN: AtomicU64 = AtomicU64::new(0);
static MEDIA_WANT: AtomicBool = AtomicBool::new(false);
static MEDIA_KICK: AtomicBool = AtomicBool::new(false);
static MEDIA_STARTED: OnceLock<()> = OnceLock::new();

fn read_media(prev: Option<&Media>) -> Option<Media> {
    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus as Playback;
    use windows::Storage::Streams::DataReader;
    let s = crate::fly_cc::session()?;
    let p = s.TryGetMediaPropertiesAsync().ok()?.get().ok()?;
    let title = p.Title().ok()?.to_string();
    if title.is_empty() {
        return None;
    }
    let mut artist = p.Artist().map(|a| a.to_string()).unwrap_or_default();
    if artist.is_empty() {
        let id = s.SourceAppUserModelId().map(|a| a.to_string()).unwrap_or_default();
        artist = crate::shell::friendly_name(None, Some(&id), &id);
    }
    let playing = s.GetPlaybackInfo().and_then(|i| i.PlaybackStatus()).is_ok_and(|x| x == Playback::Playing);
    // the art is decoded once per song
    let art = match prev.filter(|m| m.title == title && m.artist == artist) {
        Some(m) => m.art.clone(),
        None => (|| -> Option<Arc<Pixmap>> {
            let stream = p.Thumbnail().ok()?.OpenReadAsync().ok()?.get().ok()?;
            let size = stream.Size().ok()? as u32;
            if size == 0 || size > 8 << 20 {
                return None;
            }
            let r = DataReader::CreateDataReader(&stream).ok()?;
            r.LoadAsync(size).ok()?.get().ok()?;
            let mut buf = vec![0u8; size as usize];
            r.ReadBytes(&mut buf).ok()?;
            crate::gfx::image_bytes(&buf, 256).map(Arc::new)
        })(),
    };
    Some(Media { title, artist, playing, art })
}

fn same(a: &Option<Media>, b: &Option<Media>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.title == b.title && a.artist == b.artist && a.playing == b.playing && a.art.is_some() == b.art.is_some(),
        _ => false,
    }
}

fn media_worker() {
    com();
    loop {
        if MEDIA_WANT.load(Ordering::Relaxed) && !PAUSED.load(Ordering::Relaxed) {
            MEDIA_KICK.store(false, Ordering::Relaxed);
            let prev = MEDIA.lock().unwrap().clone();
            let now = read_media(prev.as_ref());
            if !same(&prev, &now) {
                *MEDIA.lock().unwrap() = now;
                MEDIA_GEN.fetch_add(1, Ordering::Relaxed);
                notify();
            }
        }
        // 2 s between reads, cut short after a button press
        for _ in 0..20 {
            std::thread::sleep(Duration::from_millis(100));
            if MEDIA_KICK.load(Ordering::Relaxed) {
                break;
            }
        }
    }
}

/// The song playing now, and a number that changes with it. Asking with want = true starts the reader;
/// false lets it idle.
pub fn media(want: bool) -> (Option<Media>, u64) {
    MEDIA_WANT.store(want, Ordering::Relaxed);
    if want && MEDIA_STARTED.set(()).is_ok() {
        let _ = std::thread::Builder::new().name("widget-media".into()).spawn(media_worker);
    }
    (MEDIA.lock().unwrap().clone(), MEDIA_GEN.load(Ordering::Relaxed))
}

/// 0 previous, 1 play / pause, 2 next.
pub fn media_cmd(which: u8) {
    std::thread::spawn(move || {
        com();
        if let Some(s) = crate::fly_cc::session() {
            let r = match which {
                0 => s.TrySkipPreviousAsync(),
                2 => s.TrySkipNextAsync(),
                _ => s.TryTogglePlayPauseAsync(),
            };
            if let Ok(op) = r {
                let _ = op.get();
            }
        }
        std::thread::sleep(Duration::from_millis(250));
        MEDIA_KICK.store(true, Ordering::Relaxed);
    });
}

// ------------------------------------------------------------------ weather

#[derive(Clone, Debug, PartialEq)]
pub struct Weather {
    pub place: String,
    pub temp: f64,
    /// WMO weather code
    pub code: u32,
    pub day: bool,
    pub hi: f64,
    pub lo: f64,
    /// rain falling now, mm in the last 15 minutes
    pub precip: f64,
    /// the next hour (0..=23) in the coming 12 where rain is likely (chance >= 50%), with that chance
    pub rain_at: Option<(u32, u32)>,
}

/// The first hour after the current one in which rain is likely, from Open-Meteo's hourly forecast.
fn next_rain(f: &serde_json::Value) -> Option<(u32, u32)> {
    let hour_of = |s: &str| s.get(11..13).and_then(|h| h.parse::<u32>().ok());
    let now = f["current"]["time"].as_str()?;
    let (now_day, now_h) = (now.get(..10)?, hour_of(now)?);
    let h = &f["hourly"];
    let times = h["time"].as_array()?;
    for (i, t) in times.iter().enumerate() {
        let t = t.as_str()?;
        let later = t.get(..10)? > now_day || (t.get(..10)? == now_day && hour_of(t)? > now_h);
        if !later {
            continue;
        }
        let prob = h["precipitation_probability"][i].as_u64().unwrap_or(0) as u32;
        let code = h["weather_code"][i].as_u64().unwrap_or(0);
        let mm = h["precipitation"][i].as_f64().unwrap_or(0.0);
        if prob >= 50 && (code >= 51 || mm >= 0.2) {
            return Some((hour_of(t)?, prob));
        }
    }
    None
}

type WeatherEntry = (Instant, Result<Weather, String>);
static WEATHER: Mutex<Option<HashMap<String, WeatherEntry>>> = Mutex::new(None);
static WEATHER_BUSY: Mutex<Vec<String>> = Mutex::new(Vec::new());
static WEATHER_GEN: AtomicU64 = AtomicU64::new(0);

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

fn fetch_weather(city: &str) -> Result<Weather, String> {
    let get = |host: &str, path: &str| -> Result<serde_json::Value, String> {
        let (status, body) = crate::claude_oauth::get(host, path, "Accept: application/json\r\n")?;
        if status != 200 {
            return Err(format!("weather service answered {status}"));
        }
        serde_json::from_str(&body).map_err(|_| "bad answer".to_string())
    };
    let g = get("geocoding-api.open-meteo.com", &format!("/v1/search?name={}&count=1&language=en&format=json", enc(city.trim())))?;
    let r = g["results"].get(0).ok_or("city not found")?;
    let (lat, lon) = (r["latitude"].as_f64().ok_or("city not found")?, r["longitude"].as_f64().ok_or("city not found")?);
    let place = r["name"].as_str().unwrap_or(city).to_string();
    let f = get(
        "api.open-meteo.com",
        &format!("/v1/forecast?latitude={lat:.3}&longitude={lon:.3}&current=temperature_2m,weather_code,is_day,precipitation&hourly=weather_code,precipitation_probability,precipitation&forecast_hours=13&daily=temperature_2m_max,temperature_2m_min&timezone=auto&forecast_days=1"),
    )?;
    let c = &f["current"];
    Ok(Weather {
        place,
        temp: c["temperature_2m"].as_f64().ok_or("no reading")?,
        code: c["weather_code"].as_u64().unwrap_or(0) as u32,
        day: c["is_day"].as_u64().unwrap_or(1) == 1,
        hi: f["daily"]["temperature_2m_max"][0].as_f64().unwrap_or(f64::NAN),
        lo: f["daily"]["temperature_2m_min"][0].as_f64().unwrap_or(f64::NAN),
        precip: c["precipitation"].as_f64().unwrap_or(0.0),
        rain_at: next_rain(&f),
    })
}

/// The last reading for a city (None while the first one is on its way), and a number that changes with any
/// reading. Asks again after 30 minutes, or 5 after a failure.
pub fn weather(city: &str) -> (Option<Result<Weather, String>>, u64) {
    let key = city.trim().to_lowercase();
    let gen = WEATHER_GEN.load(Ordering::Relaxed);
    if key.is_empty() {
        return (None, gen);
    }
    let cur = WEATHER.lock().unwrap().as_ref().and_then(|m| m.get(&key).cloned());
    let stale = cur.as_ref().is_none_or(|(at, r)| at.elapsed() > Duration::from_secs(if r.is_ok() { 1800 } else { 300 }));
    if stale && !PAUSED.load(Ordering::Relaxed) {
        let mut busy = WEATHER_BUSY.lock().unwrap();
        if !busy.contains(&key) {
            busy.push(key.clone());
            let city = city.trim().to_string();
            let _ = std::thread::Builder::new().name("widget-weather".into()).spawn(move || {
                let r = fetch_weather(&city);
                WEATHER.lock().unwrap().get_or_insert_with(HashMap::new).insert(key.clone(), (Instant::now(), r));
                WEATHER_BUSY.lock().unwrap().retain(|k| *k != key);
                WEATHER_GEN.fetch_add(1, Ordering::Relaxed);
                notify();
            });
        }
    }
    (cur.map(|c| c.1), gen)
}

/// (label, kind of picture) for a WMO code. Pictures: 0 sun, 1 sun behind a cloud, 2 cloud, 3 fog, 4 rain,
/// 5 snow, 6 thunder.
pub fn describe(code: u32) -> (&'static str, u8) {
    match code {
        0 => ("Clear Sky", 0),
        1 => ("Mostly Clear", 1),
        2 => ("Partly Cloudy", 1),
        3 => ("Cloudy", 2),
        45 | 48 => ("Fog", 3),
        51 => ("Light Drizzle", 4),
        53 | 55 => ("Drizzle", 4),
        56 | 57 => ("Freezing Drizzle", 4),
        61 => ("Light Rain", 4),
        63 => ("Rain", 4),
        65 => ("Heavy Rain", 4),
        66 | 67 => ("Freezing Rain", 4),
        71..=77 => ("Snow", 5),
        80 => ("Light Showers", 4),
        81 => ("Showers", 4),
        82 => ("Heavy Showers", 4),
        85 | 86 => ("Snow Showers", 5),
        95..=99 => ("Thunderstorm", 6),
        _ => ("Cloudy", 2),
    }
}

// ------------------------------------------------------------------ notes and tasks

pub fn notes_path() -> String {
    format!("{}\\notes.txt", crate::config::dir())
}

pub fn tasks_path() -> String {
    format!("{}\\tasks.txt", crate::config::dir())
}

fn mtime(path: &str) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

type FileCache = Mutex<Option<(Option<SystemTime>, Arc<String>)>>;
static NOTES: FileCache = Mutex::new(None);
static TASKS: FileCache = Mutex::new(None);

fn cached(cache: &FileCache, path: &str) -> (Arc<String>, u64) {
    let t = mtime(path);
    let mut c = cache.lock().unwrap();
    if c.as_ref().is_none_or(|(at, _)| *at != t) {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        *c = Some((t, Arc::new(text.trim_start_matches('\u{feff}').to_string())));
    }
    let (at, text) = c.as_ref().unwrap();
    let stamp = at.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis() as u64);
    (text.clone(), stamp)
}

/// The note's text, and a number that changes when the file does.
pub fn notes() -> (Arc<String>, u64) {
    cached(&NOTES, &notes_path())
}

/// Open a file in its editor, made first (with a first line saying what it is for) if missing.
pub fn edit_file(path: &str, first: &str) {
    if !std::path::Path::new(path).exists() {
        let _ = std::fs::create_dir_all(crate::config::dir());
        let _ = std::fs::write(path, first);
    }
    crate::shell::launch(path);
}

pub const TASKS_HEADER: &str = "# One task per line. Tick them on the desktop widget; MacDock unticks them every morning.\r\n";

/// One task line: "[x] Walk" is done, "[ ] Walk", "- Walk" and "Walk" are not; empty and "#" lines are not tasks.
fn parse_task(line: &str) -> Option<(bool, &str)> {
    let l = line.trim();
    if l.is_empty() || l.starts_with('#') {
        return None;
    }
    let l = l.strip_prefix("- ").or_else(|| l.strip_prefix("* ")).unwrap_or(l).trim_start();
    for (p, done) in [("[x]", true), ("[X]", true), ("[ ]", false), ("[]", false)] {
        if let Some(rest) = l.strip_prefix(p) {
            return Some((done, rest.trim()));
        }
    }
    Some((false, l))
}

pub fn parse_tasks(text: &str) -> Vec<(bool, String)> {
    text.lines().filter_map(parse_task).map(|(d, t)| (d, t.to_string())).collect()
}

/// The same file with task number i ticked or unticked (every task when i is None, to done).
pub fn set_task(text: &str, i: Option<usize>, done: bool) -> String {
    let mut n = 0;
    let mut out = String::new();
    for line in text.lines() {
        match parse_task(line) {
            Some((_, t)) => {
                if i.is_none_or(|i| i == n) {
                    out.push_str(&format!("[{}] {t}", if done { 'x' } else { ' ' }));
                } else {
                    out.push_str(line);
                }
                n += 1;
            }
            None => out.push_str(line),
        }
        out.push_str("\r\n");
    }
    out
}

fn local_day(t: SystemTime) -> Option<(u16, u16, u16)> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
    let d = t.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    let ft100 = d.as_nanos() as u64 / 100 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ft100 as u32, dwHighDateTime: (ft100 >> 32) as u32 };
    let (mut utc, mut local) = (SYSTEMTIME::default(), SYSTEMTIME::default());
    unsafe {
        FileTimeToSystemTime(&ft, &mut utc).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
    }
    Some((local.wYear, local.wMonth, local.wDay))
}

/// The tasks, unticked first thing each day (the file last written on an earlier day with ticks in it).
pub fn tasks() -> (Vec<(bool, String)>, u64) {
    let path = tasks_path();
    let (text, stamp) = cached(&TASKS, &path);
    let list = parse_tasks(&text);
    if list.iter().any(|t| t.0) {
        let today = local_day(SystemTime::now());
        if mtime(&path).and_then(local_day).is_some_and(|d| Some(d) != today) {
            let _ = std::fs::write(&path, set_task(&text, None, false));
            return tasks();
        }
    }
    (list, stamp)
}

pub fn toggle_task(i: usize) {
    let path = tasks_path();
    let (text, _) = cached(&TASKS, &path);
    let Some(done) = parse_tasks(&text).get(i).map(|t| t.0) else { return };
    let _ = std::fs::write(&path, set_task(&text, Some(i), !done));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tasks_parse_and_tick() {
        let text = "# header\r\n[x] Walk\r\n- Read\r\n\r\n[ ] Code\r\nStretch";
        let t = parse_tasks(text);
        assert_eq!(t, vec![(true, "Walk".into()), (false, "Read".into()), (false, "Code".into()), (false, "Stretch".into())]);
        let ticked = set_task(text, Some(1), true);
        assert_eq!(parse_tasks(&ticked)[1], (true, "Read".to_string()));
        assert!(ticked.starts_with("# header\r\n[x] Walk\r\n[x] Read\r\n\r\n[ ] Code"));
        let cleared = set_task(&ticked, None, false);
        assert!(parse_tasks(&cleared).iter().all(|t| !t.0));
    }

    #[test]
    fn weather_codes_and_urls() {
        assert_eq!(describe(0).1, 0);
        assert_eq!(describe(63).0, "Rain");
        assert_eq!(describe(96).1, 6);
        assert_eq!(enc("New York"), "New%20York");
        assert_eq!(enc("São"), "S%C3%A3o");
    }

    /// Live check against Open-Meteo (cargo test weather_live -- --ignored --nocapture).
    #[test]
    #[ignore]
    fn weather_live() {
        let w = fetch_weather("Tangerang").unwrap();
        println!("{w:?}");
        assert!(w.temp > -60.0 && w.temp < 60.0);
    }
}
