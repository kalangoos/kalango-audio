//! The audio graph: runs the blocks of a session in order, ten milliseconds at a time.
use crate::i18n::{tr, trf};
use crate::audio::{Stream, CHUNK};
use crate::dsp::{db_to_lin, lin_to_db, Dsp, Frame, SR};
use crate::media::Tags;
use crate::model::{is_source, Block};
use std::collections::HashMap;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default)]
pub struct Meter { pub peak: [f32; 2], pub rms: [f32; 2] }

#[derive(Clone, Default)]
pub struct RecStatus {
    pub file: String,
    pub seconds: f64,
    pub bytes: u64,
    pub state: String, // "recording", "paused", "silent", "finished", "error: ..."
}

#[derive(Default)]
pub struct Shared {
    pub blocks: Mutex<Vec<Block>>,
    pub session_name: Mutex<String>,
    pub meters: Mutex<HashMap<u64, Meter>>,
    pub rec: Mutex<HashMap<u64, RecStatus>>,
    pub errors: Mutex<HashMap<u64, String>>,
    pub events: Mutex<Vec<FileEnd>>,
    /// the session's sample rate for recordings (0 = 48000)
    pub session_rate: std::sync::atomic::AtomicU32,
    /// how busy the audio thread is, in thousandths of the time it has for each 10 ms of sound
    pub load: std::sync::atomic::AtomicU32,
    /// chunks that took longer than the sound they carried (the sound may have glitched)
    pub overruns: std::sync::atomic::AtomicU32,
    /// the passes of the audio thread that took long or started late, each with where the time went (the last SLOW_KEPT)
    pub slow: Mutex<Vec<SlowTick>>,
    /// sound the audio thread skipped because it fell too far behind to catch up, in microseconds
    pub skipped_us: std::sync::atomic::AtomicU64,
    /// frames that did not reach a file because its writer's queue was full, the longest one write took (microseconds)
    /// and the most blocks that waited for a writer
    pub unwritten: std::sync::atomic::AtomicU64,
    pub slowest_write_us: std::sync::atomic::AtomicU64,
    pub most_queued: std::sync::atomic::AtomicU64,
    /// the threads still finishing a file (the engine waits for them when it ends)
    closing: Closing,
    /// blocks waiting for all the writers of this engine together (ALL_WRITERS_BLOCKS)
    writers_queued: Arc<AtomicU64>,
    /// frames of captured sound lost for certain before they reached the engine, by the block that captures
    /// (Stream::take_lost), and, for every recorder, the capturing blocks whose sound reaches it (`capture_sources`):
    /// a loss is told on the recorders that record that source, and on no other
    pub capture_lost: Mutex<HashMap<u64, u64>>,
    feeds: Mutex<HashMap<u64, Vec<u64>>>,
    /// the capturing blocks whose device is not there (it does not open, or was disconnected), with what to say: told
    /// on the recorders that record them, for as long as it lasts
    pub capture_gone: Mutex<HashMap<u64, String>>,
}

/// For every recorder, the blocks that capture sound (a device, a program) and reach it through the connections.
fn capture_sources(blocks: &[Block]) -> HashMap<u64, Vec<u64>> {
    let mut feeds: HashMap<u64, Vec<u64>> = HashMap::new();
    for source in blocks.iter().filter(|b| is_source(&b.kind) && b.kind != "test_tone") {
        let (mut seen, mut todo) = (vec![], vec![source.id]);
        while let Some(id) = todo.pop() {
            if seen.contains(&id) { continue; }
            seen.push(id);
            let Some(b) = blocks.iter().find(|b| b.id == id) else { continue };
            if b.kind == "recorder" { feeds.entry(id).or_default().push(source.id); }
            todo.extend(&b.outs);
        }
    }
    feeds
}

type Closing = Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>;

/// One pass of the audio thread (10 ms of sound) that took more than SLOW_US or started that late: where the time went,
/// in microseconds. Kept in memory only, for the self-test and for whoever looks for a recording that skipped.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SlowTick {
    /// when, in milliseconds since the session started
    pub at_ms: u64,
    /// how late the pass started (the thread was not woken on time)
    pub late: u64,
    /// taking the session's blocks and the other locks shared with the interface
    pub locks: u64,
    /// the sources: taking the sound of devices and programs, opening them
    pub capture: u64,
    /// the recorders: opening a file, writing (or handing the sound to the writer), finishing a file
    pub open: u64,
    pub write: u64,
    pub close: u64,
    /// sending to the encoders of live streams and to the transcription, and to the output devices
    pub sinks: u64,
    /// everything else: the effects and the meters
    pub dsp: u64,
    pub total: u64,
}

pub const SLOW_US: u64 = 20_000;
pub const SLOW_KEPT: usize = 200;

pub struct Engine {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    pub shared: Arc<Shared>,
}

impl Engine {
    pub fn start(blocks: Vec<Block>, name: &str) -> Engine { Engine::start_with_rate(blocks, name, 0) }

    pub fn start_with_rate(blocks: Vec<Block>, name: &str, rate: u32) -> Engine {
        let shared = Arc::new(Shared::default());
        shared.session_rate.store(rate, Ordering::Relaxed);
        *shared.blocks.lock().unwrap() = blocks;
        *shared.session_name.lock().unwrap() = name.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let (sh, st) = (shared.clone(), stop.clone());
        let handle = std::thread::spawn(move || run(sh, st));
        Engine { stop, handle: Some(handle), shared }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() { let _ = h.join(); }
    }
}

// ---------------- recording ----------------

/// The file of a recording. In the tests a file can be given a size it cannot grow past, which is what a full disk does:
/// writing past it fails with "no space left", writing over what is there still works.
struct Out {
    f: std::fs::File,
    #[cfg(test)]
    limit: u64,
    #[cfg(test)]
    at: u64,
}

/// (tests: files whose path contains the text cannot grow past the size)
#[cfg(test)]
static FULL_AT: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

impl Out {
    fn new(f: std::fs::File, _path: &std::path::Path) -> Out {
        #[cfg(test)]
        {
            let limit = FULL_AT.lock().unwrap().iter().find(|(part, _)| _path.to_string_lossy().contains(part.as_str())).map_or(u64::MAX, |(_, size)| *size);
            Out { f, limit, at: 0 }
        }
        #[cfg(not(test))]
        Out { f }
    }
}

impl Write for Out {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        #[cfg(test)]
        if self.at + b.len() as u64 > self.limit { return Err(std::io::Error::from_raw_os_error(libc::ENOSPC)); }
        let n = self.f.write(b)?;
        #[cfg(test)]
        { self.at += n as u64; }
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> { self.f.flush() }
}

impl Seek for Out {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let at = self.f.seek(to)?;
        #[cfg(test)]
        { self.at = at; }
        Ok(at)
    }
}

enum Writer {
    Wav(hound::WavWriter<BufWriter<Out>>),
    Aiff { f: BufWriter<Out>, frames: u32, bits: u16, rate: u32, channels: u16 },
    Ffmpeg { child: std::process::Child, stdin: Option<std::process::ChildStdin> },
}

/// Linear resampler for the recorder's sample-rate choice.
struct Resampler {
    ratio: f32, // input frames per output frame
    pos: f32,
    last: Frame,
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self { Resampler { ratio: from as f32 / to as f32, pos: 0.0, last: [0.0; 2] } }
    fn run(&mut self, input: &[Frame]) -> Vec<Frame> {
        if (self.ratio - 1.0).abs() < 1e-6 { return input.to_vec(); }
        let mut out = vec![];
        // position 0 is the previous chunk's last frame, 1.. are this chunk's frames
        while self.pos < input.len() as f32 {
            let i = self.pos.floor() as isize;
            let fr = self.pos - self.pos.floor();
            let a = if i < 0 { self.last } else { input[i as usize] };
            let b = input[((i + 1).max(0) as usize).min(input.len() - 1)];
            out.push([a[0] + (b[0] - a[0]) * fr, a[1] + (b[1] - a[1]) * fr]);
            self.pos += self.ratio;
        }
        self.pos -= input.len() as f32;
        if let Some(l) = input.last() { self.last = *l; }
        out
    }
}

struct Recording {
    writer: Writer,
    path: String,
    frames: u64,
    bytes: u64,
    rng: u64,
    err: [f32; 2],
    channels: u16,
    resamp: Resampler,
    tags: Tags,
    /// why the file stopped being written (the disk is full, the encoder went away): nothing more is written to it
    failed: Option<String>,
    /// frames written since the header last said how long the file is (WAV and AIFF: HEADER_EVERY)
    since_header: u64,
}

/// A WAV or AIFF header is brought up to date this often (frames): the file of a recording that was cut short because
/// the program was killed or the disk filled up is readable up to the last time, instead of saying it is empty. Nothing
/// here asks the system to put the file on the disk (no fsync): when the power goes, or the system stops, what the
/// system had not written yet is lost, and that can be more than this.
const HEADER_EVERY: u64 = SR as u64;

/// A WAV or AIFF says its size in 32 bits. The recorder goes on in a new file before a file gets there (`roll_at`, with
/// room for what is still waiting for the writer), and a writer never writes past the size the header can say: without
/// this the count wrapped around, and the header of a 3-hour file said 5 seconds.
const ROLL_AT: u64 = 4_000_000_000;
/// (bytes a block waiting for the writer may become: 32 bits, two channels, four times the engine's rate)
const QUEUED_BLOCK_BYTES: u64 = CHUNK as u64 * 8 * 4;

/// (tests: files whose path contains the text go on in a new file at this size)
#[cfg(test)]
static ROLL_AT_TEST: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

/// The size at which the recording of this file goes on in the next one; None for a file with no such limit (what an
/// encoder writes).
fn roll_at(path: &str) -> Option<u64> {
    let ext = std::path::Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if !matches!(ext.as_str(), "wav" | "aiff") { return None; }
    #[cfg(test)]
    if let Some((_, size)) = ROLL_AT_TEST.lock().unwrap().iter().find(|(part, _)| path.contains(part.as_str())) { return Some(*size); }
    Some(ROLL_AT)
}

// ---- names reserved for an encoder

/// The list of the names reserved for an encoder that has not written yet ("pid<TAB>path" lines). A reservation is an
/// empty file; if the program dies between reserving and the encoder writing, the empty file stays. At the next start
/// the ones in this list whose program is gone and that are still empty are removed (`sweep_reservations`): only a
/// file this program created, by this list, and with nothing in it.
fn reservations_file() -> std::path::PathBuf {
    #[cfg(test)]
    let base = test_home().join("state");
    #[cfg(not(test))]
    let base = std::env::var("XDG_STATE_HOME").map(std::path::PathBuf::from).unwrap_or_else(|_| {
        std::path::PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| ".".into())).join(".local").join("state")
    });
    base.join("kalango").join("audio").join("reservations")
}

static RESERVATIONS: Mutex<()> = Mutex::new(());

/// The line of the list for a file reserved by process `pid`: the process, the file's device and inode numbers, when it
/// was last written and when it was created (nanoseconds; 0 where the system does not say), and its path with the
/// folder's links resolved. None when the file is not there or is not a plain file.
fn reservation_line(pid: u32, path: &std::path::Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let folder = std::fs::canonicalize(path.parent()?).ok()?;
    let real = folder.join(path.file_name()?);
    let m = std::fs::symlink_metadata(&real).ok()?;
    if !m.is_file() { return None; }
    let born = m.created().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
    Some(format!("{pid}\t{}\t{}\t{}\t{born}\t{}", m.dev(), m.ino(), m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128, real.to_string_lossy()))
}

fn note_reservation(list: &std::path::Path, path: &std::path::Path) {
    let _g = RESERVATIONS.lock().unwrap();
    let Some(line) = reservation_line(std::process::id(), path) else { return };
    if let Some(dir) = list.parent() { let _ = std::fs::create_dir_all(dir); }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(list) { let _ = writeln!(f, "{line}"); }
}

fn forget_reservation(list: &std::path::Path, path: &std::path::Path) {
    let _g = RESERVATIONS.lock().unwrap();
    let Ok(text) = std::fs::read_to_string(list) else { return };
    let real = path.parent().and_then(|p| std::fs::canonicalize(p).ok()).zip(path.file_name()).map(|(folder, name)| folder.join(name)).unwrap_or_else(|| path.to_path_buf());
    let (pid, real) = (std::process::id().to_string(), real.to_string_lossy().to_string());
    let mine = |l: &str| { let f: Vec<&str> = l.splitn(6, '\t').collect(); f.len() == 6 && f[0] == pid && f[5] == real };
    let rest: String = text.lines().filter(|l| !mine(l)).map(|l| format!("{l}\n")).collect();
    let _ = std::fs::write(list, rest);
}

/// Removes the reservations left by programs that are gone (see `reservations_file`). A file is removed only when all
/// of this holds: the process that reserved it is gone; the path, with no link in its folders, leads to a plain file;
/// that file is empty; and it is the very file that was reserved (the same device and inode numbers, not written to
/// and not created again since, by the times the list has). A line that says anything else is dropped and its file is
/// left alone. `own_is_gone`: at the start of the program nothing of this process is reserved yet, so a line with its
/// number is from an older process. Returns the files removed.
pub fn sweep_reservations(list: &std::path::Path, own_is_gone: bool) -> Vec<std::path::PathBuf> {
    let _g = RESERVATIONS.lock().unwrap();
    let Ok(text) = std::fs::read_to_string(list) else { return vec![] };
    let (mut keep, mut removed) = (String::new(), vec![]);
    for line in text.lines() {
        let f: Vec<&str> = line.splitn(6, '\t').collect();
        if f.len() != 6 { continue; }
        // (process numbers 0, 1 and negative ones are never a program of ours: such a line is not believed)
        let Ok(pid) = f[0].parse::<i32>() else { continue };
        if pid <= 1 { continue; }
        // (kill with signal 0 asks only whether the process is there; "not permitted" means it is)
        let there = unsafe { libc::kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
        if there && !(own_is_gone && pid == std::process::id() as i32) { keep.push_str(line); keep.push('\n'); continue; }
        let path = std::path::PathBuf::from(f[5]);
        // the file as it is now says the same as the line did when it was reserved (a path that goes through a link
        // now does not: the line has the path with its folders resolved), and it is empty
        let same = reservation_line(pid as u32, &path).is_some_and(|now| now == line);
        if same && std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.len() == 0) && std::fs::remove_file(&path).is_ok() { removed.push(path); }
    }
    let _ = std::fs::write(list, keep);
    removed
}

/// At the start of the program.
pub fn sweep_reservations_at_start() { sweep_reservations(&reservations_file(), true); }

fn write_error(e: impl std::fmt::Display) -> String { trf("could not write the file: {err}", &[("err", e.to_string())]) }

/// A file that has just been finished (it raises the "recording finished" automation event).
#[derive(Clone, Debug)]
pub struct FileEnd {
    pub block: u64,
    pub path: String,
    pub seconds: f64,
    pub size: u64,
}

pub fn tags_from_params(p: &crate::model::Params) -> Tags {
    Tags {
        title: p.text("tag_title", ""), artist: p.text("tag_artist", ""), album: p.text("tag_album", ""), genre: p.text("tag_genre", ""),
        comment: p.text("tag_comment", ""), year: p.text("tag_year", ""), track: p.text("tag_track", ""), track_count: p.text("tag_trackcount", ""),
        disc: p.text("tag_disc", ""), disc_count: p.text("tag_disccount", ""), compilation: p.num("tag_compilation", 0.0) > 0.5, art: p.text("tag_art", ""),
    }
}

pub fn ffmpeg_available() -> bool {
    std::env::var_os("PATH").map(|p| std::env::split_paths(&p).any(|d| d.join("ffmpeg").is_file())).unwrap_or(false)
}

pub fn format_ext(fmt: &str) -> &'static str {
    match fmt { "WAV" => "wav", "AIFF" => "aiff", "MP3" => "mp3", "AAC" | "ALAC" => "m4a", "FLAC" => "flac", _ => "wav" }
}

/// A user folder from the XDG user-dirs setup (`MUSIC`, `DOCUMENTS`…): the environment variable, then
/// `~/.config/user-dirs.dirs`, then `xdg-user-dir`, then the first of `fallbacks` that exists under the home folder
/// (or the first fallback when none exists).
fn xdg_user_dir(kind: &str, fallbacks: &[&str]) -> std::path::PathBuf {
    let home = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default());
    let expand = |v: &str| -> Option<std::path::PathBuf> {
        let v = v.trim().trim_matches('"');
        if v.is_empty() { return None; }
        let p = if let Some(r) = v.strip_prefix("$HOME") { home.join(r.trim_start_matches('/')) } else { std::path::PathBuf::from(v) };
        // a user dir that points at the home folder itself means "not set"
        if p == home || !p.is_absolute() { None } else { Some(p) }
    };
    let var = format!("XDG_{kind}_DIR");
    if let Some(p) = std::env::var(&var).ok().and_then(|v| expand(&v)) { return p; }
    let cfg = std::env::var("XDG_CONFIG_HOME").map(std::path::PathBuf::from).unwrap_or_else(|_| home.join(".config"));
    if let Ok(text) = std::fs::read_to_string(cfg.join("user-dirs.dirs")) {
        for l in text.lines() {
            if let Some(v) = l.trim().strip_prefix(&format!("{var}=")) { if let Some(p) = expand(v) { return p; } }
        }
    }
    if let Ok(o) = std::process::Command::new("xdg-user-dir").arg(kind).stderr(std::process::Stdio::null()).output() {
        if let Some(p) = expand(&String::from_utf8_lossy(&o.stdout)) { return p; }
    }
    fallbacks.iter().map(|f| home.join(f)).find(|p| p.is_dir()).unwrap_or_else(|| home.join(fallbacks[0]))
}

/// Writes a path under the home folder as "~/…", which is how folders are kept in sessions and settings.
fn tilde(p: &std::path::Path) -> String {
    let home = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default());
    match p.strip_prefix(&home) {
        Ok(r) if !home.as_os_str().is_empty() => format!("~/{}", r.display()),
        _ => p.display().to_string(),
    }
}

/// Where recordings go unless a Recorder block says otherwise: the user's music folder + "Kalango Audio".
pub fn default_recordings_dir() -> String {
    // tests never write into the real home folder
    #[cfg(test)]
    {
        test_home().join("Música/Kalango Audio").display().to_string()
    }
    #[cfg(not(test))]
    {
        static DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        DIR.get_or_init(|| tilde(&xdg_user_dir("MUSIC", &["Música", "Music"]).join("Kalango Audio"))).clone()
    }
}

/// The user's documents folder (for exported sessions), as "~/…".
pub fn documents_dir() -> String {
    #[cfg(test)]
    {
        test_home().join("Documentos").display().to_string()
    }
    #[cfg(not(test))]
    {
        static DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        DIR.get_or_init(|| tilde(&xdg_user_dir("DOCUMENTS", &["Documentos", "Documents"]))).clone()
    }
}

/// A scratch "home" for tests, under the system temp folder.
#[cfg(test)]
pub fn test_home() -> std::path::PathBuf { std::env::temp_dir().join(format!("kalango-audio-test-{}", std::process::id())) }

/// Where transcriptions go by default: the documents folder + "Kalango Audio".
pub fn default_transcripts_dir() -> String { format!("{}/Kalango Audio", documents_dir()) }

/// Default name of a recording (tokens are replaced when the file is opened).
pub const DEFAULT_FILE_NAME: &str = "Gravação %date %time";
/// Default name of a transcription file.
pub const DEFAULT_TRANSCRIPT_NAME: &str = "Transcrição %date %time";

fn expand_home(p: &str) -> std::path::PathBuf {
    if let Some(r) = p.strip_prefix('~') {
        let home = std::env::var("HOME").unwrap_or_default();
        return std::path::PathBuf::from(home).join(r.trim_start_matches('/'));
    }
    std::path::PathBuf::from(p)
}

/// Replace %name, %date, %time, %counter, the tag tokens and friends in a file name.
pub fn expand_tokens(tpl: &str, session: &str, counter: u32) -> String { expand_tokens_with(tpl, session, counter, &Tags::default()) }

pub fn expand_tokens_with(tpl: &str, session: &str, counter: u32, tags: &Tags) -> String {
    let (y, mo, d, h, mi, s) = local_time();
    let mut out = tpl
        .replace("%prefixed_counter", &format!("{counter:03}"))
        .replace("%counter", &counter.to_string())
        .replace("%name", session)
        .replace("%date", &format!("{y:04}-{mo:02}-{d:02}"))
        .replace("%year", &format!("{y:04}"))
        .replace("%month", &format!("{mo:02}"))
        .replace("%day", &format!("{d:02}"))
        .replace("%time", &format!("{h:02}.{mi:02}.{s:02}"))
        .replace("%hour", &format!("{h:02}"))
        .replace("%minute", &format!("{mi:02}"))
        .replace("%second", &format!("{s:02}"));
    for (t, v) in [
        ("%tag_trackcount", &tags.track_count), ("%tag_track", &tags.track), ("%tag_disccount", &tags.disc_count), ("%tag_disc", &tags.disc),
        ("%tag_title", &tags.title), ("%tag_artist", &tags.artist), ("%tag_album", &tags.album), ("%tag_genre", &tags.genre),
        ("%tag_comment", &tags.comment), ("%tag_year", &tags.year),
    ] {
        out = out.replace(t, v);
    }
    out.chars().map(|c| if c == '/' || c == '\\' || c == ':' { '-' } else { c }).collect::<String>().trim().to_string()
}

/// Weekday (0 = Sunday) and minutes after midnight, local time.
pub fn local_now() -> (u32, u32) {
    unsafe {
        let t: libc::time_t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_wday as u32, (tm.tm_hour * 60 + tm.tm_min) as u32)
    }
}

/// Today as yyyymmdd, local time.
pub fn local_date() -> u32 {
    let (y, m, d, _, _, _) = local_time();
    y as u32 * 10000 + m * 100 + d
}

fn local_time() -> (i32, u32, u32, u32, u32, u32) {
    unsafe {
        let t: libc::time_t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_year + 1900, (tm.tm_mon + 1) as u32, tm.tm_mday as u32, tm.tm_hour as u32, tm.tm_min as u32, tm.tm_sec as u32)
    }
}

fn unique_path(dir: &std::path::Path, name: &str, ext: &str) -> std::path::PathBuf {
    let mut p = dir.join(format!("{name}.{ext}"));
    let mut i = 2;
    while p.exists() {
        p = dir.join(format!("{name} {i}.{ext}"));
        i += 1;
    }
    p
}

/// The next free name in the folder, taken by creating the file: two recorders that open at the same moment (each in its
/// writer's thread, with the same default name) get two files. Looking whether the name exists and creating it later
/// (unique_path) gave both the same name, and one recording wrote over the other.
fn reserve_path(dir: &std::path::Path, name: &str, ext: &str) -> std::io::Result<(std::path::PathBuf, std::fs::File)> {
    let mut i = 1u32;
    loop {
        let p = if i == 1 { dir.join(format!("{name}.{ext}")) } else { dir.join(format!("{name} {i}.{ext}")) };
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && i < 1_000_000 => i += 1,
            Err(e) => return Err(e),
        }
    }
}

fn aiff_head(frames: u32, bits: u16, rate: u32, channels: u16) -> Vec<u8> {
    let data_len = frames * (bits / 8) as u32 * channels as u32;
    let mut head: Vec<u8> = vec![];
    head.extend(b"FORM");
    head.extend((46 + data_len).to_be_bytes());
    head.extend(b"AIFF");
    head.extend(b"COMM");
    head.extend(18u32.to_be_bytes());
    head.extend(channels.to_be_bytes());
    head.extend(frames.to_be_bytes());
    head.extend(bits.to_be_bytes());
    head.extend(ieee_extended(rate));
    head.extend(b"SSND");
    head.extend((8 + data_len).to_be_bytes());
    head.extend([0u8; 8]);
    head.truncate(54);
    head
}

/// 80-bit IEEE extended float, as AIFF stores its sample rate.
fn ieee_extended(rate: u32) -> [u8; 10] {
    let mut e = 0u16;
    let mut m = rate as u64;
    if m == 0 { return [0; 10]; }
    while m & (1 << 63) == 0 { m <<= 1; e += 1; }
    let exp = 16383 + 63 - e;
    let mut b = [0u8; 10];
    b[..2].copy_from_slice(&exp.to_be_bytes());
    b[2..].copy_from_slice(&m.to_be_bytes());
    b
}

fn open_recording(b: &Block, session: &str, counter: u32, session_rate: u32) -> Result<Recording, String> {
    let p = &b.p;
    let tags = tags_from_params(p);
    let dir = expand_home(&p.text("folder", &default_recordings_dir()));
    std::fs::create_dir_all(&dir).map_err(|e| trf("could not create the folder: {err}", &[("err", e.to_string())]))?;
    let name = expand_tokens_with(&p.text("file_name", DEFAULT_FILE_NAME), session, counter, &tags);
    let mut fmt = p.text("format", "WAV");
    if matches!(fmt.as_str(), "MP3" | "AAC" | "ALAC" | "FLAC") && !ffmpeg_available() { fmt = "WAV".into(); }
    // Advanced Quality Options: sample rate (0 = same as the session), channels (0 = stereo), container, bit rate mode
    let rate = match p.num("q_rate", 0.0) as u32 { 0 => if session_rate == 0 { 48000 } else { session_rate }, r => r };
    let channels = match p.num("q_channels", 0.0) as u16 { 1 => 1, _ => 2 };
    let mut ext = format_ext(&fmt);
    if matches!(fmt.as_str(), "AAC" | "ALAC") && p.num("q_mp4", 0.0) > 0.5 { ext = "mp4"; }
    let (path, file) = reserve_path(&dir, if name.is_empty() { tr("Recording") } else { &name }, ext).map_err(write_error)?;
    let ps = path.to_string_lossy().to_string();
    let depth = p.num("depth", 16.0) as u16;
    let writer = (|| -> Result<Writer, String> { Ok(match fmt.as_str() {
        "WAV" => {
            let spec = hound::WavSpec {
                channels, sample_rate: rate,
                bits_per_sample: if depth == 32 { 32 } else if depth == 24 { 24 } else { 16 },
                sample_format: if depth == 32 { hound::SampleFormat::Float } else { hound::SampleFormat::Int },
            };
            Writer::Wav(hound::WavWriter::new(BufWriter::new(Out::new(file, &path)), spec).map_err(write_error)?)
        }
        "AIFF" => {
            let bits = if depth >= 24 { 24 } else { 16 };
            let mut f = BufWriter::new(Out::new(file, &path));
            f.write_all(&aiff_head(0, bits, rate, channels)).map_err(write_error)?;
            Writer::Aiff { f, frames: 0, bits, rate, channels }
        }
        other => {
            let br = format!("{}k", p.num("bitrate", 256.0) as i32);
            let mut codec: Vec<String> = match other {
                "MP3" => if p.num("q_vbr", 0.0) > 0.5 {
                    // variable bit rate: quality follows the chosen bit-rate class
                    let q = match p.num("bitrate", 256.0) as i32 { ..=64 => "6", 65..=160 => "4", _ => "0" };
                    vec!["-c:a".into(), "libmp3lame".into(), "-q:a".into(), q.into()]
                } else { vec!["-c:a".into(), "libmp3lame".into(), "-b:a".into(), br] },
                "AAC" => vec!["-c:a".into(), "aac".into(), "-b:a".into(), br],
                "ALAC" => {
                    let mut v = vec!["-c:a".to_string(), "alac".into()];
                    v.extend(["-sample_fmt".to_string(), if depth >= 24 { "s32p".into() } else { "s16p".to_string() }]);
                    v
                }
                _ => {
                    let mut v = vec!["-c:a".to_string(), "flac".into()];
                    v.extend(["-sample_fmt".to_string(), if depth >= 24 { "s32".into() } else { "s16".to_string() }]);
                    v
                }
            };
            codec.extend(["-ar".to_string(), rate.to_string(), "-ac".to_string(), channels.to_string()]);
            let mut c = std::process::Command::new("ffmpeg");
            c.args(["-y", "-loglevel", "quiet", "-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "-"]);
            let art = std::path::Path::new(&tags.art);
            let use_art = !tags.art.is_empty() && art.is_file() && matches!(other, "MP3" | "AAC" | "ALAC" | "FLAC");
            if use_art { c.arg("-i").arg(art).args(["-map", "0:a", "-map", "1:v", "-c:v", "copy", "-disposition:v:0", "attached_pic"]); }
            c.args(&codec);
            if other == "MP3" { c.args(["-id3v2_version", "3"]); }
            if ext == "mp4" { c.args(["-movflags", "+frag_keyframe+empty_moov"]); }
            for (k, v) in tags.pairs() { if !v.is_empty() { c.arg("-metadata").arg(format!("{k}={v}")); } }
            // (the name stays reserved by the empty file, which ffmpeg writes over: -y)
            drop(file);
            note_reservation(&reservations_file(), &path);
            let mut child = c.arg(&path).stdin(std::process::Stdio::piped()).spawn().map_err(|e| { forget_reservation(&reservations_file(), &path); write_error(e) })?;
            let stdin = child.stdin.take();
            Writer::Ffmpeg { child, stdin }
        }
    }) })();
    // (a file that could not be started does not stay behind, empty, holding the name)
    let writer = match writer { Ok(w) => w, Err(e) => { let _ = std::fs::remove_file(&path); return Err(e); } };
    Ok(Recording { writer, path: ps, frames: 0, bytes: 0, rng: 0x9E3779B97F4A7C15, err: [0.0; 2], channels, resamp: Resampler::new(48000, rate), tags, failed: None, since_header: 0 })
}

fn write_frames(r: &mut Recording, data: &[Frame], depth: u16, dither: i32) {
    if r.failed.is_some() { return; }
    let mut bad: Option<String> = None;
    r.since_header += data.len() as u64;
    let header = r.since_header >= HEADER_EVERY;
    if header { r.since_header = 0; }
    // sound for the files we write ourselves: mix down to mono if asked, then change the sample rate
    let data2: Vec<Frame>;
    let data_ref: &[Frame] = if matches!(r.writer, Writer::Ffmpeg { .. }) { data } else {
        let mut v = data.to_vec();
        if r.channels == 1 { for f in v.iter_mut() { let m = 0.5 * (f[0] + f[1]); *f = [m, m]; } }
        data2 = r.resamp.run(&v);
        &data2
    };
    let channels = r.channels as usize;
    // (the recorder goes on in a new file long before this: roll_at)
    if !matches!(r.writer, Writer::Ffmpeg { .. }) && r.bytes + (data_ref.len() * channels * 4) as u64 + 4096 > u32::MAX as u64 {
        r.failed = Some(write_error("4 GB"));
        return;
    }
    match &mut r.writer {
        Writer::Wav(w) => {
            for f in data_ref {
                for c in 0..channels {
                    let x = f[c].clamp(-1.0, 1.0);
                    let wrote = match depth {
                        32 => w.write_sample(x),
                        24 => w.write_sample((x * 8388607.0) as i32),
                        _ => {
                            // dithering: 0 none, 1 flat triangular noise (TPDF), 2 TPDF with first-order noise shaping
                            let mut v = x * 32767.0;
                            if dither > 0 {
                                r.rng = r.rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                                let a = ((r.rng >> 40) as f32 / 16777216.0) - 0.5;
                                r.rng = r.rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                                let b = ((r.rng >> 40) as f32 / 16777216.0) - 0.5;
                                v += a + b;
                                if dither == 2 { v -= r.err[c]; }
                            }
                            let q = v.round().clamp(-32768.0, 32767.0);
                            if dither == 2 { r.err[c] = q - v; }
                            w.write_sample(q as i32)
                        }
                    };
                    if let Err(e) = wrote { bad.get_or_insert(write_error(e)); }
                }
                if bad.is_some() { break; }
            }
            if header && bad.is_none() { if let Err(e) = w.flush() { bad = Some(write_error(e)); } }
            r.bytes += data_ref.len() as u64 * channels as u64 * (depth.max(16) as u64 / 8);
        }
        Writer::Aiff { f, frames, bits, rate, channels: file_channels } => {
            for fr in data_ref {
                for c in 0..channels {
                    let x = fr[c].clamp(-1.0, 1.0);
                    let wrote = if *bits == 24 { let v = ((x * 8388607.0) as i32).to_be_bytes(); f.write_all(&v[1..]) }
                    else { let v = (x * 32767.0) as i16; f.write_all(&v.to_be_bytes()) };
                    if let Err(e) = wrote { bad.get_or_insert(write_error(e)); }
                }
                if bad.is_some() { break; }
            }
            *frames += data_ref.len() as u32;
            if header && bad.is_none() {
                let head = aiff_head(*frames, *bits, *rate, *file_channels);
                let wrote = f.seek(SeekFrom::Start(0)).and_then(|_| f.write_all(&head)).and_then(|_| f.seek(SeekFrom::End(0)));
                if let Err(e) = wrote { bad = Some(write_error(e)); }
            }
            r.bytes += data_ref.len() as u64 * channels as u64 * (*bits as u64 / 8);
        }
        Writer::Ffmpeg { stdin, .. } => {
            if let Some(s) = stdin {
                let mut bytes = Vec::with_capacity(data_ref.len() * 8);
                for f in data_ref { bytes.extend_from_slice(&f[0].to_le_bytes()); bytes.extend_from_slice(&f[1].to_le_bytes()); }
                // (the encoder went away: it could not write, or was killed)
                if let Err(e) = s.write_all(&bytes) { bad = Some(write_error(e)); }
            }
            r.bytes += data_ref.len() as u64 * 4;
        }
    }
    r.frames += data.len() as u64;
    r.failed = bad;
}

/// Closes the file. Says why when it could not be written to the end (what `write_frames` found, or what closing found).
fn close_recording(r: Recording) -> Option<String> {
    let mut failed = r.failed;
    match r.writer {
        // (when this fails the header stays as it was last written, HEADER_EVERY: the file is readable up to there)
        Writer::Wav(w) => { if let Err(e) = w.finalize() { failed.get_or_insert(write_error(e)); } }
        Writer::Aiff { mut f, frames, bits, rate, channels } => {
            if let Err(e) = f.flush() { failed.get_or_insert(write_error(e)); }
let head = aiff_head(frames, bits, rate, channels);
            if let Ok(mut file) = f.into_inner() {
                if let Err(e) = file.seek(SeekFrom::Start(0)).and_then(|_| file.write_all(&head)) { failed.get_or_insert(write_error(e)); }
            }
        }
                Writer::Ffmpeg { mut child, stdin } => {
            drop(stdin);
            if !child.wait().is_ok_and(|s| s.success()) { failed.get_or_insert(write_error("ffmpeg")); }
            // (an encoder that wrote nothing leaves no empty file holding the name)
            if failed.is_some() && std::fs::metadata(&r.path).is_ok_and(|m| m.len() == 0) { let _ = std::fs::remove_file(&r.path); }
            forget_reservation(&reservations_file(), std::path::Path::new(&r.path));
        }
    }
    failed
}

/// A recorder's writer holds this many blocks (30 s of sound, 11 MB) while the disk or the encoder is busy, and all the
/// writers of an engine together this many (2 minutes, 46 MB). A block that does not fit is lost, counted and told to
/// the person. Each recorder has a share of its own (5 s, 2 MB) whatever the others hold: recorders stuck on a disk that
/// stopped answering do not take the room of one that is writing well. (So the most that can wait is the total plus one
/// share for each recorder.)
pub const WRITER_BLOCKS: usize = 3000;
pub const ALL_WRITERS_BLOCKS: u64 = 12_000;
pub const OWN_BLOCKS: u64 = 500;

/// What a file's writer says back to the engine.
#[derive(Default)]
struct FileStatus {
    path: Mutex<String>,
    bytes: AtomicU64,
    /// the file could not be opened
    error: Mutex<Option<String>>,
    /// the file stopped being written (the disk is full, the encoder went away) and was closed with what it had
    failed: Mutex<Option<String>>,
    queued: AtomicU64,
    /// the writer ended
    done: AtomicBool,
}

type Written = (Vec<Frame>, u16, i32);

/// The writer's end of the queue: each block taken leaves the counts of what is waiting. A writer takes every block,
/// until the file is finished (the channel closes), also the ones it will not write.
struct Taker {
    rx: std::sync::mpsc::Receiver<Written>,
    status: Arc<FileStatus>,
    all: Arc<AtomicU64>,
}

impl Iterator for Taker {
    type Item = Written;
    fn next(&mut self) -> Option<Written> {
        let block = self.rx.recv().ok()?;
        self.status.queued.fetch_sub(1, Ordering::Relaxed);
        self.all.fetch_sub(1, Ordering::Relaxed);
        Some(block)
    }
}

/// A file being recorded. Opening it, writing to it (the disk, or the encoder's pipe) and finishing it happen in a thread
/// of its own: the audio thread only hands each block over, and never waits. The queue between them is bounded; a block
/// that does not fit is lost, counted (`lost`) and reported to the person.
struct RecFile {
    tx: Option<std::sync::mpsc::SyncSender<Written>>,
    status: Arc<FileStatus>,
    /// frames handed to the writer, and frames that did not fit
    frames: u64,
    lost: u64,
    handle: Option<std::thread::JoinHandle<()>>,
    closing: Closing,
    /// blocks waiting for all the writers together, how many that may be, and this recorder's own share
    all: Arc<AtomicU64>,
    all_limit: u64,
    own: u64,
}

impl RecFile {
    /// Starts a writer: `work` takes the blocks, in its own thread, until the file is finished (the channel closes).
    fn start(closing: &Closing, blocks: usize, all: (&Arc<AtomicU64>, u64, u64), work: impl FnOnce(Taker, Arc<FileStatus>) + Send + 'static) -> RecFile {
        let (tx, rx) = std::sync::mpsc::sync_channel(blocks);
        let status = Arc::new(FileStatus::default());
        let (st, taker) = (status.clone(), Taker { rx, status: status.clone(), all: all.0.clone() });
        let handle = std::thread::spawn(move || { work(taker, st.clone()); st.done.store(true, Ordering::SeqCst); });
        RecFile { tx: Some(tx), status, frames: 0, lost: 0, handle: Some(handle), closing: closing.clone(), all: all.0.clone(), all_limit: all.1, own: all.2 }
    }

    /// `written`: counts of bytes written that outlive this file (the recorder's totals), added to as this file grows.
    fn open(sh: &Arc<Shared>, b: &Block, session: &str, counter: u32, written: [Arc<AtomicU64>; 2]) -> RecFile {
        let (sh2, b2, session, rate) = (sh.clone(), b.clone(), session.to_string(), sh.session_rate.load(Ordering::Relaxed));
        RecFile::start(&sh.closing, WRITER_BLOCKS, (&sh.writers_queued, ALL_WRITERS_BLOCKS, OWN_BLOCKS), move |rx, st| {
            let rec = match open_recording(&b2, &session, counter, rate) {
                Ok(rec) => rec,
                Err(e) => {
                    *st.error.lock().unwrap() = Some(e);
                    for _ in rx {}
                    return;
                }
            };
            *st.path.lock().unwrap() = rec.path.clone();
            // a file that cannot be written any more (the disk is full) is closed at once, with what it has, and the
            // recorder is told (`failed`): it stops, and says why
            let fail = |e: String| {
                sh2.errors.lock().unwrap().insert(b2.id, e.clone());
                *st.failed.lock().unwrap() = Some(e);
            };
            let mut rec = Some(rec);
            for (data, depth, dither) in rx {
                let Some(r) = rec.as_mut() else { continue };
                let (t, before) = (Instant::now(), r.bytes);
                write_frames(r, &data, depth, dither);
                sh2.slowest_write_us.fetch_max(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                st.bytes.store(r.bytes, Ordering::Relaxed);
                for count in &written { count.fetch_add(r.bytes.saturating_sub(before), Ordering::Relaxed); }
                if r.failed.is_some() {
                    if let Some(e) = end_file(&sh2, b2.id, rec.take().unwrap()) { fail(e); }
                }
            }
            if let Some(r) = rec { if let Some(e) = end_file(&sh2, b2.id, r) { fail(e); } }
        })
    }

    /// Hands a block to the writer. False when it did not fit: this writer is more than its whole queue behind, or all
    /// the writers together hold all they may.
    fn send(&mut self, data: &[Frame], depth: u16, dither: i32) -> bool {
        let Some(tx) = self.tx.as_ref() else { return false };
        let mine = self.status.queued.fetch_add(1, Ordering::Relaxed);
        let fits = self.all.fetch_add(1, Ordering::Relaxed) < self.all_limit || mine < self.own;
        if fits && tx.try_send((data.to_vec(), depth, dither)).is_ok() {
            self.frames += data.len() as u64;
            true
        } else {
            self.status.queued.fetch_sub(1, Ordering::Relaxed);
            self.all.fetch_sub(1, Ordering::Relaxed);
            self.lost += data.len() as u64;
            false
        }
    }

    fn path(&self) -> String { self.status.path.lock().unwrap().clone() }
    fn bytes(&self) -> u64 { self.status.bytes.load(Ordering::Relaxed) }
    fn error(&self) -> Option<String> { self.status.error.lock().unwrap().clone() }
    fn failed(&self) -> Option<String> { self.status.failed.lock().unwrap().clone() }
    fn queued(&self) -> u64 { self.status.queued.load(Ordering::Relaxed) }
}

/// Finishing a file is closing the channel: the writer writes what is waiting, closes the file and reports it, while the
/// audio thread goes on. The engine waits for these threads when it ends.
impl Drop for RecFile {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(h) = self.handle.take() { self.closing.lock().unwrap().push(h); }
    }
}

/// What the person is told on the recorder when sound was lost: a file that could not be written, time the engine
/// skipped, a writer that could not keep up, sound that did not arrive from what is being captured.
fn loss_note(error: Option<&str>, skipped_us: u64, unwritten: u64, capture_lost: u64) -> Option<String> {
    // (tenths of a second; a loss shorter than that with two decimals, so that 5 ms are not called 0.1 s)
    let secs = |v: f64| if v >= 0.095 { format!("{v:.1}") } else { format!("{:.2}", v.max(0.01)) };
    let mut parts: Vec<String> = error.iter().map(|e| e.to_string()).collect();
    if skipped_us > 0 { parts.push(trf("The computer could not keep up: {secs} s of sound were skipped", &[("secs", secs(skipped_us as f64 / 1e6))])); }
    if unwritten > 0 { parts.push(trf("The disk could not keep up: {secs} s of sound were not recorded", &[("secs", secs(unwritten as f64 / SR as f64))])); }
    if capture_lost > 0 { parts.push(trf("The sound source could not keep up: {secs} s of sound were lost", &[("secs", secs(capture_lost as f64 / SR as f64))])); }
    if parts.is_empty() { None } else { Some(parts.join(" · ")) }
}

/// Finishes a file: closes it, writes tags into files we wrote ourselves, and reports that the file is done.
fn end_file(sh: &Shared, block: u64, rec: Recording) -> Option<String> {
    let path = rec.path.clone();
    let seconds = rec.frames as f64 / SR as f64;
    let tags = rec.tags.clone();
    let via_ffmpeg = matches!(rec.writer, Writer::Ffmpeg { .. });
    let failed = close_recording(rec);
    // (an encoder that wrote nothing left no file)
    let Ok(size) = std::fs::metadata(&path).map(|m| m.len()) else { return failed };
    if !via_ffmpeg && failed.is_none() && !tags.is_empty() && ffmpeg_available() { let _ = crate::media::write_tags(std::path::Path::new(&path), &tags); }
    let size = if via_ffmpeg { size } else { std::fs::metadata(&path).map(|m| m.len()).unwrap_or(size) };
    sh.events.lock().unwrap().push(FileEnd { block, path, seconds, size });
    failed
}

struct RecState {
    rec: Option<RecFile>,
    /// frames this recorder lost to a writer that could not keep up, and when opening a file last failed
    unwritten: u64,
    failed: Option<Instant>,
    /// why the last file could not be opened, until one opens
    open_error: Option<String>,
    /// time the engine skipped while this recorder had a file open (microseconds), and the engine's total last seen
    skipped_us: u64,
    seen_skipped_us: u64,
    /// the same for captured sound that was lost before it reached the engine (frames)
    capture_lost: u64,
    seen_capture: HashMap<u64, u64>,
    /// bytes written to all the files of this recording (what "stop after this size" looks at), and to the files of the
    /// part being shown: a part is one file, or several when the recorder itself went on in a new file because a WAV or
    /// AIFF was getting too big for its header (`rolled`). The time and the size on the screen are the part's: they
    /// start again when the person splits the recording, and do not when the recorder changes files by itself
    all_bytes: Arc<AtomicU64>,
    part_bytes: Arc<AtomicU64>,
    part_frames: u64,
    rolled: bool,
    /// the file that is open goes on from the one before (so that, if it cannot be opened, the next try does too)
    continued: bool,
    /// why a file stopped being written; the files being finished, whose writers may still say so
    write_error: Option<String>,
    closed: Vec<Arc<FileStatus>>,
    counter: u32,
    silent_frames: u64,
    silent_state: bool,
    finished: bool,
    last_split_req: f64,
    elapsed_total: f64,
    file_started: bool,
}

// ---------------- graph ----------------

struct Rt {
    dsp: Dsp,
    rs: Option<RecState>,
    stream: Option<Stream>,
    stream2: Option<Stream>,
    device: String,
    // tf_tx must be dropped before sink so the transcription worker can finish
    tf_tx: Option<std::sync::mpsc::SyncSender<Vec<Frame>>>,
    sink: Option<Sink>,
    started: Option<Instant>,
}

// ---------------- streaming and transcription sinks (run through external programs) ----------------

/// A helper program that receives raw stereo float audio on its input (ffmpeg for streaming).
struct Sink {
    tx: std::sync::mpsc::SyncSender<Vec<f32>>,
    alive: Arc<AtomicBool>,
    pid: Arc<std::sync::atomic::AtomicI32>,
    handle: Option<std::thread::JoinHandle<()>>,
    note: Arc<Mutex<String>>,
}

impl Sink {
    fn ffmpeg(args: Vec<String>) -> Sink { Sink::ffmpeg_to(args, None) }

    fn ffmpeg_to(args: Vec<String>, cast: Option<Cast>) -> Sink {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<f32>>(200);
        let alive = Arc::new(AtomicBool::new(true));
        let pid = Arc::new(std::sync::atomic::AtomicI32::new(0));
        let note = Arc::new(Mutex::new(String::new()));
        let (a, p, n) = (alive.clone(), pid.clone(), note.clone());
        let handle = std::thread::spawn(move || {
            let mut child = match std::process::Command::new("ffmpeg").args(&args).stdin(std::process::Stdio::piped()).stdout(if cast.is_some() { std::process::Stdio::piped() } else { std::process::Stdio::null() }).stderr(std::process::Stdio::piped()).spawn() {
                Ok(c) => c,
                Err(_) => { *n.lock().unwrap() = tr("ffmpeg is not installed").into(); a.store(false, Ordering::Relaxed); return; }
            };
            p.store(child.id() as i32, Ordering::Relaxed);
            let mut stdin = child.stdin.take();
            let err = child.stderr.take();
            let n2 = n.clone();
            // Shoutcast: the encoded stream from ffmpeg is forwarded to the server by hand
            let fwd = match (cast, child.stdout.take()) {
                (Some(c), Some(out)) => { let n3 = n.clone(); let pid = child.id() as i32; Some(std::thread::spawn(move || { if let Err(e) = shoutcast_forward(c, out) { *n3.lock().unwrap() = e; unsafe { libc::kill(pid, libc::SIGTERM); } } })) }
                _ => None,
            };
            let t = std::thread::spawn(move || {
                if let Some(mut e) = err {
                    let mut s = String::new();
                    let _ = std::io::Read::read_to_string(&mut e, &mut s);
                    if let Some(l) = s.lines().rev().find(|l| !l.trim().is_empty()) { *n2.lock().unwrap() = l.chars().take(90).collect(); }
                }
            });
            while let Ok(chunk) = rx.recv() {
                if let Some(si) = stdin.as_mut() {
                    let mut bytes = Vec::with_capacity(chunk.len() * 4);
                    for f in &chunk { bytes.extend_from_slice(&f.to_le_bytes()); }
                    if si.write_all(&bytes).is_err() { break; }
                }
            }
            drop(stdin);
            let _ = child.kill();
            let _ = child.wait();
            let _ = t.join();
            if let Some(f) = fwd { let _ = f.join(); }
            a.store(false, Ordering::Relaxed);
        });
        Sink { tx, alive, pid, handle: Some(handle), note }
    }
    fn send(&self, f: &[Frame]) {
        let mut v = Vec::with_capacity(f.len() * 2);
        for x in f { v.push(x[0]); v.push(x[1]); }
        let _ = self.tx.try_send(v); // if the network is slow, audio is dropped instead of stalling everything
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        let pid = self.pid.load(Ordering::Relaxed);
        if pid > 0 { unsafe { libc::kill(pid, libc::SIGTERM); } }
        // replacing the sender closes the channel, which ends the writer thread
        let (dead_tx, _) = std::sync::mpsc::sync_channel(1);
        self.tx = dead_tx;
        if let Some(h) = self.handle.take() { let _ = h.join(); }
    }
}

/// What a classic Shoutcast server needs to know (source protocol on port + 1).
pub struct Cast {
    pub host: String,
    pub port: u16,
    pub password: String,
    pub headers: Vec<(String, String)>,
}

fn shoutcast_forward(c: Cast, mut out: std::process::ChildStdout) -> Result<(), String> {
    use std::io::Read;
    use std::net::ToSocketAddrs;
    let addr = (c.host.as_str(), c.port).to_socket_addrs().map_err(|_| trf("server “{host}” not found", &[("host", c.host.clone())]))?.next().ok_or_else(|| tr("server not found").to_string())?;
    let mut s = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| trf("no connection to the server: {err}", &[("err", e.to_string())]))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    s.write_all(format!("{}\r\n", c.password).as_bytes()).map_err(|e| e.to_string())?;
    let mut resp = [0u8; 128];
    let n = s.read(&mut resp).map_err(|_| tr("the server did not answer").to_string())?;
    let text = String::from_utf8_lossy(&resp[..n]).to_string();
    if !text.starts_with("OK") { return Err(trf("the server refused the password ({answer})", &[("answer", text.trim().chars().take(40).collect::<String>())])); }
    let mut head = String::new();
    for (k, v) in &c.headers { head += &format!("{k}:{v}\r\n"); }
    head += "\r\n";
    s.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = [0u8; 4096];
    loop {
        let n = out.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 { return Ok(()); }
        s.write_all(&buf[..n]).map_err(|_| tr("the server closed the connection").to_string())?;
    }
}

/// Classic Shoutcast (version 1 source protocol; Shoutcast 2 servers accept it too, with ":#stream" after the password).
pub fn shoutcast_job(p: &crate::model::Params) -> Result<(Vec<String>, Cast), String> {
    let host = p.text("host", "");
    if host.trim().is_empty() { return Err(tr("enter the server address").into()); }
    let v2 = p.text("server", "") == "Shoutcast 2";
    let sid = p.text("stream_id", "");
    let password = if v2 && !sid.trim().is_empty() { format!("{}:#{}", p.text("password", ""), sid.trim()) } else { p.text("password", "") };
    let port = p.num("port", 8000.0) as u32 + 1;
    let br = p.num("bitrate", 128.0) as i32;
    let aac = p.text("format", "MP3") == "AAC";
    let mut a: Vec<String> = ["-loglevel", "error", "-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "-"].iter().map(|s| s.to_string()).collect();
    if aac { a.extend(["-c:a", "aac", "-b:a", &format!("{br}k"), "-f", "adts", "pipe:1"].iter().map(|s| s.to_string())); }
    else { a.extend(["-c:a", "libmp3lame", "-b:a", &format!("{br}k"), "-f", "mp3", "pipe:1"].iter().map(|s| s.to_string())); }
    let headers = vec![
        ("icy-name".to_string(), p.text("name", "")),
        ("icy-genre".to_string(), p.text("genre", "")),
        ("icy-url".to_string(), p.text("url", "")),
        ("icy-pub".to_string(), if p.num("public", 0.0) > 0.5 { "1".into() } else { "0".into() }),
        ("icy-br".to_string(), br.to_string()),
        ("content-type".to_string(), if aac { "audio/aacp".into() } else { "audio/mpeg".into() }),
    ];
    Ok((a, Cast { host: host.trim().to_string(), port: port as u16, password, headers }))
}

fn pct_encode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn broadcast_args(p: &crate::model::Params) -> Result<Vec<String>, String> {
    let host = p.text("host", "");
    if host.trim().is_empty() { return Err(tr("enter the server address").into()); }
    let mut mount = p.text("mount", "/stream");
    if !mount.starts_with('/') { mount.insert(0, '/'); }
    let url = format!("icecast://{}:{}@{}:{}{}", pct_encode(&p.text("user", "source")), pct_encode(&p.text("password", "")), host.trim(), p.num("port", 8000.0) as u32, mount);
    let br = format!("{}k", p.num("bitrate", 128.0) as i32);
    let aac = p.text("format", "MP3") == "AAC";
    let mut a: Vec<String> = ["-loglevel", "error", "-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "-"].iter().map(|s| s.to_string()).collect();
    let codec: Vec<&str> = if aac { vec!["-c:a", "aac", "-b:a", &br, "-content_type", "audio/aac", "-f", "adts"] } else { vec!["-c:a", "libmp3lame", "-b:a", &br, "-content_type", "audio/mpeg", "-f", "mp3"] };
    a.extend(codec.iter().map(|s| s.to_string()));
    for (k, v) in [("-ice_name", p.text("name", "")), ("-ice_genre", p.text("genre", "")), ("-ice_url", p.text("url", ""))] {
        if !v.is_empty() { a.push(k.into()); a.push(v); }
    }
    a.push("-ice_public".into());
    a.push(if p.num("public", 0.0) > 0.5 { "1".into() } else { "0".into() });
    a.push(url);
    Ok(a)
}

fn rtmp_args(p: &crate::model::Params) -> Result<Vec<String>, String> {
    let url = p.text("url", "");
    if url.trim().is_empty() { return Err(tr("enter the RTMP server address").into()); }
    let key = p.text("key", "");
    let dest = if key.is_empty() { url.trim().to_string() } else { format!("{}/{}", url.trim().trim_end_matches('/'), key) };
    // our quality levels (video kbit/s, audio kbit/s): Leve for slow uplinks, Padrão for most services, Alta for good connections
    let (vb, ab) = rtmp_quality(p.num("quality", 1.0) as i32);
    let mut a: Vec<String> = ["-loglevel", "error", "-f", "f32le", "-ar", "48000", "-ac", "2", "-i", "-", "-f", "lavfi", "-i", "color=c=black:s=1280x720:r=30", "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-g", "60"].iter().map(|s| s.to_string()).collect();
    a.extend(["-b:v", &format!("{vb}k"), "-maxrate", &format!("{vb}k"), "-bufsize", &format!("{}k", vb * 2), "-c:a", "aac", "-b:a", &format!("{ab}k"), "-f", "flv"].iter().map(|s| s.to_string()));
    a.push(dest);
    Ok(a)
}

/// Video and audio bit rates (kbit/s) of the three live-stream quality levels: Leve, Padrão and Alta.
pub fn rtmp_quality(level: i32) -> (u32, u32) {
    match level { 0 => (1000, 128), 2 => (6000, 192), _ => (3000, 160) }
}

/// Transcribe: the sound goes, in slices of [`crate::voz::SLICE_SECONDS`], to KalangoOS's local voice model; each
/// slice becomes a "[mm:ss] text" line appended to the transcript as soon as it is ready (so it grows live).
fn transcribe_worker(rx: std::sync::mpsc::Receiver<Vec<Frame>>, p: crate::model::Params, session: String, note: Arc<Mutex<String>>) {
    let dir = expand_home(&p.text("folder", &default_transcripts_dir()));
    let _ = std::fs::create_dir_all(&dir);
    let name = expand_tokens(&p.text("file_name", DEFAULT_TRANSCRIPT_NAME), &session, 1);
    let path = unique_path(&dir, &name, "txt");
    let tmp = std::env::temp_dir().join(format!("kalango-audio-transcribe-{}-{}.wav", std::process::id(), crate::model::new_uid()));
    let per = crate::voz::SLICE_SECONDS * SR as usize;
    let mut acc: Vec<Frame> = vec![];
    let mut offset = 0.0f64;
    while let Ok(chunk) = rx.recv() {
        acc.extend(chunk);
        if acc.len() < per { continue; }
        let mono: Vec<f32> = acc.iter().map(|f| 0.5 * (f[0] + f[1])).collect();
        acc.clear();
        let slice = crate::voz::resample(&mono, SR as u32, crate::voz::RATE);
        match crate::voz::transcribe_slices(&slice, offset, &path, &tmp, |l| *note.lock().unwrap() = l.chars().rev().take(80).collect::<Vec<_>>().into_iter().rev().collect()) {
            Ok(_) => {}
            Err(crate::voz::VoiceError::NotInstalled) => { *note.lock().unwrap() = format!("error: {}", crate::voz::VoiceError::NotInstalled.message()); break; }
            Err(e) => { *note.lock().unwrap() = format!("error: {}", e.message()); }
        }
        offset += crate::voz::SLICE_SECONDS as f64;
    }
    let _ = std::fs::remove_file(&tmp);
}

fn limit_frames(unit: &str, size: f64) -> (bool, f64) {
    // returns (is_time, amount in seconds or megabytes)
    if let Some(m) = unit.strip_prefix("time*") { (true, size * m.parse::<f64>().unwrap_or(60.0)) }
    else if let Some(m) = unit.strip_prefix("space*") { (false, size * m.parse::<f64>().unwrap_or(1.0)) }
    else { (true, size * 60.0) }
}

fn run(sh: Arc<Shared>, stop: Arc<AtomicBool>) {
    let mut rt: HashMap<u64, Rt> = HashMap::new();
    let mut bufs: HashMap<u64, Vec<Frame>> = HashMap::new();
    let mut hold: HashMap<u64, Meter> = HashMap::new();
    let chunk_dur = Duration::from_micros(10_000);
    let mut load_avg = 0.0f32;
    let (began, mut late) = (Instant::now(), 0u64);
    let us = |t: Instant| t.elapsed().as_micros() as u64;
    // the engine's clock (crate::jitter): a late pass is made up for; time is skipped only past CATCH_UP_US
    let mut pacer = crate::jitter::Pacer::new(0);
    while !stop.load(Ordering::Relaxed) {
        let work_start = Instant::now();
        let now_us = us(began);
        let mut tick = SlowTick { at_ms: now_us / 1000, late, ..Default::default() };
        sh.closing.lock().unwrap().retain(|h| !h.is_finished());
        let blocks = sh.blocks.lock().unwrap().clone();
        *sh.feeds.lock().unwrap() = capture_sources(&blocks);
        let session = sh.session_name.lock().unwrap().clone();
        rt.retain(|id, _| blocks.iter().any(|b| b.id == *id));
        sh.capture_gone.lock().unwrap().retain(|id, _| blocks.iter().any(|b| b.id == *id && b.enabled));
        tick.locks = us(work_start);

        // order: sources first, then follow the wires
        let order = topo(&blocks);
        bufs.clear();
        for id in order {
            let b = blocks.iter().find(|b| b.id == id).unwrap();
            let block_start = Instant::now();
            let before = (tick.open, tick.write, tick.close);
            let r = rt.entry(id).or_insert_with(|| Rt { dsp: Dsp::default(), rs: None, stream: None, stream2: None, device: String::new(), sink: None, started: None, tf_tx: None });
            // gather input
            let mut inp = vec![[0f32; 2]; CHUNK];
            let mut ups: Vec<(u64, Vec<Frame>)> = vec![];
            for up in blocks.iter().filter(|u| u.enabled && u.outs.contains(&id)) {
                if let Some(ub) = bufs.get(&up.id) {
                    for (o, i) in inp.iter_mut().zip(ub) { o[0] += i[0]; o[1] += i[1]; }
                    ups.push((up.id, ub.clone()));
                }
            }
            ups.sort_by_key(|u| u.0);
            let mut out = inp;
            if is_source(&b.kind) {
                out = vec![[0.0; 2]; CHUNK];
                if b.enabled {
                    if b.kind == "test_tone" {
                        r.dsp.tone(b.p.num("freq", 440.0) as f32, b.p.num("level", 0.25) as f32, &mut out);
                    } else {
                        let is_app = b.kind == "app_source";
                        let dev = if is_app { format!("app:{}", b.p.text("app", "Web Browser")) } else { b.p.text("device", "default") };
                        if r.stream.is_none() || r.device != dev {
                            r.stream = Some(if is_app { Stream::start_app(&b.p.text("app", "Web Browser")) } else { Stream::start(&dev, true) });
                            r.device = dev;
                        }
                        let st = r.stream.as_ref().unwrap();
                        {
                            let mut errs = sh.errors.lock().unwrap();
                            match st.error.lock().unwrap().clone() { Some(e) => { errs.insert(id, e); } None => { errs.remove(&id); } }
                        }
                        {
                            let mut gone = sh.capture_gone.lock().unwrap();
                            match st.gone_text() { Some(e) => { gone.insert(id, e); } None => { gone.remove(&id); } }
                        }
                        st.take(&mut out, now_us);
                        let lost = st.take_lost();
                        if lost > 0 { *sh.capture_lost.lock().unwrap().entry(id).or_default() += lost; }
                        // Advanced: also listen to the default input, mixed in or kept on the left channel
                        if is_app && b.p.num("capture_inputs", 0.0) > 0.5 {
                            let st2 = r.stream2.get_or_insert_with(|| Stream::start("default", true));
                            let mut input = vec![[0f32; 2]; out.len()];
                            st2.take(&mut input, now_us);
                            if let Some(e) = st2.gone_text() { sh.capture_gone.lock().unwrap().insert(id, e); }
                            let lost = st2.take_lost();
                            if lost > 0 { *sh.capture_lost.lock().unwrap().entry(id).or_default() += lost; }
                            out = combine_app_input(&out, &input, b.p.num("split_channels", 0.0) > 0.5);
                        } else { r.stream2 = None; }
                    }
                } else { r.stream = None; r.stream2 = None; sh.capture_gone.lock().unwrap().remove(&id); }
            } else if b.enabled {
                match b.kind.as_str() {
                    "device_output" => {
                        let g = if b.p.num("muted", 0.0) > 0.5 { 0.0 } else { b.p.num("gain", 1.0) as f32 };
                        let dev = b.p.text("device", "default");
                        if r.stream.is_none() || r.device != dev {
                            r.stream = Some(Stream::start(&dev, false));
                            r.device = dev;
                        }
                        let st = r.stream.as_ref().unwrap();
                        match st.error.lock().unwrap().clone() { Some(e) => { sh.errors.lock().unwrap().insert(id, e); } None => { sh.errors.lock().unwrap().remove(&id); } }
                        let mut q = st.queue.lock().unwrap();
                        for f in &out { q.push_back([f[0] * g, f[1] * g]); }
                        while q.len() > 9600 { q.pop_front(); }
                    }
                    "recorder" => record(&sh, b, r, &out, &session, &mut tick),
                    "mixer" => {
                        let tracks: Vec<Vec<Frame>> = ups.iter().take(5).map(|u| u.1.clone()).collect();
                        out = crate::dsp::mix_tracks(&tracks, &b.p, &mut r.dsp.fade_out);
                        if out.is_empty() { out = vec![[0f32; 2]; CHUNK]; }
                    }
                    "ducking" => {
                        let want = b.p.num("overlay", 0.0) as u64;
                        let oi = ups.iter().position(|u| u.0 == want).unwrap_or(0);
                        if let Some((oid, overlay)) = ups.get(oi) {
                            let mut others = vec![[0f32; 2]; CHUNK];
                            for (uid, ub) in &ups { if uid != oid { for (o, f) in others.iter_mut().zip(ub) { o[0] += f[0]; o[1] += f[1]; } } }
                            out = r.dsp.duck(overlay, &others, b.p.num("threshold", -30.0) as f32, b.p.num("ducked", 0.4) as f32);
                        }
                    }
                    "source_switch" => {
                        let i = b.p.num("switch", 0.0) as usize;
                        out = ups.get(i).map(|u| u.1.clone()).or_else(|| ups.first().map(|u| u.1.clone())).unwrap_or(vec![[0f32; 2]; CHUNK]);
                    }
                    "radio_stream" | "rtmp_stream" => {
                        if r.sink.as_ref().map(|s| !s.alive.load(Ordering::Relaxed)).unwrap_or(false) && r.started.map(|t| t.elapsed().as_secs() > 2).unwrap_or(false) {
                            // the program ended: keep its last message and try again after a few seconds
                            let note = r.sink.as_ref().map(|s| s.note.lock().unwrap().clone()).unwrap_or_default();
                            sh.rec.lock().unwrap().insert(id, RecStatus { state: format!("error: {}", if note.is_empty() { tr("the stream stopped") } else { &note }), ..Default::default() });
                            if r.started.map(|t| t.elapsed().as_secs() > 8).unwrap_or(false) { r.sink = None; }
                        } else {
                            if r.sink.is_none() {
                                let shout = b.kind == "radio_stream" && b.p.text("server", "Icecast 2") != "Icecast 2";
                                if shout {
                                    match shoutcast_job(&b.p) {
                                        Ok((a, c)) => { r.sink = Some(Sink::ffmpeg_to(a, Some(c))); r.started = Some(Instant::now()); }
                                        Err(msg) => { sh.rec.lock().unwrap().insert(id, RecStatus { state: format!("error: {msg}"), ..Default::default() }); }
                                    }
                                } else {
                                let args = if b.kind == "radio_stream" { broadcast_args(&b.p) } else { rtmp_args(&b.p) };
                                match args {
                                    Ok(a) => { r.sink = Some(Sink::ffmpeg(a)); r.started = Some(Instant::now()); }
                                    Err(msg) => { sh.rec.lock().unwrap().insert(id, RecStatus { state: format!("error: {msg}"), ..Default::default() }); }
                                }
                                }
                            }
                            if let Some(s) = r.sink.as_ref() {
                                s.send(&out);
                                let secs = r.started.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0);
                                sh.rec.lock().unwrap().insert(id, RecStatus { seconds: secs, state: "streaming".into(), ..Default::default() });
                            }
                        }
                    }
                    "transcribe" => {
                        if r.sink.is_none() {
                            if crate::voz::agent_binary().is_none() {
                                sh.rec.lock().unwrap().insert(id, RecStatus { state: format!("error: {}", crate::voz::VoiceError::NotInstalled.message()), ..Default::default() });
                            } else {
                                // (room for 60 s of sound: the model takes a few seconds per slice, and nothing may be
                                // dropped meanwhile)
                                let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<Frame>>(6000);
                                let note = Arc::new(Mutex::new(String::new()));
                                let (p2, s2, n2) = (b.p.clone(), session.clone(), note.clone());
                                let handle = std::thread::spawn(move || transcribe_worker(rx, p2, s2, n2));
                                let (dtx, _) = std::sync::mpsc::sync_channel(1);
                                r.sink = Some(Sink { tx: dtx, alive: Arc::new(AtomicBool::new(true)), pid: Arc::new(std::sync::atomic::AtomicI32::new(0)), handle: Some(handle), note });
                                r.tf_tx = Some(tx);
                                r.started = Some(Instant::now());
                            }
                        }
                        if let (Some(tx), Some(s)) = (r.tf_tx.as_ref(), r.sink.as_ref()) {
                            let _ = tx.try_send(out.clone());
                            let note = s.note.lock().unwrap().clone();
                            let st = if note.starts_with("error") { note } else if note.is_empty() { "listening".to_string() } else { format!("… {note}") };
                            sh.rec.lock().unwrap().insert(id, RecStatus { seconds: r.started.map(|t| t.elapsed().as_secs_f64()).unwrap_or(0.0), state: st, ..Default::default() });
                        }
                    }
                    _ => {
                        r.dsp.process(b, &mut out);
                        if matches!(b.kind.as_str(), "time_shift" | "noise_reduction" | "voice_denoise") {
                            sh.rec.lock().unwrap().insert(id, RecStatus { seconds: r.dsp.aux, state: b.kind.clone(), ..Default::default() });
                        }
                        if matches!(b.kind.as_str(), "convolution" | "ladspa_plugin") {
                            sh.rec.lock().unwrap().insert(id, RecStatus { state: r.dsp.note.clone(), ..Default::default() });
                        }
                        if b.kind == "voice_isolate" {
                            // (the delay of the isolated sound, in seconds, goes in `seconds`)
                            sh.rec.lock().unwrap().insert(id, RecStatus { seconds: r.dsp.aux, state: r.dsp.note.clone(), ..Default::default() });
                        }
                    }
                }
            } else if matches!(b.kind.as_str(), "radio_stream" | "rtmp_stream" | "transcribe") {
                r.tf_tx = None;
                r.sink = None;
            } else if b.kind == "voice_isolate" {
                r.dsp.release_isolator();
                sh.rec.lock().unwrap().remove(&id);
            } else if b.kind == "recorder" {
                if let Some(rs) = r.rs.as_mut() { if let Some(rec) = rs.rec.take() { let t = Instant::now(); drop(rec); tick.close += us(t); } }
            }
            // (where this block's time goes: a recorder's is counted inside it, by what it did)
            let spent = us(block_start).saturating_sub((tick.open - before.0) + (tick.write - before.1) + (tick.close - before.2));
            match b.kind.as_str() {
                k if is_source(k) => tick.capture += spent,
                "radio_stream" | "rtmp_stream" | "transcribe" | "device_output" => tick.sinks += spent,
                _ => tick.dsp += spent,
            }
            let meter_start = Instant::now();
            // meter
            let mut m = Meter::default();
            let mut sq = [0f32; 2];
            for f in &out { for c in 0..2 { m.peak[c] = m.peak[c].max(f[c].abs()); sq[c] += f[c] * f[c]; } }
            for c in 0..2 { m.rms[c] = (sq[c] / CHUNK as f32).sqrt(); }
            let _ = &mut hold;
            sh.meters.lock().unwrap().insert(id, m);
            bufs.insert(id, out);
            tick.locks += us(meter_start);
        }
        tick.total = us(work_start);
        if tick.total > SLOW_US || tick.late > SLOW_US {
            let mut g = sh.slow.lock().unwrap();
            if g.len() >= SLOW_KEPT { g.remove(0); }
            g.push(tick);
        }
        let load = work_start.elapsed().as_secs_f32() / chunk_dur.as_secs_f32();
        if load > 1.0 { sh.overruns.fetch_add(1, Ordering::Relaxed); }
        load_avg = load_avg * 0.9 + load * 0.1;
        sh.load.store((load_avg * 1000.0) as u32, Ordering::Relaxed);
        // pace to real time
        match pacer.after_pass(us(began)) {
            crate::jitter::Pace::Wait(d) => std::thread::sleep(Duration::from_micros(d)),
            crate::jitter::Pace::Late => {}
            crate::jitter::Pace::Skip(skipped) => {
                // too far behind to make up for: this much time is skipped, every capture drops the same sound (so what
                // follows is where it would be), and the person is told (record)
                sh.skipped_us.fetch_add(skipped * chunk_dur.as_micros() as u64, Ordering::Relaxed);
                for (id, r) in rt.iter() {
                    if !blocks.iter().any(|b| b.id == *id && is_source(&b.kind)) { continue; }
                    for st in [r.stream.as_ref(), r.stream2.as_ref()].into_iter().flatten() { st.skip(skipped as usize * CHUNK); }
                }
            }
        }
        // (how late this pass starts: past the time it was due)
        late = pacer.late(us(began));
    }
    // the files being written are finished by their writers: the engine ends when they did
    drop(rt);
    let closing = std::mem::take(&mut *sh.closing.lock().unwrap());
    for h in closing { let _ = h.join(); }
}

/// "Include audio input": the input is added to the program's sound, or, with "Split between channels",
/// the input goes on the left and the program's sound on the right.
pub fn combine_app_input(app: &[Frame], input: &[Frame], split: bool) -> Vec<Frame> {
    app.iter().zip(input).map(|(a, i)| {
        if split { [0.5 * (i[0] + i[1]), 0.5 * (a[0] + a[1])] } else { [a[0] + i[0], a[1] + i[1]] }
    }).collect()
}

fn topo(blocks: &[Block]) -> Vec<u64> {
    let mut indeg: HashMap<u64, usize> = blocks.iter().map(|b| (b.id, 0)).collect();
    for b in blocks { for o in &b.outs { if let Some(d) = indeg.get_mut(o) { *d += 1; } } }
    let mut ready: Vec<u64> = blocks.iter().filter(|b| indeg[&b.id] == 0).map(|b| b.id).collect();
    let mut order = vec![];
    while let Some(id) = ready.pop() {
        order.push(id);
        if let Some(b) = blocks.iter().find(|b| b.id == id) {
            for o in &b.outs {
                if let Some(d) = indeg.get_mut(o) { *d -= 1; if *d == 0 { ready.push(*o); } }
            }
        }
    }
    order
}

/// Silence detection defaults: below -50 dB counts as silence (room noise of a quiet microphone sits around
/// -60 dB, speech rarely drops under -40 dB), and it must last 10 s so pauses in speech are not cut.
pub const SILENCE_DB: f64 = -50.0;
pub const SILENCE_SECONDS: f64 = 10.0;

fn record(sh: &Arc<Shared>, b: &Block, r: &mut Rt, input: &[Frame], session: &str, tick: &mut SlowTick) {
    let us = |t: Instant| t.elapsed().as_micros() as u64;
    let p = &b.p;
    let rs = r.rs.get_or_insert_with(|| RecState {
        rec: None, unwritten: 0, failed: None, open_error: None, skipped_us: 0, seen_skipped_us: sh.skipped_us.load(Ordering::Relaxed),
        capture_lost: 0, seen_capture: sh.capture_lost.lock().unwrap().clone(), all_bytes: Default::default(), part_bytes: Default::default(), part_frames: 0, rolled: false, continued: false, write_error: None, closed: vec![], counter: 0, silent_frames: 0, silent_state: false, finished: false,
        last_split_req: p.num("split_req", 0.0), elapsed_total: 0.0, file_started: false,
    });
    let status_key = b.id;
    let paused = p.num("pause", 0.0) > 0.5;
    let depth = p.num("depth", 16.0) as u16;
    let mut state = "recording";
    // time the engine skipped since the last pass is missing from the file that was open then and is being written to
    // now (and from no other: not from a file opened in this pass, not while the recorder is paused or waits in silence)
    let was_open = rs.rec.is_some();
    let skipped = sh.skipped_us.load(Ordering::Relaxed);
    let skipped_now = skipped - rs.seen_skipped_us;
    rs.seen_skipped_us = skipped;
    // the same for sound a capture lost since the last pass, when that capture reaches this recorder through the
    // connections (and not for any other recorder)
    let mine = sh.feeds.lock().unwrap().get(&b.id).cloned().unwrap_or_default();
    let mut capture_lost_now = 0;
    for (source, total) in sh.capture_lost.lock().unwrap().iter() {
        let seen = rs.seen_capture.insert(*source, *total).unwrap_or(0);
        if mine.contains(source) { capture_lost_now += total - seen; }
    }
    // a file that stopped being written (the disk is full, the encoder went away): its writer closed it with what it
    // had. The recorder stops and says why, instead of going on as if it recorded, or opening file after file
    if let Some(e) = rs.rec.as_ref().and_then(|rec| rec.failed()) {
        (rs.rec, rs.write_error, rs.finished) = (None, Some(e), true);
    }
    // (a file being finished may still fail: that is said too)
    let mut late = None;
    rs.closed.retain(|st| { if let Some(e) = st.failed.lock().unwrap().clone() { late = Some(e); } !st.done.load(Ordering::SeqCst) });
    if late.is_some() && rs.write_error.is_none() { rs.write_error = late; }

    // split button
    let req = p.num("split_req", 0.0);
    if req != rs.last_split_req {
        rs.last_split_req = req;
        if let Some(rec) = rs.rec.take() { { let t = Instant::now(); rs.closed.push(rec.status.clone()); drop(rec); tick.close += us(t); } }
    }

    // silence handling
    let peak = input.iter().fold(0f32, |m, f| m.max(f[0].abs()).max(f[1].abs()));
    let thr = db_to_lin(p.num("silence_db", SILENCE_DB) as f32);
    let silence_time = p.num("silence_time", SILENCE_SECONDS).clamp(0.0, 99.9);
    let silence_on = p.num("silence_on", 0.0) > 0.5;
    if silence_on {
        if peak < thr { rs.silent_frames += CHUNK as u64; } else { rs.silent_frames = 0; }
        let needed = (silence_time * SR as f64) as u64;
        let long_silence = rs.silent_frames >= needed;
        match p.num("silence_action", 1.0) as i32 {
            1 => { rs.silent_state = long_silence; }
            2 => { if long_silence { if let Some(rec) = rs.rec.take() { { let t = Instant::now(); rs.closed.push(rec.status.clone()); drop(rec); tick.close += us(t); } } rs.silent_state = true; } else if peak >= thr { rs.silent_state = false; } }
            3 => { if long_silence && rs.file_started { if let Some(rec) = rs.rec.take() { { let t = Instant::now(); rs.closed.push(rec.status.clone()); drop(rec); tick.close += us(t); } } rs.finished = true; } }
            _ => {}
        }
    } else { rs.silent_state = false; rs.silent_frames = 0; }

    if rs.finished {
        state = "finished";
    } else if paused {
        state = "paused";
    } else if rs.silent_state {
        state = "silent";
    } else {
        // a file that could not be opened (its writer says so): the error stays, and opening is tried again in 2 s
        if let Some(e) = rs.rec.as_ref().and_then(|rec| rec.error()) {
            (rs.rec, rs.failed, rs.open_error) = (None, Some(Instant::now()), Some(e));
            rs.counter -= 1;
            rs.rolled = rs.continued;
        }
        if rs.rec.is_none() && rs.failed.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            let e = rs.open_error.clone().unwrap_or_default();
            sh.rec.lock().unwrap().insert(status_key, RecStatus { state: format!("error: {e}"), ..Default::default() });
            return;
        }
        if rs.rec.is_none() {
            rs.counter += 1;
            let t = Instant::now();
            // (a new part, unless the recorder itself changed files)
            if !rs.rolled { (rs.part_bytes, rs.part_frames) = (Default::default(), 0); }
            (rs.continued, rs.rolled) = (rs.rolled, false);
            (rs.rec, rs.failed, rs.file_started) = (Some(RecFile::open(sh, b, session, rs.counter, [rs.all_bytes.clone(), rs.part_bytes.clone()])), None, true);
            tick.open += us(t);
        }
        if let Some(rec) = rs.rec.as_mut() {
            let t = Instant::now();
            if !rec.send(input, depth, p.num("dither", 0.0) as i32) {
                rs.unwritten += input.len() as u64;
                sh.unwritten.fetch_add(input.len() as u64, Ordering::Relaxed);
            }
            rs.part_frames += input.len() as u64;
            if was_open { (rs.skipped_us, rs.capture_lost) = (rs.skipped_us + skipped_now, rs.capture_lost + capture_lost_now); }
            sh.most_queued.fetch_max(rec.queued(), Ordering::Relaxed);
            tick.write += us(t);
        }
        // file limits
        let (mut split_now, mut stop_now) = (false, false);
        if let Some(rec) = rs.rec.as_ref() {
            // (a part's time and size: the file's, or those of the files the recorder itself changed between. Else a
            // split asked for after more than one file can hold would never come)
            let _ = rec;
            let secs = rs.part_frames as f64 / SR as f64;
            let mb = rs.part_bytes.load(Ordering::Relaxed) as f64 / 1_048_576.0;
            if p.num("split_on", 0.0) > 0.5 {
                let (is_t, amt) = limit_frames(&p.text("split_unit", "space*1"), p.num("split_size", 5.0));
                split_now = if is_t { secs >= amt } else { mb >= amt };
            }
            rs.elapsed_total += CHUNK as f64 / SR as f64;
            if p.num("stop_on", 0.0) > 0.5 {
                let (is_t, amt) = limit_frames(&p.text("stop_unit", "time*3600"), p.num("stop_size", 1.0));
                // stops only once the total has gone past the limit, so a one-hour limit gives a full hour
                // (the size, like the time, is the whole recording's: every file of it, also when the recorder went on
                // in a new file by itself. One file's size never reaches a limit of 4 GB or more: it changes files first)
                stop_now = if is_t { rs.elapsed_total > amt } else { rs.all_bytes.load(Ordering::Relaxed) as f64 / 1_048_576.0 > amt };
            }
        }
        // (a WAV or AIFF goes on in the next file before the size its header cannot say)
        if let Some(rec) = rs.rec.as_ref() {
            if !split_now && !stop_now && roll_at(&rec.path()).is_some_and(|size| rec.bytes() + rec.queued() * QUEUED_BLOCK_BYTES >= size) {
                (split_now, rs.rolled) = (true, true);
            }
        }
        if split_now || stop_now {
            if let Some(rec) = rs.rec.take() { { let t = Instant::now(); rs.closed.push(rec.status.clone()); drop(rec); tick.close += us(t); } }
            if stop_now { rs.finished = true; state = "finished"; }
        }
    }
    let (file, secs, bytes) = match rs.rec.as_ref() {
        Some(r) => (r.path(), rs.part_frames as f64 / SR as f64, rs.part_bytes.load(Ordering::Relaxed)),
        None => (String::new(), 0.0, 0),
    };
    // (a file being tried again after an error says "recording" only once it is open)
    if rs.rec.is_some() && !file.is_empty() { rs.open_error = None; }
    let state = match (&rs.open_error, &rs.write_error, state) {
        (Some(e), _, "recording") | (_, Some(e), "finished") => format!("error: {e}"),
        _ => state.to_string(),
    };
    let mut g = sh.rec.lock().unwrap();
    let old = g.get(&status_key).cloned().unwrap_or_default();
    g.insert(status_key, RecStatus {
        file: if file.is_empty() { old.file } else { file },
        seconds: if rs.rec.is_some() { secs } else { old.seconds },
        bytes: if rs.rec.is_some() { bytes } else { old.bytes },
        state,
    });
    drop(g);
    // sound that was lost is said on the recorder, and stays said
    // and so is a capture of this recorder whose device is not there, for as long as it is not: the file gets silence
    // for it. The notice is what there is to say now: it goes away when there is nothing (a device that came back)
    let mut gone: Vec<(u64, String)> = sh.capture_gone.lock().unwrap().iter().filter(|(source, _)| mine.contains(source)).map(|(source, text)| (*source, text.clone())).collect();
    gone.sort();
    let mut parts: Vec<String> = gone.into_iter().map(|(_, text)| text).collect();
    parts.dedup();
    parts.extend(loss_note(rs.write_error.as_deref(), rs.skipped_us, rs.unwritten, rs.capture_lost));
    let mut errors = sh.errors.lock().unwrap();
    if parts.is_empty() { errors.remove(&b.id); } else { errors.insert(b.id, parts.join(" · ")); }
    drop(errors);
    let _ = lin_to_db(1.0);
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_slow_writer_never_holds_the_audio_thread_and_what_does_not_fit_is_counted() {
        // a writer that takes 20 ms for every block (a disk that cannot keep up) and a queue of 10 blocks
        let closing: Closing = Default::default();
        let got: Arc<Mutex<Vec<f32>>> = Default::default();
        let g = got.clone();
        let mut rec = RecFile::start(&closing, 10, (&Default::default(), u64::MAX, 0), move |rx, _| {
            for (data, _, _) in rx { std::thread::sleep(Duration::from_millis(20)); g.lock().unwrap().push(data[0][0]); }
        });
        let t = Instant::now();
        let mut slowest = Duration::ZERO;
        for i in 0..100 {
            let one = Instant::now();
            rec.send(&vec![[i as f32; 2]; CHUNK], 16, 0);
            slowest = slowest.max(one.elapsed());
        }
        // the audio thread handed 100 blocks over without waiting for the writer once
        assert!(slowest < Duration::from_millis(10) && t.elapsed() < Duration::from_millis(15), "a send took {slowest:?}, the hundred {:?}", t.elapsed());
        let (sent, lost) = (rec.frames / CHUNK as u64, rec.lost / CHUNK as u64);
        assert_eq!(sent + lost, 100);
        assert!((10..=12).contains(&sent), "{sent} blocks fit in a queue of 10");
        // finishing does not wait either; the writer writes what it was given, in order, and nothing else
        let t = Instant::now();
        drop(rec);
        assert!(t.elapsed() < Duration::from_millis(10));
        for h in std::mem::take(&mut *closing.lock().unwrap()) { h.join().unwrap(); }
        let got = got.lock().unwrap().clone();
        assert_eq!(got.len() as u64, sent);
        assert!(got.windows(2).all(|w| w[1] > w[0]) && got[0] == 0.0, "{got:?}");
        // and the person is told how much
        let note = loss_note(None, 0, lost * CHUNK as u64, 0).unwrap();
        assert!(note.contains("0.9") && loss_note(None, 0, 0, 0).is_none(), "{note}");
        assert!(loss_note(None, 250_000, 0, 0).unwrap().contains("0.3") || loss_note(None, 250_000, 0, 0).unwrap().contains("0.2"));
        let all = loss_note(Some("could not write"), 1_000_000, 48_000, 96_000).unwrap();
        let said = |text: &str, secs: &str| trf(text, &[("secs", secs.to_string())]);
        assert_eq!(all, format!("could not write · {} · {} · {}", said("The computer could not keep up: {secs} s of sound were skipped", "1.0"), said("The disk could not keep up: {secs} s of sound were not recorded", "1.0"), said("The sound source could not keep up: {secs} s of sound were lost", "2.0")));
    }

    #[test]
    fn a_writer_that_stops_for_a_while_loses_nothing() {
        // the disk does not answer for 300 ms, once (what the measurements showed: one write of 200 ms), with the real queue
        let closing: Closing = Default::default();
        let got: Arc<Mutex<Vec<f32>>> = Default::default();
        let g = got.clone();
        let mut rec = RecFile::start(&closing, WRITER_BLOCKS, (&Default::default(), u64::MAX, 0), move |rx, _| {
            for (n, (data, _, _)) in rx.into_iter().enumerate() {
                if n == 20 { std::thread::sleep(Duration::from_millis(300)); }
                g.lock().unwrap().push(data[0][0]);
            }
        });
        for i in 0..100 {
            assert!(rec.send(&vec![[i as f32; 2]; CHUNK], 16, 0));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(rec.lost, 0);
        drop(rec);
        for h in std::mem::take(&mut *closing.lock().unwrap()) { h.join().unwrap(); }
        assert_eq!(*got.lock().unwrap(), (0..100).map(|i| i as f32).collect::<Vec<_>>());
    }

    #[test]
    fn skipped_time_is_said_on_the_recorder_that_was_recording_and_a_file_that_does_not_open_keeps_its_error() {
        let dir = test_home().join("skipped");
        let _ = std::fs::remove_dir_all(&dir);
        let sh = Arc::new(Shared::default());
        let mut s = crate::model::Session::new("S");
        let id = s.add_block("recorder", 1.0, 1.0);
        let mut b = s.blocks.iter().find(|b| b.id == id).unwrap().clone();
        let rt = || Rt { dsp: Dsp::default(), rs: None, stream: None, stream2: None, device: String::new(), sink: None, started: None, tf_tx: None };
        b.p.set_text("folder", &dir.to_string_lossy()); b.p.set_text("file_name", "pulo"); b.p.set_text("format", "WAV");
        let (mut r, mut tick, block) = (rt(), SlowTick::default(), vec![[0.1f32; 2]; CHUNK]);
        // time skipped before this recorder had a file is not its loss
        sh.skipped_us.store(700_000, Ordering::Relaxed);
        record(&sh, &b, &mut r, &block, "S", &mut tick);
        assert!(sh.errors.lock().unwrap().get(&b.id).is_none());
        // time skipped while it records is
        sh.skipped_us.store(1_950_000, Ordering::Relaxed);
        record(&sh, &b, &mut r, &block, "S", &mut tick);
        let note = sh.errors.lock().unwrap().get(&b.id).cloned().expect("the recorder says what was skipped");
        assert!(note.contains("1.2") || note.contains("1.3"), "{note}");
        drop(r);
        for h in std::mem::take(&mut *sh.closing.lock().unwrap()) { h.join().unwrap(); }
        // a folder that cannot be made: the state is the error, pass after pass, and never "recording" in between
        std::fs::write(dir.join("arquivo"), b"x").unwrap();
        b.p.set_text("folder", &dir.join("arquivo").join("dentro").to_string_lossy());
        let mut r = rt();
        let mut states = vec![];
        for _ in 0..60 {
            record(&sh, &b, &mut r, &block, "S", &mut tick);
            std::thread::sleep(Duration::from_millis(5));
            states.push(sh.rec.lock().unwrap().get(&b.id).map(|s| s.state.clone()).unwrap_or_default());
        }
        assert!(states[20..].iter().all(|s| s.starts_with("error: ")), "{states:?}");
        drop(r);
        for h in std::mem::take(&mut *sh.closing.lock().unwrap()) { h.join().unwrap(); }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A tone into `n` recorders that write `format` into `dir`, with the name every recorder has by default.
    fn tone_into_recorders(n: usize, format: &str, dir: &std::path::Path) -> crate::model::Session {
        let mut s = crate::model::Session::new("Faixas");
        let tone = s.add_block("test_tone", 2.0, 2.0);
        for i in 0..n {
            let r = s.add_block("recorder", 8.0, 2.0 + i as f32);
            s.connect(tone, r);
            for b in s.blocks.iter_mut() { if b.id == r { b.p.set_text("folder", &dir.to_string_lossy()); b.p.set_text("format", format); } }
        }
        s
    }

    #[test]
    fn recorders_that_open_together_get_a_file_each() {
        // every recorder opens its file in its writer's thread, at the same moment, with the same default name
        for format in ["WAV", "MP3", "FLAC"] {
            if format != "WAV" && !ffmpeg_available() { continue; }
            for n in [2usize, 4, 8] {
                for round in 0..if format == "WAV" { 6 } else { 2 } {
                    let dir = test_home().join(format!("faixas-{format}-{n}-{round}"));
                    let _ = std::fs::remove_dir_all(&dir);
                    let s = tone_into_recorders(n, format, &dir);
                    let eng = Engine::start(s.blocks.clone(), &s.name);
                    std::thread::sleep(Duration::from_millis(if format == "WAV" { 250 } else { 500 }));
                    let sh = eng.shared.clone();
                    drop(eng);
                    let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
                    assert_eq!(files.len(), n, "{format}, {n} recorders, round {round}: {files:?}");
                    for f in &files {
                        let size = std::fs::metadata(f).unwrap().len();
                        assert!(size > 1000, "{f:?} has {size} bytes");
                        if format == "WAV" { assert!(hound::WavReader::open(f).unwrap().duration() > 4_800, "{f:?}"); }
                    }
                    let mut ended: Vec<String> = sh.events.lock().unwrap().iter().map(|e| e.path.clone()).collect();
                    ended.sort();
                    ended.dedup();
                    assert_eq!(ended.len(), n, "each recorder finished a file of its own: {ended:?}");
                    assert!(sh.errors.lock().unwrap().is_empty(), "{:?}", sh.errors.lock().unwrap());
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
        }
    }

    #[test]
    fn a_name_is_taken_by_creating_the_file_and_a_file_that_is_there_is_never_written_over() {
        let dir = test_home().join("nomes");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // sixteen threads ask for the same name at once: sixteen files
        let got: Vec<std::path::PathBuf> = std::thread::scope(|sc| {
            let hs: Vec<_> = (0..16).map(|_| sc.spawn(|| reserve_path(&dir, "Gravação", "wav").unwrap().0)).collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut names: Vec<_> = got.iter().map(|p| p.file_name().unwrap().to_string_lossy().to_string()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 16, "{names:?}");
        assert!(names.contains(&"Gravação.wav".to_string()) && names.contains(&"Gravação 16.wav".to_string()), "{names:?}");
        // a file that is there is never written over, whatever is in it
        std::fs::write(dir.join("Antiga.wav"), b"a recording from before").unwrap();
        assert_eq!(reserve_path(&dir, "Antiga", "wav").unwrap().0, dir.join("Antiga 2.wav"));
        assert_eq!(std::fs::read(dir.join("Antiga.wav")).unwrap(), b"a recording from before");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_full_disk_stops_the_recorder_says_so_and_leaves_a_file_that_can_be_read() {
        for format in ["WAV", "AIFF"] {
            let dir = test_home().join(format!("disco-cheio-{format}"));
            let _ = std::fs::remove_dir_all(&dir);
            // the file cannot grow past 300 kB: about a second and a half of sound
            FULL_AT.lock().unwrap().push((dir.to_string_lossy().to_string(), 300_000));
            let s = tone_into_recorders(1, format, &dir);
            let rec_id = s.blocks.iter().find(|b| b.kind == "recorder").unwrap().id;
            let eng = Engine::start(s.blocks.clone(), &s.name);
            std::thread::sleep(Duration::from_millis(2600));
            let sh = eng.shared.clone();
            // while the engine still runs: the recorder stopped, with the reason as its state and as its notice
            let status = sh.rec.lock().unwrap().get(&rec_id).cloned().unwrap();
            let why = trf("could not write the file: {err}", &[("err", String::new())]);
            assert!(status.state.starts_with(&format!("error: {why}")), "{format}: {}", status.state);
            let note = sh.errors.lock().unwrap().get(&rec_id).cloned().expect("the recorder says why it stopped");
            assert!(note.contains(&why), "{note}");
            let bytes = status.bytes;
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(sh.rec.lock().unwrap().get(&rec_id).unwrap().bytes, bytes, "the count of bytes written stopped");
            drop(eng);
            // one file, not one after another; it is no longer than the disk let it be, and what it says it holds is there
            let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
            assert_eq!(files.len(), 1, "{files:?}");
            assert!(std::fs::metadata(&files[0]).unwrap().len() <= 300_000);
            let frames = if format == "WAV" {
                let mut r = hound::WavReader::open(&files[0]).expect("the file is a WAV that opens");
                let n = r.duration() as u64;
                assert_eq!(r.samples::<i16>().filter(|x| x.is_ok()).count() as u64, n * 2, "every sample the header promises is in the file");
                n
            } else {
                let raw = std::fs::read(&files[0]).unwrap();
                assert_eq!(&raw[..4], b"FORM");
                let n = u32::from_be_bytes([raw[22], raw[23], raw[24], raw[25]]) as u64;
                assert!(54 + n * 4 <= raw.len() as u64, "the header promises {n} frames and the file has {} bytes", raw.len());
                n
            };
            assert!((48_000..=75_000).contains(&frames), "{format}: {frames} frames can be read");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_recording_cut_short_is_a_file_that_can_be_read() {
        // what is on the disk while the recording goes on is what a killed program or a power cut leaves
        for format in ["WAV", "AIFF"] {
            let dir = test_home().join(format!("cortada-{format}"));
            let _ = std::fs::remove_dir_all(&dir);
            let s = tone_into_recorders(1, format, &dir);
            let eng = Engine::start(s.blocks.clone(), &s.name);
            std::thread::sleep(Duration::from_millis(2300));
            let file = std::fs::read_dir(&dir).unwrap().flatten().next().unwrap().path();
            let copy = test_home().join(format!("cortada-copia.{format}"));
            std::fs::copy(&file, &copy).unwrap();
            drop(eng);
            let frames = if format == "WAV" { hound::WavReader::open(&copy).expect("the header was written").duration() as u64 } else {
                let raw = std::fs::read(&copy).unwrap();
                let n = u32::from_be_bytes([raw[22], raw[23], raw[24], raw[25]]) as u64;
                assert!(54 + n * 4 <= raw.len() as u64);
                n
            };
            assert!((48_000..=115_000).contains(&frames), "{format}: the file cut at 2.3 s says it has {frames} frames");
            let _ = std::fs::remove_file(&copy);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn all_the_writers_together_hold_no_more_than_their_limit() {
        // four recorders whose disk stopped answering: each queue would take 50 blocks, all together may take 60
        let closing: Closing = Default::default();
        let all: Arc<AtomicU64> = Default::default();
        let go = Arc::new(AtomicBool::new(false));
        let mut recs: Vec<RecFile> = (0..4).map(|_| {
            let go = go.clone();
            RecFile::start(&closing, 50, (&all, 60, 0), move |rx, _| { while !go.load(Ordering::SeqCst) { std::thread::sleep(Duration::from_millis(2)); } for _ in rx {} })
        }).collect();
        for _ in 0..100 { for r in recs.iter_mut() { r.send(&[[0.0; 2]; CHUNK], 16, 0); } }
        let (sent, lost): (u64, u64) = recs.iter().fold((0, 0), |a, r| (a.0 + r.frames / CHUNK as u64, a.1 + r.lost / CHUNK as u64));
        assert_eq!((sent, lost), (60, 340));
        assert_eq!(all.load(Ordering::Relaxed), 60);
        // the disk answers again: the queues empty, and there is room again
        go.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(all.load(Ordering::Relaxed), 0);
        assert!(recs[0].send(&[[0.0; 2]; CHUNK], 16, 0));
        drop(recs);
        for h in std::mem::take(&mut *closing.lock().unwrap()) { h.join().unwrap(); }
        assert_eq!(all.load(Ordering::Relaxed), 0);
    }

    /// A recorder block that writes WAV into `dir`, and its runtime state.
    fn test_recorder(s: &mut crate::model::Session, dir: &std::path::Path, name: &str) -> u64 {
        let id = s.add_block("recorder", 8.0, 2.0);
        for b in s.blocks.iter_mut() { if b.id == id { b.p.set_text("folder", &dir.to_string_lossy()); b.p.set_text("file_name", name); b.p.set_text("format", "WAV"); } }
        id
    }

    #[test]
    fn sound_a_capture_lost_is_said_only_on_the_recorders_that_record_that_capture() {
        let dir = test_home().join("captura-perdida");
        let _ = std::fs::remove_dir_all(&dir);
        // a device through an effect into recorder A and, with a program, through a mixer into recorder M; the program
        // alone into recorder B; a test tone into recorder T, which records no capture at all
        let mut s = crate::model::Session::new("S");
        let (device, program, tone) = (s.add_block("device_input", 1.0, 1.0), s.add_block("app_source", 1.0, 2.0), s.add_block("test_tone", 1.0, 3.0));
        let (effect, mixer) = (s.add_block("volume", 2.0, 1.0), s.add_block("mixer", 2.0, 2.0));
        let (ra, rm, rb, rt) = (test_recorder(&mut s, &dir, "a"), test_recorder(&mut s, &dir, "m"), test_recorder(&mut s, &dir, "b"), test_recorder(&mut s, &dir, "t"));
        for (from, to) in [(device, effect), (effect, ra), (device, mixer), (program, mixer), (mixer, rm), (program, rb), (tone, rt)] { s.connect(from, to); }
        let feeds = capture_sources(&s.blocks);
        let of = |r: u64| { let mut v = feeds.get(&r).cloned().unwrap_or_default(); v.sort(); v };
        assert_eq!((of(ra), of(rm), of(rb), of(rt)), (vec![device], vec![device.min(program), device.max(program)], vec![program], vec![]));

        let sh = Arc::new(Shared::default());
        *sh.feeds.lock().unwrap() = feeds;
        let rt_new = || Rt { dsp: Dsp::default(), rs: None, stream: None, stream2: None, device: String::new(), sink: None, started: None, tf_tx: None };
        let mut rts: Vec<(u64, Rt)> = [ra, rm, rb, rt].iter().map(|id| (*id, rt_new())).collect();
        let (mut tick, block) = (SlowTick::default(), vec![[0.1f32; 2]; CHUNK]);
        let mut pass = |rts: &mut Vec<(u64, Rt)>| for (id, r) in rts.iter_mut() { record(&sh, s.blocks.iter().find(|b| b.id == *id).unwrap(), r, &block, "S", &mut tick); };
        // what the device lost before these recorders had a file is not their loss
        sh.capture_lost.lock().unwrap().insert(device, 480_000);
        pass(&mut rts);
        assert!(sh.errors.lock().unwrap().is_empty(), "{:?}", sh.errors.lock().unwrap());
        // the device's queue overflows by 1.5 s while they record: A and M say so, B and T say nothing
        *sh.capture_lost.lock().unwrap().get_mut(&device).unwrap() += 72_000;
        pass(&mut rts);
        let said = trf("The sound source could not keep up: {secs} s of sound were lost", &[("secs", "1.5".to_string())]);
        let notes = sh.errors.lock().unwrap().clone();
        assert_eq!((notes.get(&ra), notes.get(&rm), notes.get(&rb), notes.get(&rt)), (Some(&said), Some(&said), None, None));
        // the program loses half a second: M now says 2.0 s, B says 0.5 s, A stays, T still says nothing
        sh.capture_lost.lock().unwrap().insert(program, 24_000);
        pass(&mut rts);
        let notes = sh.errors.lock().unwrap().clone();
        let secs = |v: &str| trf("The sound source could not keep up: {secs} s of sound were lost", &[("secs", v.to_string())]);
        assert_eq!((notes.get(&ra), notes.get(&rm), notes.get(&rb), notes.get(&rt)), (Some(&secs("1.5")), Some(&secs("2.0")), Some(&secs("0.5")), None));
        drop(rts);
        for h in std::mem::take(&mut *sh.closing.lock().unwrap()) { h.join().unwrap(); }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recording_goes_on_in_a_new_file_before_the_size_a_wav_header_cannot_say() {
        for format in ["WAV", "AIFF"] {
            let dir = test_home().join(format!("quatro-gb-{format}"));
            let _ = std::fs::remove_dir_all(&dir);
            // (the 4 GB of the real limit, made 400 kB here: about two seconds of sound)
            ROLL_AT_TEST.lock().unwrap().push((dir.to_string_lossy().to_string(), 400_000));
            let s = tone_into_recorders(1, format, &dir);
            let rec_id = s.blocks.iter().find(|b| b.kind == "recorder").unwrap().id;
            let eng = Engine::start(s.blocks.clone(), &s.name);
            std::thread::sleep(Duration::from_millis(5200));
            let sh = eng.shared.clone();
            drop(eng);
            assert!(sh.errors.lock().unwrap().get(&rec_id).is_none(), "{:?}", sh.errors.lock().unwrap());
            let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
            files.sort();
            assert!((3..=4).contains(&files.len()), "5.2 s of sound at about 2 s a file: {files:?}");
            let mut frames = 0u64;
            for f in &files {
                let size = std::fs::metadata(f).unwrap().len();
                assert!(size <= 400_000 + 2 * QUEUED_BLOCK_BYTES + 100, "{f:?} has {size} bytes");
                frames += if format == "WAV" { hound::WavReader::open(f).unwrap().duration() as u64 } else {
                    let raw = std::fs::read(f).unwrap();
                    let n = u32::from_be_bytes([raw[22], raw[23], raw[24], raw[25]]) as u64;
                    assert_eq!(54 + n * 4, raw.len() as u64);
                    n
                };
            }
            // nothing is lost between one file and the next: every block the engine made is in one of them
            let made = sh.events.lock().unwrap().iter().map(|e| (e.seconds * SR as f64).round() as u64).sum::<u64>();
            assert_eq!(frames, made);
            assert!((240_000..=264_000).contains(&frames), "{frames} frames in 5.2 s");
            assert_eq!(sh.unwritten.load(Ordering::Relaxed), 0);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_writer_never_writes_past_the_size_the_header_can_say() {
        let dir = test_home().join("quatro-gb-escritor");
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = crate::model::Session::new("S");
        let id = test_recorder(&mut s, &dir, "limite");
        let b = s.blocks.iter().find(|b| b.id == id).unwrap().clone();
        let mut rec = open_recording(&b, "S", 1, 48000).unwrap();
        let block = vec![[0.25f32; 2]; CHUNK];
        for _ in 0..150 { write_frames(&mut rec, &block, 16, 0); }
        assert!(rec.failed.is_none());
        // (as if 4 GB had been written: the next block would not fit in what the header can say)
        rec.bytes = u32::MAX as u64 - 1000;
        write_frames(&mut rec, &block, 16, 0);
        assert!(rec.failed.is_some(), "the writer stops instead of letting the count wrap around");
        let path = rec.path.clone();
        assert!(close_recording(rec).is_some());
        assert_eq!(hound::WavReader::open(&path).unwrap().duration(), 150 * CHUNK as u32);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recorders_stuck_on_a_disk_do_not_take_the_room_of_one_that_writes() {
        // five recorders whose disk stopped answering and one that writes well, with the real limits
        let closing: Closing = Default::default();
        let all: Arc<AtomicU64> = Default::default();
        let go = Arc::new(AtomicBool::new(false));
        let mut stuck: Vec<RecFile> = (0..5).map(|_| {
            let go = go.clone();
            RecFile::start(&closing, WRITER_BLOCKS, (&all, ALL_WRITERS_BLOCKS, OWN_BLOCKS), move |rx, _| { while !go.load(Ordering::SeqCst) { std::thread::sleep(Duration::from_millis(2)); } for _ in rx {} })
        }).collect();
        let mut well = RecFile::start(&closing, WRITER_BLOCKS, (&all, ALL_WRITERS_BLOCKS, OWN_BLOCKS), |rx, _| for _ in rx {});
        for i in 0..3500 {
            for r in stuck.iter_mut() { r.send(&[[0.0; 2]; 1], 16, 0); }
            assert!(well.send(&[[0.0; 2]; 1], 16, 0), "the recorder that writes lost block {i}");
            // (the one that writes keeps up, as a disk does: its queue stays short)
            while well.queued() > 100 { std::thread::yield_now(); }
        }
        assert_eq!(well.lost, 0);
        // the stuck ones hold the total and no more than a share each on top of it, and say what they lost
        let held: u64 = stuck.iter().map(|r| r.queued()).sum();
        assert!((ALL_WRITERS_BLOCKS - 200..=ALL_WRITERS_BLOCKS + 5 * OWN_BLOCKS).contains(&held), "{held} blocks wait");
        assert_eq!(stuck.iter().map(|r| r.frames + r.lost).sum::<u64>(), 5 * 3500);
        assert!(stuck.iter().all(|r| r.lost > 0));
        go.store(true, Ordering::SeqCst);
        drop((stuck, well));
        for h in std::mem::take(&mut *closing.lock().unwrap()) { h.join().unwrap(); }
        assert_eq!(all.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn only_the_very_file_this_program_reserved_still_empty_and_of_a_process_that_is_gone_is_removed() {
        let dir = std::fs::canonicalize(test_home().parent().unwrap()).unwrap().join(test_home().file_name().unwrap()).join("reservas");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("pasta")).unwrap();
        let list = dir.join("lista");
        // a process that is gone (it ran and ended), and one that is there and is not this one (the one that runs the tests)
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let gone = child.id();
        child.wait().unwrap();
        let file = |name: &str, content: &[u8]| { let p = dir.join(name); std::fs::write(&p, content).unwrap(); p };
        let line = |pid: u32, p: &std::path::Path| reservation_line(pid, p).unwrap();
        let left_empty = file("vazio.mp3", b"");
        let written = file("gravado.mp3", b"");
        let in_use = file("em-uso.mp3", b"");
        let not_listed = file("de-outro.mp3", b"");
        let made_again = file("refeito.mp3", b"");
        let moved_folder = file("pasta/na-pasta.mp3", b"");
        let wrong_pid = file("pid-errado.mp3", b"");
        let ours_now = file("nosso.mp3", b"");
        let mut lines = vec![line(gone, &left_empty), line(gone, &written), line(std::os::unix::process::parent_id(), &in_use), line(gone, &made_again), line(gone, &moved_folder)];
        // lines nobody of ours wrote: process 0 and -1, a made-up file number, a link, a folder, text
        lines.push(line(gone, &wrong_pid).replacen(&gone.to_string(), "0", 1));
        lines.push(line(gone, &wrong_pid).replacen(&gone.to_string(), "-1", 1));
        lines.push(format!("{gone}\t1\t1\t1\t1\t{}", not_listed.display()));
        std::os::unix::fs::symlink(&not_listed, dir.join("atalho.mp3")).unwrap();
        lines.push(format!("{gone}\t1\t1\t1\t1\t{}", dir.join("atalho.mp3").display()));
        lines.push(format!("{gone}\t1\t1\t1\t1\t{}", dir.join("pasta").display()));
        lines.push("not a line".into());
        lines.push(format!("{gone}\t{}", not_listed.display()));
        std::fs::write(&list, lines.join("\n") + "\n").unwrap();
        // since the reservation: one file got its sound; one was removed and made again, empty, at the same path; one
        // folder was swapped for a link to another folder with an empty file of the same name
        std::fs::write(&written, b"sound").unwrap();
        std::fs::remove_file(&made_again).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&made_again, b"").unwrap();
        std::fs::rename(dir.join("pasta"), dir.join("pasta-de-verdade")).unwrap();
        std::fs::create_dir_all(dir.join("outra")).unwrap();
        std::fs::write(dir.join("outra/na-pasta.mp3"), b"").unwrap();
        std::os::unix::fs::symlink(dir.join("outra"), dir.join("pasta")).unwrap();
        note_reservation(&list, &ours_now);
        // while the program runs: only the file that is still the empty one it reserved goes; its own reservations stay
        assert_eq!(sweep_reservations(&list, false), vec![left_empty.clone()]);
        for kept in [&written, &in_use, &not_listed, &made_again, &wrong_pid, &ours_now, &dir.join("outra/na-pasta.mp3"), &dir.join("pasta-de-verdade/na-pasta.mp3"), &dir.join("atalho.mp3")] {
            assert!(kept.exists(), "{kept:?} was removed");
        }
        assert!(!left_empty.exists());
        assert_eq!(std::fs::read(&written).unwrap(), b"sound");
        let kept = std::fs::read_to_string(&list).unwrap();
        assert_eq!(kept.lines().count(), 2, "the one in use and ours: {kept}");
        // an encoder that wrote: the reservation is forgotten, and the file is never touched again
        std::fs::write(&ours_now, b"encoded").unwrap();
        forget_reservation(&list, &ours_now);
        assert_eq!(std::fs::read_to_string(&list).unwrap().lines().count(), 1);
        // at the next start (the same process number, as it happens): a line of ours is from before
        std::fs::write(&ours_now, b"").unwrap();
        note_reservation(&list, &ours_now);
        assert_eq!(sweep_reservations(&list, true), vec![ours_now.clone()]);
        assert!(in_use.exists() && not_listed.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_after_a_size_counts_every_file_of_the_recording_and_the_screen_goes_on_across_a_change_of_file() {
        let dir = test_home().join("parar-por-tamanho");
        let _ = std::fs::remove_dir_all(&dir);
        // the recorder changes files by itself at 400 kB (the 4 GB of the real thing), and is asked to stop after 1 MB
        ROLL_AT_TEST.lock().unwrap().push((dir.to_string_lossy().to_string(), 400_000));
        let mut s = tone_into_recorders(1, "WAV", &dir);
        let rec_id = s.blocks.iter().find(|b| b.kind == "recorder").unwrap().id;
        for b in s.blocks.iter_mut() { if b.id == rec_id { b.p.set("stop_on", 1.0); b.p.set("stop_size", 1.0); b.p.set_text("stop_unit", "space*1"); } }
        let eng = Engine::start(s.blocks.clone(), &s.name);
        let sh = eng.shared.clone();
        // 1 MB of 16-bit stereo is 5.46 s. On the way: the time and the size shown go on across the changes of file
        let mut shown: Vec<(f64, u64, String)> = vec![];
        for _ in 0..75 {
            std::thread::sleep(Duration::from_millis(100));
            if let Some(st) = sh.rec.lock().unwrap().get(&rec_id) { shown.push((st.seconds, st.bytes, st.state.clone())); }
        }
        drop(eng);
        let recording: Vec<&(f64, u64, String)> = shown.iter().filter(|s| s.2 == "recording").collect();
        assert!(recording.windows(2).all(|w| w[1].0 >= w[0].0 && w[1].1 >= w[0].1), "the time or the size went back: {recording:?}");
        let last = recording.last().unwrap();
        assert!(last.0 > 5.0 && last.1 > 950_000, "shown at the end: {last:?}");
        assert_eq!(shown.last().unwrap().2, "finished", "{:?}", shown.last());
        // three files, 1 MB in all (and what was waiting for the writer when the limit was seen: under 0.2 s)
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(files.len(), 3, "{files:?}");
        let data: u64 = files.iter().map(|f| std::fs::metadata(f).unwrap().len() - 44).sum();
        assert!((1_048_576 - 200..1_048_576 + 40_000).contains(&data), "{data} bytes of sound in the three files");
        assert_eq!(sh.events.lock().unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_split_by_time_comes_at_its_time_also_when_the_recorder_changed_files_on_the_way() {
        let dir = test_home().join("dividir-com-troca");
        let _ = std::fs::remove_dir_all(&dir);
        // the recorder changes files by itself before 400 kB (2 s of 16-bit stereo); the person asked for a part every 3 s
        ROLL_AT_TEST.lock().unwrap().push((dir.to_string_lossy().to_string(), 400_000));
        let mut s = tone_into_recorders(1, "WAV", &dir);
        for b in s.blocks.iter_mut() { if b.kind == "recorder" { b.p.set("split_on", 1.0); b.p.set("split_size", 3.0); b.p.set_text("split_unit", "time*1"); } }
        let eng = Engine::start(s.blocks.clone(), &s.name);
        std::thread::sleep(Duration::from_millis(4200));
        drop(eng);
        // the file the recorder closed by itself (the biggest, a little under 400 kB) and the one after it, up to the
        // split, hold 3 s between them: 576,000 bytes and two headers. (With the time of the file alone, no file ever
        // got to 3 s and the split never came: two files of almost 400 kB, and the rest.)
        let mut sizes: Vec<u64> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.metadata().unwrap().len()).collect();
        sizes.sort();
        assert_eq!(sizes.len(), 3, "{sizes:?}");
        assert!(sizes[..2].iter().any(|next| (sizes[2] + next).abs_diff(576_088) <= 3_840), "{sizes:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_capture_that_is_gone_is_said_on_its_recorders_while_it_lasts_and_losses_are_not_counted_while_paused() {
        let dir = test_home().join("captura-sumiu");
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = crate::model::Session::new("S");
        let (device, tone) = (s.add_block("device_input", 1.0, 1.0), s.add_block("test_tone", 1.0, 3.0));
        let (ra, rt) = (test_recorder(&mut s, &dir, "a"), test_recorder(&mut s, &dir, "t"));
        s.connect(device, ra);
        s.connect(tone, rt);
        let sh = Arc::new(Shared::default());
        *sh.feeds.lock().unwrap() = capture_sources(&s.blocks);
        let rt_new = || Rt { dsp: Dsp::default(), rs: None, stream: None, stream2: None, device: String::new(), sink: None, started: None, tf_tx: None };
        let (mut ra_rt, mut rt_rt) = (rt_new(), rt_new());
        let (mut tick, block) = (SlowTick::default(), vec![[0.1f32; 2]; CHUNK]);
        let block_of = |id: u64, s: &crate::model::Session| s.blocks.iter().find(|b| b.id == id).unwrap().clone();
        let mut pass = |s: &crate::model::Session, a: &mut Rt, t: &mut Rt| {
            record(&sh, &block_of(ra, s), a, &block, "S", &mut tick);
            record(&sh, &block_of(rt, s), t, &block, "S", &mut tick);
        };
        pass(&s, &mut ra_rt, &mut rt_rt);
        assert!(sh.errors.lock().unwrap().is_empty());
        // the microphone is unplugged: its recorder says so, the other does not; plugged in again: the notice goes away
        let said = tr("The microphone was disconnected").to_string();
        sh.capture_gone.lock().unwrap().insert(device, said.clone());
        pass(&s, &mut ra_rt, &mut rt_rt);
        assert_eq!(sh.errors.lock().unwrap().clone(), HashMap::from([(ra, said.clone())]));
        assert_eq!(sh.rec.lock().unwrap().get(&ra).unwrap().state, "recording", "it goes on recording, in silence");
        sh.capture_gone.lock().unwrap().clear();
        pass(&s, &mut ra_rt, &mut rt_rt);
        assert!(sh.errors.lock().unwrap().is_empty(), "{:?}", sh.errors.lock().unwrap());
        // paused: what the device loses and what the engine skips meanwhile is not missing from the file
        for b in s.blocks.iter_mut() { if b.id == ra { b.p.set("pause", 1.0); } }
        pass(&s, &mut ra_rt, &mut rt_rt);
        sh.capture_lost.lock().unwrap().insert(device, 96_000);
        sh.skipped_us.store(3_000_000, Ordering::Relaxed);
        pass(&s, &mut ra_rt, &mut rt_rt);
        for b in s.blocks.iter_mut() { if b.id == ra { b.p.set("pause", 0.0); } }
        pass(&s, &mut ra_rt, &mut rt_rt);
        let notes = sh.errors.lock().unwrap().clone();
        assert!(notes.get(&ra).is_none(), "{notes:?}");
        // (the recorder of the tone was recording all along: the time skipped is missing from its file)
        assert!(notes.get(&rt).is_some_and(|n| n.contains("3.0")), "{notes:?}");
        // and what is lost after the pause is counted
        *sh.capture_lost.lock().unwrap().get_mut(&device).unwrap() += 48_000;
        pass(&s, &mut ra_rt, &mut rt_rt);
        assert_eq!(sh.errors.lock().unwrap().get(&ra), Some(&trf("The sound source could not keep up: {secs} s of sound were lost", &[("secs", "1.0".to_string())])));
        // a loss too short for tenths of a second is not rounded up to 0.1 s
        assert!(loss_note(None, 0, 0, 240).unwrap().contains("0.01") && loss_note(None, 0, 0, 4_800).unwrap().contains("0.1"));
        drop((ra_rt, rt_rt));
        for h in std::mem::take(&mut *sh.closing.lock().unwrap()) { h.join().unwrap(); }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_recording_is_whole_when_the_engine_ends() {
        // the engine with a tone into a recorder: the file is finished by its writer before the engine is gone
        let dir = test_home().join("writer");
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = crate::model::Session::new("Writer");
        let (a, r) = (s.add_block("test_tone", 2.0, 2.0), s.add_block("recorder", 8.0, 2.0));
        s.connect(a, r);
        for b in s.blocks.iter_mut() { if b.id == r { b.p.set_text("folder", &dir.to_string_lossy()); b.p.set_text("file_name", "inteiro"); b.p.set_text("format", "WAV"); } }
        let eng = Engine::start(s.blocks.clone(), &s.name);
        std::thread::sleep(Duration::from_millis(600));
        let sh = eng.shared.clone();
        drop(eng);
        let reader = hound::WavReader::open(dir.join("inteiro.wav")).expect("the file is there and whole");
        let frames = reader.duration();
        assert!((24_000..=33_600).contains(&frames), "{frames} frames in 0.6 s");
        assert_eq!(sh.unwritten.load(Ordering::Relaxed), 0);
        assert_eq!(sh.events.lock().unwrap().len(), 1, "the file was reported as finished");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn program_sound_and_input_are_mixed_or_split_between_channels() {
        let app = vec![[0.5f32, 0.3]; 4];
        let input = vec![[0.1f32, 0.1]; 4];
        let mixed = super::combine_app_input(&app, &input, false);
        assert!((mixed[0][0] - 0.6).abs() < 1e-6 && (mixed[0][1] - 0.4).abs() < 1e-6);
        let split = super::combine_app_input(&app, &input, true);
        assert!((split[0][0] - 0.1).abs() < 1e-6, "the input is on the left");
        assert!((split[0][1] - 0.4).abs() < 1e-6, "the program is on the right");
    }

    use super::*;
    use std::io::{BufRead, BufReader};

    /// A tiny stand-in for a Shoutcast server: checks the login, the headers and that audio arrives.
    #[test]
    fn shoutcast_login_headers_and_audio_reach_the_server() {
        if !ffmpeg_available() { return; }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server_port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut pw = String::new();
            r.read_line(&mut pw).unwrap();
            s.write_all(b"OK2\r\nicy-caps:11\r\n\r\n").unwrap();
            let mut headers = vec![];
            loop { let mut l = String::new(); r.read_line(&mut l).unwrap(); if l.trim().is_empty() { break; } headers.push(l.trim().to_string()); }
            let mut bytes = 0usize;
            let mut buf = [0u8; 4096];
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(2) {
                match std::io::Read::read(&mut r, &mut buf) { Ok(0) | Err(_) => break, Ok(n) => bytes += n }
            }
            (pw.trim().to_string(), headers, bytes)
        });
        let mut p = crate::model::default_params("radio_stream");
        p.set_text("server", "Shoutcast 2"); p.set_text("host", "127.0.0.1"); p.set("port", (server_port - 1) as f64);
        p.set_text("password", "secret"); p.set_text("stream_id", "3"); p.set_text("name", "My Radio"); p.set_text("genre", "Jazz");
        let (args, cast) = shoutcast_job(&p).unwrap();
        assert_eq!(cast.port, server_port);
        let sink = Sink::ffmpeg_to(args, Some(cast));
        let tone: Vec<Frame> = (0..480).map(|i| { let s = (i as f32 * 0.058).sin() * 0.3; [s, s] }).collect();
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(3500) { sink.send(&tone); std::thread::sleep(Duration::from_millis(10)); }
        drop(sink);
        let (pw, headers, bytes) = server.join().unwrap();
        assert_eq!(pw, "secret:#3");
        assert!(headers.contains(&"icy-name:My Radio".to_string()), "{headers:?}");
        assert!(headers.contains(&"icy-genre:Jazz".to_string()));
        assert!(headers.contains(&"content-type:audio/mpeg".to_string()));
        assert!(bytes > 2000, "only {bytes} bytes of audio arrived");
    }

    #[test]
    fn shoutcast_needs_an_address_and_a_wrong_login_is_reported() {
        let p = crate::model::default_params("radio_stream");
        assert!(shoutcast_job(&p).is_err());
        assert!(broadcast_args(&p).is_err());
        let mut p = p;
        p.set_text("host", "radio.example.com"); p.set_text("password", "pw");
        let (_, c) = shoutcast_job(&p).unwrap();
        assert_eq!(c.password, "pw");
        assert_eq!(c.port, 8001);
    }

    #[test]
    fn default_folders_live_under_home_and_carry_our_name() {
        let rec = default_recordings_dir();
        assert!(rec.ends_with("/Kalango Audio"), "{rec}");
        assert!(!expand_home(&rec).to_string_lossy().contains('~'));
        assert!(default_transcripts_dir().ends_with("/Kalango Audio"));
        assert!(!documents_dir().is_empty());
    }

    #[test]
    fn live_stream_quality_levels_grow() {
        let (a, b, c) = (rtmp_quality(0), rtmp_quality(1), rtmp_quality(2));
        assert_eq!((a.0, b.0, c.0), (1000, 3000, 6000));
        assert!(a.1 <= b.1 && b.1 <= c.1);
    }
}
