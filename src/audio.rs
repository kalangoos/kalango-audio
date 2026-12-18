//! Sound card access through the system's ALSA library, loaded at run time (no build-time dependency).
use crate::i18n::{tr, trf};
use crate::dsp::Frame;
use libloading::Library;
use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void, CString};
use std::sync::atomic::{AtomicBool, Ordering};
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

/// What the capture of a program's sound did, counted since the process started: for the self-test and for whoever looks
/// for gaps in a recording.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CaptureStats {
    /// blocks the engine took from a program stream that was giving sound
    pub blocks: u64,
    /// times a stream that was giving sound ran dry (the program stopped, or its sound came later than the buffer covers),
    /// and the frames of silence that completed those blocks
    pub dry: u64,
    pub padded: u64,
    /// the frames waiting in the stream's queue, summed over those blocks (the delay the buffer adds: depth / blocks)
    pub depth: u64,
    /// frames thrown away because the engine stopped taking for a while and the queue held far more than the buffer keeps
    pub trimmed: u64,
}

static STATS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];
fn count(i: usize, n: u64) { STATS[i].fetch_add(n, Ordering::Relaxed); }

pub fn capture_stats() -> CaptureStats {
    let v = |i: usize| STATS[i].load(Ordering::Relaxed);
    CaptureStats { blocks: v(0), dry: v(1), padded: v(2), depth: v(3), trimmed: v(4) }
}

/// The buffer between a program stream, whose sound arrives in bursts (pw-record writes one graph cycle at a time: 1024
/// frames every 21 ms is common, while the engine takes 480 every 10 ms), and the engine. Without it a block that came due
/// before the next burst was completed with silence: gaps of up to 10 ms in the middle of the sound.
///
/// It gives nothing until the queue holds the largest burst seen plus a margin, then gives whole blocks. When the queue
/// runs dry the program stopped: what is left goes out, silence follows for as long as the stop lasts (the engine keeps
/// its clock, so the recording stays in step), and the buffer fills again before the sound resumes. The delay it adds is
/// bounded: the margin plus one burst, at most MAX_PREBUFFER; when the engine itself stopped for a while (it skips that
/// time, and the recording with it) the sound that piled up meanwhile is thrown away, back to that delay.
#[derive(Default)]
pub struct Jitter {
    primed: bool,
    /// the queue's length after the last pull, and the most it grew between two pulls
    seen: usize,
    burst: usize,
}

/// The margin kept under the largest burst: how late a burst may come without a gap (20 ms).
pub const PREBUFFER: usize = 2 * CHUNK;
/// The most the buffer waits for before giving sound (100 ms), whatever the bursts were.
pub const MAX_PREBUFFER: usize = 10 * CHUNK;

impl Jitter {
    /// How many frames have to be waiting, beyond the block asked for, before sound starts (or starts again).
    pub fn target(&self) -> usize { (self.burst + PREBUFFER).min(MAX_PREBUFFER) }

    /// Adds the next block of the queue to `out`, or nothing while the buffer fills. Returns the frames given.
    pub fn pull(&mut self, q: &mut VecDeque<Frame>, out: &mut [Frame]) -> usize {
        let n = out.len();
        // far more waiting than bursts explain: the engine stopped taking for a while (and skipped that time)
        let keep = self.target() + n;
        if self.primed && q.len() > keep + 2 * self.burst + MAX_PREBUFFER {
            count(4, (q.len() - keep) as u64);
            q.drain(..q.len() - keep);
        } else if q.len() > self.seen {
            // (a burst is never taken for more than MAX_PREBUFFER, whatever arrived at once)
            self.burst = self.burst.max((q.len() - self.seen).min(MAX_PREBUFFER));
        }
        let give = if self.primed {
            count(0, 1);
            count(3, q.len() as u64);
            if q.len() >= n { n } else {
                self.primed = false;
                count(1, 1);
                count(2, (n - q.len()) as u64);
                q.len()
            }
        } else if q.len() >= self.target() + n {
            self.primed = true;
            count(0, 1);
            count(3, q.len() as u64);
            n
        } else { 0 };
        for (o, f) in out.iter_mut().zip(q.drain(..give)) { o[0] += f[0]; o[1] += f[1]; }
        self.seen = q.len();
        give
    }

    /// The same for a stream that ended: what is left goes out now, there is no more sound to wait for.
    pub fn drain(&mut self, q: &mut VecDeque<Frame>, out: &mut [Frame]) -> usize {
        let give = q.len().min(out.len());
        for (o, f) in out.iter_mut().zip(q.drain(..give)) { o[0] += f[0]; o[1] += f[1]; }
        (self.primed, self.seen) = (false, q.len());
        give
    }
}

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
}

type Readers = Arc<Mutex<Vec<(String, Reader, Jitter)>>>;

impl Stream {
    /// The next block of a capture, for the engine: a device gives what its queue has, and silence for what it does not;
    /// a program's sound comes through each stream's buffer (Jitter), mixed.
    pub fn take(&self, out: &mut [Frame]) {
        match &self.readers {
            Some(readers) => {
                out.fill([0.0; 2]);
                for (_, r, jitter) in readers.lock().unwrap().iter_mut() {
                    let mut q = r.queue.lock().unwrap();
                    if r.alive.load(Ordering::Relaxed) { jitter.pull(&mut q, out); } else { jitter.drain(&mut q, out); }
                }
            }
            None => {
                let mut q = self.queue.lock().unwrap();
                for o in out.iter_mut() { *o = q.pop_front().unwrap_or([0.0; 2]); }
            }
        }
    }

    pub fn start(device: &str, capture: bool) -> Stream {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let (q, s, e, dev) = (queue.clone(), stop.clone(), error.clone(), device.to_string());
        let handle = std::thread::spawn(move || {
            let pcm = match open(&dev, capture) {
                Ok(p) => p,
                Err(m) => { *e.lock().unwrap() = Some(m); return; }
            };
            let a = alsa().unwrap();
            let mut buf = vec![0f32; CHUNK * 2];
            while !s.load(Ordering::Relaxed) {
                unsafe {
                    if capture {
                        let n = (a.readi)(pcm.0, buf.as_mut_ptr() as *mut c_void, CHUNK as c_ulong);
                        if n < 0 { (a.recover)(pcm.0, n as c_int, 1); continue; }
                        let mut g = q.lock().unwrap();
                        for i in 0..n as usize { g.push_back([buf[2 * i], buf[2 * i + 1]]); }
                        while g.len() > 48000 { g.pop_front(); }
                    } else {
                        {
                            let mut g = q.lock().unwrap();
                            for i in 0..CHUNK {
                                let f = g.pop_front().unwrap_or([0.0, 0.0]);
                                buf[2 * i] = f[0].clamp(-1.0, 1.0);
                                buf[2 * i + 1] = f[1].clamp(-1.0, 1.0);
                            }
                        }
                        let n = (a.writei)(pcm.0, buf.as_ptr() as *const c_void, CHUNK as c_ulong);
                        if n < 0 { (a.recover)(pcm.0, n as c_int, 1); }
                    }
                }
            }
            unsafe { (a.close)(pcm.0); }
        });
        Stream { queue, stop, error, handle: Some(handle), readers: None }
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
pub fn list_apps() -> Vec<AppInfo> {
    let out = match std::process::Command::new("pw-dump").stderr(std::process::Stdio::null()).output() {
        Ok(o) => o,
        Err(_) => return vec![],
    };
    let v: serde_json::Value = match serde_json::from_slice(&out.stdout) { Ok(v) => v, Err(_) => return vec![] };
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

    /// A program stream fed by hand: no pw-record, no thread.
    fn fed_stream() -> (Stream, Queue) {
        let q: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let reader = Reader { queue: q.clone(), pid: Arc::new(std::sync::atomic::AtomicI32::new(0)), alive: Arc::new(AtomicBool::new(true)), handle: None };
        let readers: Readers = Arc::new(Mutex::new(vec![("1".into(), reader, Jitter::default())]));
        (Stream { queue: Arc::new(Mutex::new(VecDeque::new())), stop: Arc::new(AtomicBool::new(false)), error: Arc::new(Mutex::new(None)), handle: None, readers: Some(readers) }, q)
    }

    /// The engine taking a block every 10 ms from a stream whose sound arrives `burst` frames at a time, each burst up to
    /// `late` microseconds late; the sound is a count (1, 2, 3…), so a gap or a lost frame shows. With `pause`, the program
    /// stops giving sound from that moment for that long (microseconds). Returns every frame taken, in order.
    fn engine_takes(burst: usize, late: u64, total_us: u64, pause: Option<(u64, u64)>) -> Vec<f32> {
        let (stream, q) = fed_stream();
        let period = burst as u64 * 1_000_000 / 48_000;
        let (mut sent, mut seed, mut out) = (0u32, 12345u64, vec![]);
        let (mut next_burst, mut t) = (0u64, 0u64);
        while t < total_us {
            loop {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let due = next_burst + if late == 0 { 0 } else { (seed >> 33) % late };
                if due > t { break; }
                if !pause.is_some_and(|(at, len)| next_burst >= at && next_burst < at + len) {
                    let mut g = q.lock().unwrap();
                    for _ in 0..burst { sent += 1; g.push_back([sent as f32, sent as f32]); }
                }
                next_burst += period;
            }
            let mut block = vec![[0f32; 2]; CHUNK];
            stream.take(&mut block);
            out.extend(block.iter().map(|f| f[0]));
            t += 10_000;
        }
        out
    }

    #[test]
    fn sound_that_arrives_in_bursts_is_recorded_without_gaps() {
        // 1024 frames every 21.3 ms (the common graph cycle), 256 and 2048, on time and up to 15 ms late
        for (burst, late) in [(1024, 0), (1024, 15_000), (256, 15_000), (2048, 15_000), (480, 0)] {
            let out = engine_takes(burst, late, 60_000_000, None);
            let first = out.iter().position(|v| *v != 0.0).expect("the sound came out");
            assert_eq!(out[first], 1.0, "nothing is lost at the start (bursts of {burst})");
            for (i, w) in out[first..].windows(2).enumerate() {
                assert_eq!(w[1], w[0] + 1.0, "bursts of {burst}, up to {late} us late: a gap or a jump {} frames into the sound", i + 1);
            }
            // the delay the buffer adds is bounded: the margin, one burst and the block being taken
            assert!(first <= MAX_PREBUFFER.max(2 * burst + PREBUFFER) + 2 * CHUNK, "bursts of {burst}: the sound started {first} frames late");
        }
    }

    #[test]
    fn a_program_that_stops_gives_silence_for_as_long_as_it_stops_and_loses_nothing() {
        // the program plays for 5 s, stops for 2 s, and plays again
        let out = engine_takes(1024, 5_000, 12_000_000, Some((5_000_000, 2_000_000)));
        let sound: Vec<f32> = out.iter().copied().filter(|v| *v != 0.0).collect();
        for w in sound.windows(2) { assert_eq!(w[1], w[0] + 1.0, "no frame is lost or repeated around the stop"); }
        // the silence in the middle lasts what the stop lasted, give or take the buffer filling again
        let first = out.iter().position(|v| *v != 0.0).unwrap();
        let stop_at = first + out[first..].iter().position(|v| *v == 0.0).expect("silence while the program is stopped");
        let silent = out[stop_at..].iter().position(|v| *v != 0.0).expect("the sound comes back");
        let tail = out[stop_at..stop_at + silent].len();
        assert!((tail as i64 - 96_000).unsigned_abs() as usize <= MAX_PREBUFFER + 1024, "a stop of 2 s became {tail} frames of silence");
        // and the sound is where it would be: as late after the stop as before it, within one burst and the margin
        let (before, after) = (first as i64, (stop_at + silent) as i64 - (out[stop_at + silent] as i64 - 1) - 96_000);
        assert!((after - before).unsigned_abs() as usize <= 1024 + PREBUFFER + CHUNK, "the sound was {before} frames late before the stop and {after} after it");
    }

    #[test]
    fn an_engine_that_stopped_for_a_while_does_not_leave_the_sound_late_for_good() {
        let (stream, q) = fed_stream();
        let burst = |sent: &mut u32| { let mut g = q.lock().unwrap(); for _ in 0..1024 { *sent += 1; g.push_back([*sent as f32, 0.0]); } };
        let mut take = || { let mut b = vec![[0f32; 2]; CHUNK]; stream.take(&mut b); b.iter().map(|f| f[0]).collect::<Vec<_>>() };
        let (mut sent, mut out) = (0u32, vec![]);
        // 2 s as usual: a burst every 21.3 ms, a block every 10 ms
        for tick in 0..200u64 { if tick * 10_000 / 21_333 != (tick + 1) * 10_000 / 21_333 || tick == 0 { burst(&mut sent); } out.extend(take()); }
        let waiting = |q: &Queue| q.lock().unwrap().len();
        let usual = waiting(&q);
        // the engine stops for 0.7 s (it skips that time: no blocks are taken), the sound keeps arriving
        for _ in 0..33 { burst(&mut sent); }
        assert!(waiting(&q) > usual + 30_000);
        let back = take();
        assert!(waiting(&q) <= usual + 1024, "{} frames waiting after the stop, {usual} before it", waiting(&q));
        // one jump forward, and from there the sound goes on in order
        assert!(back[0] > out.iter().copied().fold(0.0, f32::max) + 30_000.0);
        for w in back.windows(2) { assert_eq!(w[1], w[0] + 1.0); }
    }

    #[test]
    fn a_stream_that_ends_gives_its_last_sound() {
        // less than the buffer waits for: while the stream lives nothing comes out; once it ended, all of it does
        let (stream, q) = fed_stream();
        for i in 0..700 { q.lock().unwrap().push_back([i as f32 + 1.0, 0.0]); }
        let mut block = vec![[0f32; 2]; CHUNK];
        stream.take(&mut block);
        assert!(block.iter().all(|f| f[0] == 0.0), "the buffer is still filling");
        stream.readers.as_ref().unwrap().lock().unwrap()[0].1.alive.store(false, Ordering::Relaxed);
        let mut got = vec![];
        for _ in 0..3 { stream.take(&mut block); got.extend(block.iter().map(|f| f[0]).filter(|v| *v != 0.0)); }
        assert_eq!(got, (1..=700).map(|i| i as f32).collect::<Vec<_>>());
    }

    #[test]
    fn a_program_with_no_sound_yet_is_silence_and_two_streams_are_mixed() {
        let (stream, q) = fed_stream();
        let mut block = vec![[9f32; 2]; CHUNK];
        stream.take(&mut block);
        assert!(block.iter().all(|f| *f == [0.0; 2]), "nothing in the queue: silence, whatever was in the block");
        let q2: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let second = Reader { queue: q2.clone(), pid: Arc::new(std::sync::atomic::AtomicI32::new(0)), alive: Arc::new(AtomicBool::new(true)), handle: None };
        stream.readers.as_ref().unwrap().lock().unwrap().push(("2".into(), second, Jitter::default()));
        for _ in 0..MAX_PREBUFFER + 2 * CHUNK { q.lock().unwrap().push_back([0.25, 0.25]); q2.lock().unwrap().push_back([0.5, -0.5]); }
        stream.take(&mut block);
        assert!(block.iter().all(|f| *f == [0.75, -0.25]), "the two streams, added: {:?}", block[0]);
    }
}

struct Reader {
    queue: Queue,
    pid: Arc<std::sync::atomic::AtomicI32>,
    alive: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Reader {
    fn start(serial: &str) -> Reader {
        use std::io::Read;
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let pid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let alive = Arc::new(AtomicBool::new(true));
        let (q, p, a, serial) = (queue.clone(), pid.clone(), alive.clone(), serial.to_string());
        let handle = std::thread::spawn(move || {
            let child = std::process::Command::new("pw-record")
                .args(["--rate", "48000", "--channels", "2", "--format", "f32", "--latency", "20ms", "--target", &serial, "-"])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::null())
                .spawn();
            let mut child = match child { Ok(c) => c, Err(_) => { a.store(false, Ordering::Relaxed); return; } };
            p.store(child.id() as i32, Ordering::Relaxed);
            if let Some(mut out) = child.stdout.take() {
                let mut buf = [0u8; 8 * 240];
                loop {
                    match out.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut g = q.lock().unwrap();
                            for c in buf[..n - n % 8].chunks_exact(8) {
                                g.push_back([f32::from_le_bytes([c[0], c[1], c[2], c[3]]), f32::from_le_bytes([c[4], c[5], c[6], c[7]])]);
                            }
                            while g.len() > 24000 { g.pop_front(); }
                        }
                    }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            a.store(false, Ordering::Relaxed);
        });
        Reader { queue, pid, alive, handle: Some(handle) }
    }
    /// Tells pw-record to end, without waiting for it.
    fn end(&self) {
        let pid = self.pid.load(Ordering::Relaxed);
        if pid > 0 && self.alive.load(Ordering::Relaxed) { unsafe { libc::kill(pid, libc::SIGTERM); } }
    }
    fn stop(&mut self) {
        self.end();
        if let Some(h) = self.handle.take() { let _ = h.join(); }
    }
}

impl Stream {
    /// Capture what one program (or every browser, or everything) is playing. This thread only finds the program's streams
    /// (once a second: listing them takes longer than a block lasts) and starts or stops a reader for each; the engine
    /// takes the sound with `take`.
    pub fn start_app(want: &str) -> Stream {
        let queue: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let readers: Readers = Arc::new(Mutex::new(vec![]));
        let (s, e, rd, want) = (stop.clone(), error.clone(), readers.clone(), want.to_string());
        let handle = std::thread::spawn(move || {
            let mut last_scan = std::time::Instant::now() - std::time::Duration::from_secs(5);
            while !s.load(Ordering::Relaxed) {
                if last_scan.elapsed().as_millis() > 1000 {
                    last_scan = std::time::Instant::now();
                    let found: Vec<AppInfo> = list_apps().into_iter().filter(|a| app_matches(&want, a)).collect();
                    // (a reader is stopped and started outside the lock: the engine never waits for a process)
                    let have: Vec<String> = rd.lock().unwrap().iter().map(|(ser, _, _)| ser.clone()).collect();
                    let new: Vec<(String, Reader, Jitter)> =
                        found.iter().filter(|a| !have.contains(&a.serial)).map(|a| (a.serial.clone(), Reader::start(&a.serial), Jitter::default())).collect();
                    // (a stream that went away stays until the engine took its last sound: its reader is told to end, and
                    // leaves the list with the queue empty)
                    let (gone, none) = {
                        let mut g = rd.lock().unwrap();
                        let (keep, gone): (Vec<_>, Vec<_>) = std::mem::take(&mut *g).into_iter().partition(|(ser, r, _)| {
                            let playing = found.iter().any(|a| &a.serial == ser);
                            if !playing { r.end(); }
                            (playing && r.alive.load(Ordering::Relaxed)) || !r.queue.lock().unwrap().is_empty()
                        });
                        *g = keep;
                        g.extend(new);
                        (gone, g.is_empty())
                    };
                    for (_, mut r, _) in gone { r.stop(); }
                    *e.lock().unwrap() = if none { Some(trf("Waiting for “{app}” to play some sound", &[("app", app_label(&want))])) } else { None };
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            for (_, mut r, _) in std::mem::take(&mut *rd.lock().unwrap()) { r.stop(); }
        });
        Stream { queue, stop, error, handle: Some(handle), readers: Some(readers) }
    }
}
