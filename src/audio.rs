//! Sound card access through the system's ALSA library, loaded at run time (no build-time dependency).
use crate::i18n::{tr, trf};
use crate::dsp::Frame;
use crate::jitter::{self, Jitter};
use libloading::Library;
use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CString};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

type Open = unsafe extern "C" fn(*mut *mut c_void, *const c_char, c_int, c_int) -> c_int;
type SetParams = unsafe extern "C" fn(*mut c_void, c_int, c_int, c_uint, c_uint, c_int, c_uint) -> c_int;
type Io = unsafe extern "C" fn(*mut c_void, *mut c_void, c_ulong) -> c_long;
type IoW = unsafe extern "C" fn(*mut c_void, *const c_void, c_ulong) -> c_long;
type Recover = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> c_int;
type Close = unsafe extern "C" fn(*mut c_void) -> c_int;

struct Alsa {
    _lib: Library,
    open: Open,
    set_params: SetParams,
    readi: Io,
    writei: IoW,
    recover: Recover,
    close: Close,
}

fn alsa() -> Option<&'static Alsa> {
    static A: OnceLock<Option<Alsa>> = OnceLock::new();
    A.get_or_init(|| unsafe {
        let lib = Library::new("libasound.so.2").ok()?;
        let open = *lib.get::<Open>(b"snd_pcm_open\0").ok()?;
        let set_params = *lib.get::<SetParams>(b"snd_pcm_set_params\0").ok()?;
        let readi = *lib.get::<Io>(b"snd_pcm_readi\0").ok()?;
        let writei = *lib.get::<IoW>(b"snd_pcm_writei\0").ok()?;
        let recover = *lib.get::<Recover>(b"snd_pcm_recover\0").ok()?;
        let close = *lib.get::<Close>(b"snd_pcm_close\0").ok()?;
        Some(Alsa { _lib: lib, open, set_params, readi, writei, recover, close })
    })
    .as_ref()
}

struct Pcm(*mut c_void);
unsafe impl Send for Pcm {}

const FORMAT_FLOAT_LE: c_int = 14;
const ACCESS_RW_INTERLEAVED: c_int = 3;
pub const CHUNK: usize = 480; // 10 ms at 48 kHz

fn open(name: &str, capture: bool) -> Result<Pcm, String> {
    let a = alsa().ok_or_else(|| tr("The system’s sound library (ALSA) was not found").to_string())?;
    let cname = CString::new(name).map_err(|_| tr("Invalid device name").to_string())?;
    let mut h: *mut c_void = std::ptr::null_mut();
    unsafe {
        let r = (a.open)(&mut h, cname.as_ptr(), if capture { 1 } else { 0 }, 0);
        if r < 0 { return Err(trf("Could not open “{name}”", &[("name", name.to_string())])); }
        let r = (a.set_params)(h, FORMAT_FLOAT_LE, ACCESS_RW_INTERLEAVED, 2, 48000, 1, 80_000);
        if r < 0 { (a.close)(h); return Err(trf("“{name}” does not take stereo audio", &[("name", name.to_string())])); }
    }
    Ok(Pcm(h))
}

pub type Queue = Arc<Mutex<VecDeque<Frame>>>;

/// A running capture or playback thread feeding / draining a queue of stereo frames.
pub struct Stream {
    pub queue: Queue,
    stop: Arc<AtomicBool>,
    pub error: Arc<Mutex<Option<String>>>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// a program's sound (start_app): the streams being read, each with its buffer. The engine mixes them itself as it
    /// takes each block (`take`), on its own clock: a second clock here, mixing every 10 ms into `queue`, drifted against
    /// the engine's and left it an empty queue now and then.
    readers: Option<Readers>,
    /// a device being captured: the buffer in front of `queue` (crate::jitter)
    jitter: Mutex<Jitter>,
    /// frames of captured sound that were lost for certain and not yet told to the engine (`take_lost`): thrown away
    /// because a queue was full, dropped by the device (an overrun), or played by a stream while its reader was dead.
    /// Silence is never counted: a program that pauses and sound that is late look the same from here.
    lost: Arc<AtomicU64>,
    /// a device that cannot be opened or was disconnected (`error` says which): see `gone_text`
    gone: Arc<AtomicBool>,
}

type Readers = Arc<Mutex<Vec<(String, Reader, Jitter)>>>;

impl Stream {
    /// The next block of a capture, for the engine, whose clock says `now_us`: each stream through its buffer (Jitter),
    /// the streams of a program mixed. Silence while a buffer fills or a stream has nothing.
    pub fn take(&self, out: &mut [Frame], now_us: u64) {
        out.fill([0.0; 2]);
        match &self.readers {
            Some(readers) => {
                for (_, r, jitter) in readers.lock().unwrap().iter_mut() {
                    let mut q = r.queue.lock().unwrap();
                    if r.alive.load(Ordering::SeqCst) { jitter.pull(&mut q, out, now_us); } else { jitter.drain(&mut q, out); }
                }
            }
            None => { self.jitter.lock().unwrap().pull(&mut self.queue.lock().unwrap(), out, now_us); }
        }
    }

    /// Frames of this capture's sound lost since the last call (see `lost`).
    pub fn take_lost(&self) -> u64 { self.lost.swap(0, Ordering::Relaxed) }

    /// The engine skipped this many frames of time (it was too far behind to make up for it): the capture throws the
    /// same sound away, so what follows is where it would be.
    pub fn skip(&self, frames: usize) {
        match &self.readers {
            Some(readers) => for (_, r, jitter) in readers.lock().unwrap().iter_mut() { jitter.skip(&mut r.queue.lock().unwrap(), frames); },
            None => self.jitter.lock().unwrap().skip(&mut self.queue.lock().unwrap(), frames),
        }
    }

    pub fn start(device: &str, capture: bool) -> Stream {
        Stream::start_on(Box::new(AlsaDevice { name: device.to_string(), capture, pcm: None }), capture)
    }

    /// A device's stream: `device` is ALSA, or a scripted device in the tests.
    pub(crate) fn start_on(mut device: Box<dyn Device>, capture: bool) -> Stream {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let (lost, gone) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
        let (q, s, e, lo, g) = (queue.clone(), stop.clone(), error.clone(), lost.clone(), gone.clone());
        let handle = std::thread::spawn(move || run_device(device.as_mut(), capture, &q, &s, &e, &g, &lo));
        Stream { queue, stop, error, handle: Some(handle), readers: None, jitter: Mutex::new(Jitter::default()), lost, gone }
    }

    /// Why this capture gives nothing: its device cannot be opened, does not answer or was disconnected, or the programs
    /// that play sound cannot be listed. None while it works (and for a program that is not playing: nothing is wrong).
    pub fn gone_text(&self) -> Option<String> {
        if self.gone.load(Ordering::SeqCst) { self.error.lock().unwrap().clone() } else { None }
    }
}

/// A sound device as its stream's thread uses it.
pub(crate) trait Device: Send {
    fn open(&mut self) -> Result<(), String>;
    /// Reads into `buf` (capture) or writes it (playback): the frames done, or a negative error (-EPIPE: an overrun or
    /// underrun; anything else: the device has a problem)
    fn io(&mut self, buf: &mut [f32]) -> i64;
    /// Tries to make the device work again after `err` (snd_pcm_recover): negative when it could not
    fn recover(&mut self, err: i64) -> i64;
    fn close(&mut self);
}

struct AlsaDevice {
    name: String,
    capture: bool,
    pcm: Option<Pcm>,
}

impl Device for AlsaDevice {
    fn open(&mut self) -> Result<(), String> {
        self.pcm = Some(open(&self.name, self.capture)?);
        Ok(())
    }
    // (a C long is not 64 bits everywhere)
    #[allow(clippy::unnecessary_cast)]
    fn io(&mut self, buf: &mut [f32]) -> i64 {
        let (Some(a), Some(pcm)) = (alsa(), self.pcm.as_ref()) else { return -(libc::ENODEV as i64) };
        let frames = (buf.len() / 2) as c_ulong;
        unsafe { if self.capture { (a.readi)(pcm.0, buf.as_mut_ptr() as *mut c_void, frames) as i64 } else { (a.writei)(pcm.0, buf.as_ptr() as *const c_void, frames) as i64 } }
    }
    fn recover(&mut self, err: i64) -> i64 {
        let (Some(a), Some(pcm)) = (alsa(), self.pcm.as_ref()) else { return err };
        unsafe { (a.recover)(pcm.0, err as c_int, 1) as i64 }
    }
    fn close(&mut self) {
        if let (Some(a), Some(pcm)) = (alsa(), self.pcm.take()) { unsafe { (a.close)(pcm.0); } }
    }
}

/// How long the device's thread waits before opening again a device that is not there: 0.25 s, then twice that each
/// time, up to 2 s. (Without a wait, a device unplugged in the middle made this loop spin on its error.)
const DEVICE_FIRST_WAIT: std::time::Duration = std::time::Duration::from_millis(250);
const DEVICE_LONGEST_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// After this many errors in a row with nothing read or written in between, the device is taken for gone.
const DEVICE_ERRORS: u32 = 3;

/// What the person reads when a device that was working is not there any more.
fn disconnected(capture: bool) -> String {
    if capture { tr("The microphone was disconnected").to_string() } else { tr("The sound device was disconnected").to_string() }
}

/// The thread of a device's stream. Reads the device into the queue (or plays the queue). On an error it tries to
/// recover; an overrun that was recovered from lost the sound the device had since the last read, which is counted in
/// `lost` by the clock (that much time went by without a read). Any other error, or a recovery that fails, means the
/// device is gone (unplugged, switched off): `gone` and `error` say so, nothing is counted as lost (the engine records
/// silence for it, in step with the other sources), and the device is opened again after a wait, for as long as the
/// stream lives: when it comes back the sound goes on.
fn run_device(dev: &mut dyn Device, capture: bool, q: &Queue, stop: &AtomicBool, error: &Mutex<Option<String>>, gone: &AtomicBool, lost: &AtomicU64) {
    let pause = |time: std::time::Duration| {
        let until = std::time::Instant::now() + time;
        while !stop.load(Ordering::Relaxed) && std::time::Instant::now() < until { std::thread::sleep(std::time::Duration::from_millis(20)); }
    };
    let mut buf = vec![0f32; CHUNK * 2];
    let (mut wait, mut worked) = (DEVICE_FIRST_WAIT, false);
    while !stop.load(Ordering::Relaxed) {
        if let Err(why) = dev.open() {
            // (a device that worked and cannot be opened now was disconnected; one that never opened says why)
            *error.lock().unwrap() = Some(if worked { disconnected(capture) } else { why });
            gone.store(true, Ordering::SeqCst);
            pause(wait);
            wait = (wait * 2).min(DEVICE_LONGEST_WAIT);
            continue;
        }
        let (mut last_ok, mut errors) = (std::time::Instant::now(), 0u32);
        while !stop.load(Ordering::Relaxed) {
            if !capture {
                let mut g = q.lock().unwrap();
                for i in 0..CHUNK {
                    let f = g.pop_front().unwrap_or([0.0, 0.0]);
                    buf[2 * i] = f[0].clamp(-1.0, 1.0);
                    buf[2 * i + 1] = f[1].clamp(-1.0, 1.0);
                }
            }
            let n = dev.io(&mut buf);
            if n >= 0 {
                if capture {
                    let over = jitter::push(&mut q.lock().unwrap(), (0..(n as usize).min(CHUNK)).map(|i| [buf[2 * i], buf[2 * i + 1]]));
                    lost.fetch_add(over, Ordering::Relaxed);
                }
                if errors > 0 || !worked || gone.load(Ordering::SeqCst) {
                    *error.lock().unwrap() = None;
                    gone.store(false, Ordering::SeqCst);
                }
                (last_ok, errors, worked, wait) = (std::time::Instant::now(), 0, true, DEVICE_FIRST_WAIT);
                continue;
            }
            errors += 1;
            if errors <= DEVICE_ERRORS && dev.recover(n) >= 0 {
                // an overrun, recovered from: what the device held since the last read is gone
                if capture && n == -(libc::EPIPE as i64) {
                    lost.fetch_add(unread_frames(last_ok.elapsed()), Ordering::Relaxed);
                    last_ok = std::time::Instant::now();
                }
                continue;
            }
            break;
        }
        dev.close();
        if stop.load(Ordering::Relaxed) { break; }
        // (one that never gave or took a block was not disconnected: it does not answer)
        *error.lock().unwrap() = Some(if worked { disconnected(capture) } else { tr("The sound device does not answer").to_string() });
        gone.store(true, Ordering::SeqCst);
        pause(wait);
        wait = (wait * 2).min(DEVICE_LONGEST_WAIT);
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() { let _ = h.join(); }
    }
}

/// Devices the person can pick: the system default plus each sound card.
pub fn list_devices() -> Vec<(String, String)> {
    let mut v = vec![("default".to_string(), tr("System default").to_string())];
    if let Ok(t) = std::fs::read_to_string("/proc/asound/cards") {
        for line in t.lines() {
            let l = line.trim_start();
            if let Some((num, rest)) = l.split_once(' ') {
                if num.parse::<u32>().is_ok() {
                    if let (Some(a), Some(b)) = (rest.find('['), rest.find(']')) {
                        let short = rest[a + 1..b].trim();
                        let long = rest.split(" - ").nth(1).unwrap_or(short).trim();
                        v.push((format!("plughw:{num},0"), format!("{long} ({short})")));
                    }
                }
            }
        }
    }
    v
}

pub fn device_label(id: &str) -> String {
    list_devices().into_iter().find(|d| d.0 == id).map(|d| d.1).unwrap_or_else(|| id.to_string())
}

// ---------------- per-application capture (PipeWire) ----------------

#[derive(Clone, Debug)]
pub struct AppInfo {
    pub name: String,
    pub binary: String,
    pub serial: String,
    pub node: String,
    pub pid: i32,
    pub icon: String,
}

/// Audio-playing programs right now (PipeWire output streams), found with `pw-dump`.
pub fn list_apps() -> Vec<AppInfo> { apps_in(&pw_dump().unwrap_or_default()) }

/// What pw-dump says now. None when it could not be asked or did not answer with a list: nothing is known then, which
/// is not the same as no program playing.
fn pw_dump() -> Option<serde_json::Value> {
    let out = std::process::Command::new("pw-dump").stderr(std::process::Stdio::null()).output().ok()?;
    serde_json::from_slice::<serde_json::Value>(&out.stdout).ok().filter(|v| v.is_array())
}

fn apps_in(v: &serde_json::Value) -> Vec<AppInfo> {
    let mut apps = vec![];
    for o in v.as_array().cloned().unwrap_or_default() {
        let p = &o["info"]["props"];
        if p["media.class"].as_str() != Some("Stream/Output/Audio") { continue; }
        let node = p["node.name"].as_str().unwrap_or("").to_string();
        // never offer our own playback stream
        if node.contains("kalango-audio") || node.contains("kalango_audio") { continue; }
        let name = p["application.name"].as_str().unwrap_or(&node).to_string();
        let serial = match &p["object.serial"] { serde_json::Value::Number(n) => n.to_string(), serde_json::Value::String(s) => s.clone(), _ => continue };
        let pid = p["application.process.id"].as_i64().or_else(|| p["application.process.id"].as_str().and_then(|s| s.parse().ok())).unwrap_or(0) as i32;
        let icon = p["application.icon_name"].as_str().unwrap_or("").to_string();
        apps.push(AppInfo { name, binary: p["application.process.binary"].as_str().unwrap_or("").to_string(), serial, node, pid, icon });
    }
    apps
}

const BROWSERS: [&str; 12] = ["firefox", "chrom", "brave", "vivaldi", "opera", "edge", "epiphany", "librewolf", "zen", "safari", "waterfox", "falkon"];

const CALL_APPS: [&str; 10] = ["zoom", "skype", "teams", "discord", "telegram", "signal", "slack", "webex", "jitsi", "element"];

/// One installed program, read from its desktop entry.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopApp {
    pub id: String,
    pub name: String,
    pub bin: String,
    pub icon: String,
    pub wm_class: String,
}

/// Reads the desktop entries in the given folders (the way programs are listed in an applications menu).
pub fn installed_apps_from(dirs: &[PathBuf]) -> Vec<DesktopApp> {
    let mut v: Vec<DesktopApp> = vec![];
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x != "desktop").unwrap_or(true) { continue; }
            let Ok(text) = std::fs::read_to_string(&p) else { continue };
            let (mut in_entry, mut name, mut exec, mut icon, mut wm) = (false, String::new(), String::new(), String::new(), String::new());
            let (mut hidden, mut is_app) = (false, true);
            for l in text.lines() {
                let l = l.trim();
                if l.starts_with('[') { in_entry = l == "[Desktop Entry]"; continue; }
                if !in_entry { continue; }
                if let Some((k, val)) = l.split_once('=') {
                    match k {
                        "Name" => name = val.to_string(),
                        "Exec" => exec = val.to_string(),
                        "Icon" => icon = val.to_string(),
                        "StartupWMClass" => wm = val.to_string(),
                        "NoDisplay" | "Hidden" => { if val == "true" { hidden = true; } }
                        "Type" => is_app = val == "Application",
                        _ => {}
                    }
                }
            }
            if hidden || !is_app || name.is_empty() || exec.is_empty() { continue; }
            // the program itself: first word of the command, without a path or a wrapper like env
            let words: Vec<&str> = exec.split_whitespace().filter(|w| !w.starts_with('%') && !w.contains('=')).collect();
            let first = words.iter().find(|w| **w != "env" && !w.starts_with('-')).copied().unwrap_or("");
            let bin = first.trim_matches('"').rsplit('/').next().unwrap_or("").to_string();
            let id = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            if !v.iter().any(|x| x.id == id) { v.push(DesktopApp { id, name, bin, icon, wm_class: wm }); }
        }
    }
    v.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    v
}

pub fn app_dirs() -> Vec<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let mut v = vec![PathBuf::from(&home).join(".local/share/applications"), PathBuf::from(&home).join(".local/share/flatpak/exports/share/applications")];
    let data = std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for d in data.split(':').filter(|d| !d.is_empty()) { v.push(PathBuf::from(d).join("applications")); }
    v.push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    v.push(PathBuf::from("/var/lib/snapd/desktop/applications"));
    v
}

static INSTALLED: OnceLock<Vec<DesktopApp>> = OnceLock::new();

/// Every program installed on this computer that shows up in the applications menu.
pub fn installed_apps() -> &'static [DesktopApp] { INSTALLED.get_or_init(|| installed_apps_from(&app_dirs())) }

/// The program a block listens to, in words: "desktop:firefox" -> "Firefox".
pub fn app_label(want: &str) -> String {
    match want {
        "Web Browser" => tr("Browser (any)").into(),
        "Any Application" => tr("Any program").into(),
        "Call App" => tr("Video call (Zoom, Skype, Teams…)").into(),
        w => {
            if let Some(id) = w.strip_prefix("desktop:") { return installed_apps().iter().find(|a| a.id == id).map(|a| a.name.clone()).unwrap_or_else(|| id.to_string()); }
            if let Some(n) = w.strip_prefix("name:") { let mut c = n.chars(); return c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default(); }
            w.to_string()
        }
    }
}

/// Does a running stream belong to the app the block asks for?
pub fn app_matches(want: &str, a: &AppInfo) -> bool { app_matches_in(want, a, installed_apps()) }

pub fn app_matches_in(want: &str, a: &AppInfo, installed: &[DesktopApp]) -> bool {
    let hay = format!("{} {} {}", a.name, a.binary, a.node).to_lowercase();
    match want {
        "Any Application" => true,
        "Web Browser" => BROWSERS.iter().any(|b| hay.contains(b)),
        "Call App" => CALL_APPS.iter().any(|b| hay.contains(b)),
        w => {
            if let Some(n) = w.strip_prefix("name:") { return hay.contains(&n.to_lowercase()); }
            if let Some(id) = w.strip_prefix("desktop:") {
                let Some(d) = installed.iter().find(|d| d.id == id) else { return hay.contains(&id.to_lowercase()) };
                let (n, b) = (a.name.to_lowercase(), a.binary.to_lowercase());
                return n == d.name.to_lowercase()
                    || (!d.bin.is_empty() && (b == d.bin.to_lowercase() || a.node.to_lowercase().contains(&d.bin.to_lowercase())))
                    || (!d.icon.is_empty() && a.icon == d.icon)
                    || (!d.wm_class.is_empty() && n == d.wm_class.to_lowercase());
            }
            a.name == w || a.binary == w
        }
    }
}

/// Opens the chosen program (with a web address, if given): the "Abrir um endereço" option.
pub fn launch_app(want: &str, url: &str) {
    let url = url.trim();
    let program = want.strip_prefix("desktop:").and_then(|id| installed_apps().iter().find(|d| d.id == id)).map(|d| d.bin.clone());
    let mut c = match (program, url.is_empty()) {
        (Some(bin), false) if !bin.is_empty() => { let mut c = std::process::Command::new(bin); c.arg(url); c }
        (Some(bin), true) if !bin.is_empty() => std::process::Command::new(bin),
        (_, false) => { let mut c = std::process::Command::new("xdg-open"); c.arg(url); c }
        _ => return,
    };
    let _ = c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, bin: &str, icon: &str) -> AppInfo { AppInfo { name: name.into(), binary: bin.into(), serial: "1".into(), node: format!("{bin}-node"), pid: 1, icon: icon.into() } }

    #[test]
    fn desktop_entries_are_read_into_a_program_list() {
        let dir = std::env::temp_dir().join(format!("kalango-audio-apps-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("spotify.desktop"), "[Desktop Entry]\nType=Application\nName=Spotify\nExec=env FOO=1 /opt/spotify/spotify %U\nIcon=spotify-client\n").unwrap();
        std::fs::write(dir.join("hidden.desktop"), "[Desktop Entry]\nType=Application\nName=Hidden\nExec=hidden\nNoDisplay=true\n").unwrap();
        std::fs::write(dir.join("link.desktop"), "[Desktop Entry]\nType=Link\nName=A link\nExec=x\n").unwrap();
        std::fs::write(dir.join("vlc.desktop"), "[Desktop Entry]\nType=Application\nName=VLC media player\nExec=/usr/bin/vlc --started-from-file %U\nIcon=vlc\n[Desktop Action Play]\nName=Other\nExec=other\n").unwrap();
        let apps = installed_apps_from(&[dir.clone(), PathBuf::from("/not/here")]);
        assert_eq!(apps.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), vec!["Spotify", "VLC media player"]);
        assert_eq!(apps[0].bin, "spotify");
        assert_eq!(apps[1].bin, "vlc");
        assert_eq!(apps[0].id, "spotify");
    }

    #[test]
    fn programs_are_matched_the_way_the_block_asks() {
        let apps = vec![
            DesktopApp { id: "spotify".into(), name: "Spotify".into(), bin: "spotify".into(), icon: "spotify-client".into(), wm_class: String::new() },
            DesktopApp { id: "org.videolan.VLC".into(), name: "VLC media player".into(), bin: "vlc".into(), icon: "vlc".into(), wm_class: String::new() },
        ];
        let (sp, vlc, ff, zoom) = (info("spotify", "spotify", "spotify-client"), info("VLC media player", "vlc", "vlc"), info("Firefox", "firefox", ""), info("ZOOM VoiceEngine", "zoom", ""));
        assert!(app_matches_in("desktop:spotify", &sp, &apps));
        assert!(!app_matches_in("desktop:spotify", &vlc, &apps));
        assert!(app_matches_in("desktop:org.videolan.VLC", &vlc, &apps));
        assert!(app_matches_in("Web Browser", &ff, &apps) && !app_matches_in("Web Browser", &sp, &apps));
        assert!(app_matches_in("Call App", &zoom, &apps) && !app_matches_in("Call App", &ff, &apps));
        assert!(app_matches_in("name:zoom", &zoom, &apps));
        assert!(app_matches_in("Any Application", &sp, &apps));
        assert!(app_matches_in("Firefox", &ff, &apps), "older saved choices (a plain name) still work");
        assert_eq!(app_label("name:spotify"), "Spotify");
        assert_eq!(app_label("Call App"), "Video call (Zoom, Skype, Teams…)");
    }
}

/// How many times the programs' streams were searched for (each one runs a `pw-dump`), for the self-test.
pub static SCANS: AtomicU64 = AtomicU64::new(0);

/// pw-record reading one program stream into a queue.
struct Reader {
    queue: Queue,
    pid: Arc<std::sync::atomic::AtomicI32>,
    alive: Arc<AtomicBool>,
    /// asked to end. The reader stores the pid and then looks at this; `end` sets this and then looks at the pid: one of
    /// the two always kills pw-record, so `stop` never waits for a process nobody told to end.
    quit: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// when it started, when it ended, and whether its end was already seen by the search (start_app)
    born: std::time::Instant,
    died: Arc<Mutex<Option<std::time::Instant>>>,
    noted: bool,
}

/// How long to wait before reading again a stream whose reader ended right after starting, `fails` times in a row:
/// 0.4 s, 0.8 s, 1.6 s ... up to 10 s. (Without this a stream that cannot be read was tried ten times a second.)
fn retry_after(fails: u32) -> std::time::Duration {
    std::time::Duration::from_millis((200u64 << fails.min(10)).min(10_000))
}

/// How long after a reader ended its stream is read again: at once, the new reader got only silence from a stream that
/// was playing (measured: a pw-record started up to 30 ms after the other died records zeros; from 50 ms on, the sound).
/// A reader that died right after starting waits longer each time (`retry_after`).
fn retry_after_death(fails: u32) -> std::time::Duration {
    if fails == 0 { std::time::Duration::from_millis(100) } else { retry_after(fails) }
}

/// Frames a stream played in this long.
fn unread_frames(time: std::time::Duration) -> u64 { time.as_micros() as u64 * 48 / 1000 }

/// A reader that ended this soon after starting did not get to read: the next try waits (`retry_after`).
const DIED_ON_OPENING: std::time::Duration = std::time::Duration::from_secs(1);

impl Reader {
    fn start(serial: &str, lost: Arc<AtomicU64>) -> Reader {
        use std::io::Read;
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let pid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let quit = Arc::new(AtomicBool::new(false));
        let died: Arc<Mutex<Option<std::time::Instant>>> = Default::default();
        let (q, p, a, qt, serial, d) = (queue.clone(), pid.clone(), alive.clone(), quit.clone(), serial.to_string(), died.clone());
        let handle = std::thread::spawn(move || {
            let child = std::process::Command::new("pw-record")
                .args(["--rate", "48000", "--channels", "2", "--format", "f32", "--latency", "20ms", "--target", &serial, "-"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn();
            let mut child = match child { Ok(c) => c, Err(_) => { *d.lock().unwrap() = Some(std::time::Instant::now()); a.store(false, Ordering::SeqCst); return; } };
            p.store(child.id() as i32, Ordering::SeqCst);
            if qt.load(Ordering::SeqCst) { let _ = child.kill(); }
            if let Some(mut out) = child.stdout.take() {
                let mut buf = [0u8; 8 * 240];
                let mut held = 0usize;
                loop {
                    match out.read(&mut buf[held..]) {
                        // (a read cut short by a signal is not the end of the stream)
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            // (a read may end in the middle of a frame: the rest of it comes with the next)
                            let have = held + n;
                            let whole = have - have % 8;
                            let over = jitter::push(&mut q.lock().unwrap(), buf[..whole].chunks_exact(8).map(|c| [f32::from_le_bytes([c[0], c[1], c[2], c[3]]), f32::from_le_bytes([c[4], c[5], c[6], c[7]])]));
                            lost.fetch_add(over, Ordering::Relaxed);
                            buf.copy_within(whole..have, 0);
                            held = have - whole;
                        }
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            *d.lock().unwrap() = Some(std::time::Instant::now());
            a.store(false, Ordering::SeqCst);
        });
        Reader { queue, pid, alive, quit, handle: Some(handle), born: std::time::Instant::now(), died, noted: false }
    }
    /// Tells pw-record to end, without waiting for it.
    fn end(&self) {
        self.quit.store(true, Ordering::SeqCst);
        let pid = self.pid.load(Ordering::SeqCst);
        if pid > 0 && self.alive.load(Ordering::SeqCst) { unsafe { libc::kill(pid, libc::SIGTERM); } }
    }
    fn stop(&mut self) {
        self.end();
        if let Some(h) = self.handle.take() { let _ = h.join(); }
    }
}

/// What one update of `pw-dump --monitor` means for the search of the programs' streams: true when a stream a program
/// plays (a Stream/Output/Audio node, as `list_apps` lists them) appeared, went away or became another one. `known` is
/// what was seen so far (id -> serial). Everything else in the graph is not a reason to search, and most of all not
/// what the search itself causes: each `pw-dump` it runs comes and goes as a client, and each reader is a
/// Stream/Input/Audio node with its links. Reacting to those made the search trigger itself, ten times a second.
pub(crate) fn graph_event(known: &mut std::collections::HashMap<u64, String>, update: &serde_json::Value) -> bool {
    let mut changed = false;
    for o in update.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        let Some(id) = o["id"].as_u64() else { continue };
        // (an object that went away comes with its id and no info)
        if o["info"].is_null() { changed |= known.remove(&id).is_some(); continue; }
        let p = &o["info"]["props"];
        if p["media.class"].as_str() != Some("Stream/Output/Audio") { continue; }
        let node = p["node.name"].as_str().unwrap_or("");
        if node.contains("kalango-audio") || node.contains("kalango_audio") { continue; }
        let serial = p["object.serial"].to_string();
        if known.insert(id, serial.clone()).as_ref() != Some(&serial) { changed = true; }
    }
    changed
}

/// Whether to search for the programs' streams now: once a second anyway, and sooner when the graph said a stream came
/// or went or a reader ended (`pending`), but then no more often than every 100 ms, and every 500 ms once `quick`
/// searches in a row were made that way (a graph that keeps changing costs two searches a second, not ten).
pub(crate) fn scan_due(since_ms: u128, pending: bool, quick: u32) -> bool {
    since_ms > 1000 || (pending && since_ms > if quick >= 2 { 500 } else { 100 })
}

/// `pw-dump --monitor` writes the objects of the sound graph that changed, as they change: when one of them is a
/// program's stream (`graph_event`) it is time to look for the program's streams, instead of waiting for the look once
/// a second. If it cannot run, the look once a second remains.
struct Watch {
    changed: Arc<AtomicBool>,
    pid: Arc<std::sync::atomic::AtomicI32>,
    quit: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Watch {
    fn start() -> Watch {
        use std::io::BufRead;
        let (changed, pid, quit) = (Arc::new(AtomicBool::new(false)), Arc::new(std::sync::atomic::AtomicI32::new(0)), Arc::new(AtomicBool::new(false)));
        let (c, p, qt) = (changed.clone(), pid.clone(), quit.clone());
        let handle = std::thread::spawn(move || {
            let child = std::process::Command::new("pw-dump").args(["--monitor", "--no-colors"]).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).spawn();
            let Ok(mut child) = child else { return };
            p.store(child.id() as i32, Ordering::SeqCst);
            if qt.load(Ordering::SeqCst) { let _ = child.kill(); }
            if let Some(out) = child.stdout.take() {
                // each update is a JSON array that ends with a "]" at the start of a line
                let (mut known, mut text) = (std::collections::HashMap::new(), String::new());
                for line in std::io::BufReader::new(out).lines() {
                    let Ok(line) = line else { break };
                    let end = line.starts_with(']');
                    if text.len() < 64 << 20 { text.push_str(&line); text.push('\n'); }
                    if !end { continue; }
                    if let Ok(update) = serde_json::from_str::<serde_json::Value>(&text) {
                        if graph_event(&mut known, &update) { c.store(true, Ordering::SeqCst); }
                    }
                    text.clear();
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            p.store(0, Ordering::SeqCst);
        });
        Watch { changed, pid, quit, handle: Some(handle) }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.quit.store(true, Ordering::SeqCst);
        let pid = self.pid.load(Ordering::SeqCst);
        if pid > 0 { unsafe { libc::kill(pid, libc::SIGTERM); } }
        if let Some(h) = self.handle.take() { let _ = h.join(); }
    }
}

impl Stream {
    /// Capture what one program (or every browser, or everything) is playing. This thread only finds the program's streams
    /// and starts or stops a reader for each: when a program's stream comes or goes (Watch), when a reader ended, and
    /// once a second anyway (`scan_due`). Listing the streams takes longer than a block lasts, so the engine never waits
    /// for it: it takes the sound with `take`.
    pub fn start_app(want: &str) -> Stream {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let readers: Readers = Arc::new(Mutex::new(vec![]));
        let (lost, gone) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicBool::new(false)));
        let (s, e, rd, want, lo, g) = (stop.clone(), error.clone(), readers.clone(), want.to_string(), lost.clone(), gone.clone());
        let handle = std::thread::spawn(move || {
            let watch = Watch::start();
            let mut last_scan = std::time::Instant::now() - std::time::Duration::from_secs(5);
            let (mut pending, mut quick) = (false, 0u32);
            // streams whose reader ended right after starting: how many times in a row, and when to try again
            // (and whether the new reader is still to be started)
            let mut retry: std::collections::HashMap<String, (u32, std::time::Instant, bool)> = Default::default();
            // streams that still play and whose reader ended: since when nobody reads them
            let mut unread: std::collections::HashMap<String, std::time::Instant> = Default::default();
            while !s.load(Ordering::Relaxed) {
                pending |= watch.changed.swap(false, Ordering::SeqCst) || rd.lock().unwrap().iter().any(|(_, r, _)| !r.noted && !r.alive.load(Ordering::SeqCst))
                    || retry.values().any(|(_, at, waiting)| *waiting && std::time::Instant::now() >= *at);
                let since = last_scan.elapsed().as_millis();
                if scan_due(since, pending, quick) {
                    quick = if pending { quick + 1 } else { 0 };
                    (last_scan, pending) = (std::time::Instant::now(), false);
                    SCANS.fetch_add(1, Ordering::Relaxed);
                    // (a listing that failed says nothing: the readers stay as they are, and the next search asks again.
                    // Taken for "nothing plays", it ended every reader, and their sound was lost without a word)
                    let Some(dump) = pw_dump() else {
                        // (with no reader at work, what is recorded is silence: that is said, on the block and on its
                        // recorders, instead of "waiting for the program", which is not known)
                        if !rd.lock().unwrap().iter().any(|(_, r, _)| r.alive.load(Ordering::SeqCst)) {
                            *e.lock().unwrap() = Some(tr("Could not list the programs that play sound (pw-dump failed)").to_string());
                            g.store(true, Ordering::SeqCst);
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        continue;
                    };
                    g.store(false, Ordering::SeqCst);
                    let found: Vec<AppInfo> = apps_in(&dump).into_iter().filter(|a| app_matches(&want, a)).collect();
                    for (ser, r, _) in rd.lock().unwrap().iter_mut() {
                        if r.noted || r.alive.load(Ordering::SeqCst) { continue; }
                        r.noted = true;
                        if found.iter().any(|a| &a.serial == ser) { unread.entry(ser.clone()).or_insert(r.died.lock().unwrap().unwrap_or_else(std::time::Instant::now)); }
                        let died = r.died.lock().unwrap().unwrap_or_else(std::time::Instant::now);
                        let fails = if r.born.elapsed() < DIED_ON_OPENING { retry.get(ser).map_or(0, |(n, _, _)| *n) + 1 } else { 0 };
                        retry.insert(ser.clone(), (fails, died + retry_after_death(fails), true));
                    }
                    retry.retain(|ser, _| found.iter().any(|a| &a.serial == ser));
                    let now = std::time::Instant::now();
                    // (a reader is started and stopped outside the lock: the engine never waits for a process. A stream
                    // whose reader ended while it still plays gets a new one)
                    let have: Vec<String> = rd.lock().unwrap().iter().filter(|(_, r, _)| r.alive.load(Ordering::SeqCst)).map(|(ser, _, _)| ser.clone()).collect();
                    let new: Vec<(String, Reader, Jitter)> =
                        found.iter().filter(|a| !have.contains(&a.serial) && retry.get(&a.serial).is_none_or(|(_, at, _)| now >= *at))
                            .map(|a| (a.serial.clone(), Reader::start(&a.serial, lo.clone()), Jitter::default())).collect();
                    for (ser, _, _) in &new { if let Some(entry) = retry.get_mut(ser) { entry.2 = false; } }
                    // (a stream that went away stays until the engine took its last sound: its reader is told to end, and
                    // leaves the list with the queue empty)
                    let (gone, none) = {
                        let mut g = rd.lock().unwrap();
                        let (keep, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut *g).into_iter().partition(|(ser, r, _)| {
                            let playing = found.iter().any(|a| &a.serial == ser);
                            if !playing { r.end(); }
                            (playing && r.alive.load(Ordering::SeqCst)) || !r.queue.lock().unwrap().is_empty()
                        });
                        *g = keep;
                        g.extend(new);
                        (gone, g.is_empty())
                    };
                    for (_, mut r, _) in gone { r.stop(); }
                    // what a stream played while nobody read it is lost for certain (it is in the listing, playing, and
                    // its reader was dead): counted up to now, and on until a reader of it is alive again
                    let reading: Vec<String> = rd.lock().unwrap().iter().filter(|(_, r, _)| r.alive.load(Ordering::SeqCst)).map(|(ser, _, _)| ser.clone()).collect();
                    unread.retain(|ser, from| {
                        if !found.iter().any(|a| &a.serial == ser) { return false; }
                        lo.fetch_add(unread_frames(from.elapsed()), Ordering::Relaxed);
                        *from = std::time::Instant::now();
                        !reading.contains(ser)
                    });
                    *e.lock().unwrap() = if none { Some(trf("Waiting for “{app}” to play some sound", &[("app", app_label(&want))])) } else { None };
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            for (_, mut r, _) in std::mem::take(&mut *rd.lock().unwrap()) { r.stop(); }
        });
        Stream { queue, stop, error, handle: Some(handle), readers: Some(readers), jitter: Mutex::new(Jitter::default()), lost, gone }
    }
}

#[cfg(test)]
#[path = "tests_capture.rs"]
mod tests_capture;
