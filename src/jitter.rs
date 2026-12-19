//! The engine's time and the sound it captures: one rule for both.
//!
//! The engine takes one block (CHUNK frames, 10 ms) per pass, on the system's clock. What it captures arrives on another
//! schedule: a program's sound comes from pw-record in bursts (one graph cycle at a time: 1024 frames every 21 ms is
//! common), a device's from ALSA a period at a time, and both follow the sound card's clock, which is not the system's
//! (10 to 100 parts per million apart is ordinary: 36 to 360 ms in an hour).
//!
//! - `Pacer` is the engine's clock. A pass that comes late is made up for at once, block after block, as long as the
//!   engine is no more than CATCH_UP_US behind: nothing is lost. Past that the engine skips the time it cannot recover,
//!   in whole blocks, and says how much.
//! - `Jitter` is the buffer in front of each captured stream. It never throws sound away by itself: only what the engine
//!   says it skipped (`skip`). It holds the largest burst seen plus a margin before giving sound, so a block that comes
//!   due before the next burst is not completed with silence; and it keeps that level over hours by resampling: a rate
//!   change of at most MAX_RATE (0.05 %, under a cent of pitch), driven by the smoothed level of the queue, never a cut.
//!   While the two clocks agree it does not touch the samples at all.
use crate::audio::CHUNK;
use crate::dsp::Frame;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// What the capture did, counted since the process started: for the self-test and for whoever looks for a gap or a cut
/// in a recording.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CaptureStats {
    /// blocks the engine took from a stream that was giving sound
    pub blocks: u64,
    /// times a stream that was giving sound ran dry (the program stopped, or its sound came later than the buffer covers),
    /// and the frames of silence that completed those blocks
    pub dry: u64,
    pub padded: u64,
    /// the frames waiting in the stream's queue, summed over those blocks (the delay the buffer adds: depth / blocks)
    pub depth: u64,
    /// frames thrown away because the engine skipped that time (it says so itself: see the engine's count)
    pub skipped: u64,
    /// frames thrown away because a queue was full (the engine took nothing for longer than QUEUE_FRAMES)
    pub overflow: u64,
    /// blocks that went through the resampler, and the largest rate change used, in parts per million
    pub tuned: u64,
    pub most_ppm: u64,
}

static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
fn count(i: usize, n: u64) { STATS[i].fetch_add(n, Ordering::Relaxed); }

pub fn capture_stats() -> CaptureStats {
    let v = |i: usize| STATS[i].load(Ordering::Relaxed);
    CaptureStats { blocks: v(0), dry: v(1), padded: v(2), depth: v(3), skipped: v(4), overflow: v(5), tuned: v(6), most_ppm: v(7) }
}

/// A queue of captured sound holds at most this (3 s): more than the engine ever leaves waiting (it skips past
/// CATCH_UP_US). What does not fit is counted (`overflow`).
pub const QUEUE_FRAMES: usize = 144_000;

/// Puts captured frames in a stream's queue, for the thread that reads them. Returns how many frames did not fit (the
/// oldest ones, thrown away): sound that is lost, and that the person is told about.
pub fn push(q: &mut VecDeque<Frame>, frames: impl Iterator<Item = Frame>) -> u64 {
    q.extend(frames);
    if q.len() <= QUEUE_FRAMES { return 0; }
    let over = q.len() - QUEUE_FRAMES;
    count(5, over as u64);
    q.drain(..over);
    over as u64
}

// ---------------- the engine's clock ----------------

/// How far behind the engine may be and still make up for it, block after block (1 s).
pub const CATCH_UP_US: u64 = 1_000_000;
const BLOCK_US: u64 = CHUNK as u64 * 1_000_000 / 48_000;

/// What the engine does after a pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pace {
    /// on time: sleep this many microseconds
    Wait(u64),
    /// behind, and within reach: do the next pass at once
    Late,
    /// too far behind: this many blocks of time are skipped (the engine tells every capture, and the person)
    Skip(u64),
}

/// The engine's clock: when each pass is due, in microseconds of a clock that only goes forward.
pub struct Pacer {
    next: u64,
}

impl Pacer {
    pub fn new(now: u64) -> Pacer { Pacer { next: now } }

    /// The pass that was due is done, and it is `now`.
    pub fn after_pass(&mut self, now: u64) -> Pace {
        self.next += BLOCK_US;
        if self.next > now {
            Pace::Wait(self.next - now)
        } else if now - self.next > CATCH_UP_US {
            let blocks = (now - self.next) / BLOCK_US;
            self.next += blocks * BLOCK_US;
            Pace::Skip(blocks)
        } else {
            Pace::Late
        }
    }

    /// How late the pass about to start is.
    pub fn late(&self, now: u64) -> u64 { now.saturating_sub(self.next) }
}

// ---------------- the buffer ----------------

/// The margin kept under the largest burst: how late a burst may come without a gap (20 ms).
pub const PREBUFFER: usize = 2 * CHUNK;
/// The most the buffer waits for before giving sound, whatever the bursts were (400 ms: bursts of 8192 frames fit).
/// This is not a ceiling of the delay: when the sound starts again after a silence, the delay is what waits in the queue
/// then, which may be up to the whole queue (QUEUE_FRAMES, 3 s) when a source held its sound and gave it all at once.
/// From there it comes down slowly (`steer`), with no sound thrown away.
pub const MAX_PREBUFFER: usize = 40 * CHUNK;
/// The largest rate change the resampler makes to follow a clock: 500 parts per million.
pub const MAX_RATE: f64 = 500e-6;
/// The rate used to bring down a delay left by a burst (more than FAR above the level to keep): 1500 parts per million,
/// 1.5 ms less delay each second, a pitch 2.6 cents higher meanwhile. Nothing is cut: no jump is heard.
pub const CATCH_RATE: f64 = 1500e-6;
const FAR: f64 = 960.0;
/// Each window the largest burst remembered loses one part in this many, down to the largest burst of that window: a
/// burst that does not come again is forgotten (half of it in a minute and a half), and the delay kept for it goes.
const FORGET: usize = 128;
/// The level may sit this far from the one being kept before the resampler does anything (5 ms: bursts that come a
/// little late move the lowest level about that much).
const DEAD: f64 = 240.0;
/// Frames of level error, past DEAD, that ask for the whole MAX_RATE (10 ms).
const FULL: f64 = 480.0;
/// The rate used to bring the reading position back onto a whole frame, so the samples go untouched again.
const SETTLE: f64 = 50e-6;
/// Pulls per look at the level (1 s), and how much each look moves the smoothed level.
const WINDOW: u32 = 100;
const SMOOTH: f64 = 0.2;
/// Two pulls this close are the engine on time: what arrived between them is a burst, not the engine having stopped.
const ON_TIME_US: u64 = 15_000;
/// The resampler reads this many frames on each side of the position (a windowed sinc of 16 points).
const HALF: usize = 8;
const PHASES: usize = 512;

/// The interpolation's weights for each of PHASES + 1 positions between two frames: a sinc under a Blackman window.
fn taps() -> &'static Vec<[f32; 2 * HALF]> {
    static T: OnceLock<Vec<[f32; 2 * HALF]>> = OnceLock::new();
    T.get_or_init(|| {
        (0..=PHASES)
            .map(|p| {
                let f = p as f64 / PHASES as f64;
                let mut t = [0f64; 2 * HALF];
                for (i, w) in t.iter_mut().enumerate() {
                    // point i is the frame at offset i - (HALF - 1) from the one just before the position
                    let x = (i as f64 - (HALF as f64 - 1.0)) - f;
                    let sinc = if x.abs() < 1e-12 { 1.0 } else { (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x) };
                    let a = std::f64::consts::PI * x / HALF as f64;
                    *w = if x.abs() >= HALF as f64 { 0.0 } else { sinc * (0.42 + 0.5 * a.cos() + 0.08 * (2.0 * a).cos()) };
                }
                // (on a whole frame the weights are exactly that frame)
                if p == 0 || p == PHASES { t = [0.0; 2 * HALF]; t[if p == 0 { HALF - 1 } else { HALF }] = 1.0; }
                let sum: f64 = t.iter().sum();
                let mut out = [0f32; 2 * HALF];
                for (o, w) in out.iter_mut().zip(t) { *o = (w / sum) as f32; }
                out
            })
            .collect()
    })
}

/// The buffer in front of one captured stream (see the module's text).
pub struct Jitter {
    primed: bool,
    /// the queue's length after the last pull, when that was, and the most it grew between two pulls on time
    seen: usize,
    last_us: u64,
    burst: usize,
    /// the most it grew between two pulls on time in the current window
    recent: usize,
    /// the lowest level after a pull in the current window of WINDOW pulls, and how many of them went
    low: usize,
    pulls: u32,
    /// the level kept (the first window's lowest, once the sound started) and the smoothed lowest level since
    want: Option<f64>,
    level: f64,
    /// the rate in use (frames read per frame given, minus one) and its last direction
    rate: f64,
    toward: f64,
    /// where the reading is between the queue's first frame and the next (0 = on the first frame: nothing to compute)
    frac: f64,
    /// the frames just read, for the interpolation (the newest last)
    past: [Frame; HALF - 1],
}

impl Default for Jitter {
    fn default() -> Jitter {
        Jitter { primed: false, seen: 0, last_us: 0, burst: 0, recent: 0, low: usize::MAX, pulls: 0, want: None, level: 0.0, rate: 0.0, toward: 1.0, frac: 0.0, past: [[0.0; 2]; HALF - 1] }
    }
}

impl Jitter {
    /// How many frames have to be waiting, beyond the block asked for, before sound starts (or starts again).
    pub fn target(&self) -> usize { (self.burst + PREBUFFER).min(MAX_PREBUFFER) }

    /// The rate in use, in parts per million (0 while the samples go untouched).
    #[cfg(test)]
    pub fn ppm(&self) -> f64 { self.rate * 1e6 }

    /// Adds the next block of the queue to `out`, or nothing while the buffer fills; `now_us` is the engine's clock.
    /// Returns the frames given.
    pub fn pull(&mut self, q: &mut VecDeque<Frame>, out: &mut [Frame], now_us: u64) -> usize {
        let n = out.len();
        if q.len() > self.seen && now_us.saturating_sub(self.last_us) <= ON_TIME_US {
            let grew = (q.len() - self.seen).min(MAX_PREBUFFER);
            (self.burst, self.recent) = (self.burst.max(grew), self.recent.max(grew));
        }
        self.last_us = now_us;
        if !self.primed {
            if q.len() < self.target() + n + HALF + 1 {
                self.seen = q.len();
                return 0;
            }
            self.primed = true;
            (self.low, self.pulls, self.want, self.rate, self.frac) = (usize::MAX, 0, None, 0.0, 0.0);
        }
        count(0, 1);
        count(3, q.len() as u64);
        // the block at the rate in use, and the interpolation's reach past it
        let need = (n as f64 * (1.0 + self.rate.abs().max(SETTLE)) + self.frac).ceil() as usize + HALF + 1;
        let given = if q.len() < need {
            // dry: the program stopped or paused, or its sound is late: from here the two look the same, so the silence
            // that follows is never called a loss. What is left goes out as it is, and the buffer fills again before
            // more sound
            // (from the whole frame nearest to where the reading was)
            if self.frac >= 0.5 { q.pop_front(); }
            let give = q.len().min(n);
            for (o, f) in out.iter_mut().zip(q.drain(..give)) { o[0] += f[0]; o[1] += f[1]; }
            count(1, 1);
            count(2, (n - give) as u64);
            (self.primed, self.frac, self.rate) = (false, 0.0, 0.0);
            give
        } else {
            self.read(q, out);
            n
        };
        self.low = self.low.min(q.len());
        self.pulls += 1;
        if self.primed && self.pulls >= WINDOW { self.steer(); }
        self.seen = q.len();
        given
    }

    /// One block out of the queue: untouched while the reading is on a whole frame and no rate change is asked, through
    /// the interpolation otherwise.
    fn read(&mut self, q: &mut VecDeque<Frame>, out: &mut [Frame]) {
        if self.rate == 0.0 && self.frac == 0.0 {
            let n = out.len();
            for (o, f) in out.iter_mut().zip(q.iter()) { o[0] += f[0]; o[1] += f[1]; }
            for (p, f) in self.past.iter_mut().zip(q.range(n - (HALF - 1)..n)) { *p = *f; }
            q.drain(..n);
            return;
        }
        count(6, 1);
        let table = taps();
        for o in out.iter_mut() {
            if self.frac == 0.0 && self.rate == 0.0 {
                // (the reading came back onto a whole frame in the middle of the block)
                let f = q[0];
                o[0] += f[0];
                o[1] += f[1];
            } else {
                let at = self.frac * PHASES as f64;
                let (p, blend) = ((at as usize).min(PHASES - 1), (at - at.floor()) as f32);
                let (a, b) = (&table[p], &table[p + 1]);
                let mut y = [0f32; 2];
                for i in 0..2 * HALF {
                    let w = a[i] + (b[i] - a[i]) * blend;
                    let f = if i < HALF - 1 { self.past[i] } else { q[i - (HALF - 1)] };
                    y[0] += f[0] * w;
                    y[1] += f[1] * w;
                }
                o[0] += y[0];
                o[1] += y[1];
            }
            // on to the next frame given: one frame read, more or less the rate
            let step = if self.rate != 0.0 { self.rate } else if self.frac != 0.0 { SETTLE * self.toward } else { 0.0 };
            let mut pos = self.frac + 1.0 + step;
            // (no rate change asked any more: the reading stops on the whole frame it reaches)
            if self.rate == 0.0 && (pos - pos.round()).abs() <= SETTLE { pos = pos.round(); }
            let whole = pos.floor();
            self.frac = pos - whole;
            for _ in 0..whole as usize {
                if let Some(f) = q.pop_front() {
                    self.past.rotate_left(1);
                    self.past[HALF - 2] = f;
                }
            }
        }
    }

    /// Once a window: the lowest level of the window against the level being kept, and the rate that brings it back.
    fn steer(&mut self) {
        let low = self.low as f64;
        (self.low, self.pulls) = (usize::MAX, 0);
        // a burst that does not come again is forgotten slowly
        self.burst = self.recent.max(self.burst - self.burst.div_ceil(FORGET));
        self.recent = 0;
        // the level kept is the one the sound settled at, but never more than the bursts seen need (two of the largest,
        // the margin and a block). After a source held its sound and gave it all at once, much more than that waits:
        // the level kept comes down with the memory of the burst, and the resampler follows it
        let ceiling = (2 * self.burst + PREBUFFER + CHUNK) as f64;
        let Some(want) = self.want else {
            (self.want, self.level) = (Some(low.min(ceiling)), low);
            return;
        };
        let want = want.min(ceiling);
        self.want = Some(want);
        self.level += (low - self.level) * SMOOTH;
        let err = self.level - want;
        let over = if err > DEAD { err - DEAD } else if err < -DEAD { err + DEAD } else { 0.0 };
        // (more waiting than wanted: read a little faster; less: a little slower; far more: faster still)
        self.rate = if over > FAR { CATCH_RATE } else { (over / FULL * MAX_RATE).clamp(-MAX_RATE, MAX_RATE) };
        if self.rate != 0.0 {
            self.toward = self.rate.signum();
            STATS[7].fetch_max((self.rate.abs() * 1e6).round() as u64, Ordering::Relaxed);
        }
    }

    /// The engine skipped this many frames of time: the same sound is thrown away, and nothing else ever is.
    pub fn skip(&mut self, q: &mut VecDeque<Frame>, frames: usize) {
        let drop = frames.min(q.len());
        q.drain(..drop);
        count(4, drop as u64);
        self.seen = q.len();
    }

    /// A stream that ended: what is left goes out now, there is no more sound to wait for.
    pub fn drain(&mut self, q: &mut VecDeque<Frame>, out: &mut [Frame]) -> usize {
        let give = q.len().min(out.len());
        for (o, f) in out.iter_mut().zip(q.drain(..give)) { o[0] += f[0]; o[1] += f[1]; }
        (self.primed, self.seen, self.frac, self.rate) = (false, q.len(), 0.0, 0.0);
        give
    }
}
