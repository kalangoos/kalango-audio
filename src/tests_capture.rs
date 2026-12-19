//! The capture simulated: the real Stream, Jitter and Pacer, a clock that the test moves, and a program whose sound is a
//! tone (sine on the left, cosine on the right), so every frame taken says where in the sound it is: a gap shows in the
//! level, and a cut, a repeat or a jump shows in the phase, to a fraction of a frame.
use super::*;
use crate::jitter::{Pace, Pacer, MAX_PREBUFFER, MAX_RATE, PREBUFFER};

/// A program stream fed by hand: no pw-record, no thread.
fn fed_stream() -> (Stream, Queue) {
    let q: Queue = Arc::new(Mutex::new(VecDeque::new()));
    let reader = fed_reader(&q);
    let readers: Readers = Arc::new(Mutex::new(vec![("1".into(), reader, Jitter::default())]));
    let stream = Stream { queue: Arc::new(Mutex::new(VecDeque::new())), stop: Arc::new(AtomicBool::new(false)), error: Arc::new(Mutex::new(None)), handle: None, readers: Some(readers), jitter: Mutex::new(Jitter::default()), lost: Default::default(), gone: Default::default() };
    (stream, q)
}

fn fed_reader(q: &Queue) -> Reader {
    Reader { queue: q.clone(), pid: Arc::new(std::sync::atomic::AtomicI32::new(0)), alive: Arc::new(AtomicBool::new(true)), quit: Arc::new(AtomicBool::new(false)), handle: None, born: std::time::Instant::now(), died: Default::default(), noted: false }
}

/// A device being captured, fed by hand: no ALSA, no thread.
fn fed_device() -> (Stream, Queue) {
    let q: Queue = Arc::new(Mutex::new(VecDeque::new()));
    (Stream { queue: q.clone(), stop: Arc::new(AtomicBool::new(false)), error: Arc::new(Mutex::new(None)), handle: None, readers: None, jitter: Mutex::new(Jitter::default()), lost: Default::default(), gone: Default::default() }, q)
}

/// The tone: this much phase per frame (440 Hz).
const STEP: f64 = 2.0 * std::f64::consts::PI * 440.0 / 48_000.0;

#[derive(Default)]
struct Plan {
    /// frames the program gives at a time, and how late each burst may come (microseconds, drawn by a fixed sequence)
    burst: usize,
    late: u64,
    /// the sound card's clock against the system's, in parts per million (positive: the program gives more than 48000
    /// frames per second of the engine's clock)
    ppm: f64,
    secs: u64,
    /// passes of the engine that take long: (when, for how long), in microseconds
    stalls: Vec<(u64, u64)>,
    /// the program gives nothing from a moment for a while (microseconds)
    pause: Option<(u64, u64)>,
    /// a device (one Jitter in front of the ALSA queue) instead of a program stream
    device: bool,
    /// the program holds its sound from a moment for a while, and gives it all at once then (microseconds)
    held: Option<(u64, u64)>,
}

#[derive(Debug, Default)]
struct Seen {
    /// frames the program gave, frames of sound the engine took (measured by the phase that went by), frames left waiting
    produced: u64,
    consumed: f64,
    waiting: usize,
    /// frames taken before the sound started
    start: u64,
    /// frames of silence after the sound started, in how many stretches
    silent: u64,
    gaps: u32,
    /// frames where the phase did not go on as it should (a cut, a repeat), and the largest step, in frames of sound
    jumps: u32,
    worst: f64,
    /// blocks of time the engine skipped
    skipped: u64,
    /// the most and the least frames waiting after a take, once the sound started, and the largest rate used (ppm)
    most: usize,
    least: usize,
    ppm: f64,
    /// every frame taken was the program's own sample, bit for bit
    untouched: bool,
}

fn simulate(plan: Plan) -> Seen {
    let (stream, q) = if plan.device { fed_device() } else { fed_stream() };
    let mut seen = Seen { least: usize::MAX, untouched: true, ..Default::default() };
    // the program: a burst every `period` of the engine's clock
    let period = plan.burst as f64 * 1e6 / (48_000.0 * (1.0 + plan.ppm * 1e-6));
    let (mut bursts, mut seed, mut owed) = (0u64, 12345u64, 0u64);
    let mut due = 0u64;
    let (mut pacer, mut now) = (Pacer::new(0), 0u64);
    let mut stalls = plan.stalls.clone();
    let (mut last_phase, mut in_sound, mut was_silent): (Option<f64>, bool, bool) = (None, false, false);
    let mut block = vec![[0f32; 2]; CHUNK];
    while now < plan.secs * 1_000_000 {
        // what the program gave up to now reaches the queue
        let mut deliver = |now: u64, seen: &mut Seen| {
            while due <= now {
                let at = (bursts as f64 * period) as u64;
                if plan.held.is_some_and(|(from, len)| at >= from && at < from + len) {
                    owed += plan.burst as u64;
                } else if !plan.pause.is_some_and(|(from, len)| at >= from && at < from + len) {
                    let (first, frames) = (seen.produced, plan.burst as u64 + std::mem::take(&mut owed));
                    jitter::push(&mut q.lock().unwrap(), (0..frames).map(|i| { let ph = STEP * (first + i) as f64; [ph.sin() as f32, ph.cos() as f32] }));
                    seen.produced += frames;
                }
                bursts += 1;
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                due = (bursts as f64 * period) as u64 + if plan.late == 0 { 0 } else { (seed >> 33) % plan.late };
            }
        };
        deliver(now, &mut seen);
        stream.take(&mut block, now);
        for f in &block {
            let level = (f[0] as f64).hypot(f[1] as f64);
            if level < 0.5 {
                if in_sound { seen.silent += 1; if !was_silent { seen.gaps += 1; } was_silent = true; } else { seen.start += 1; }
                continue;
            }
            let phase = (f[0] as f64).atan2(f[1] as f64);
            if let Some(last) = last_phase {
                let mut d = phase - last;
                while d < -std::f64::consts::PI { d += 2.0 * std::f64::consts::PI; }
                while d >= std::f64::consts::PI { d -= 2.0 * std::f64::consts::PI; }
                seen.consumed += d / STEP;
                // (the phase goes on by one frame of sound, give or take the resampler's 0.05 % and the rounding)
                let off = d / STEP - 1.0;
                if off.abs() > 0.002 && !was_silent { seen.jumps += 1; seen.worst = if off.abs() > seen.worst.abs() { off } else { seen.worst }; }
                if d != 0.0 && (level - 1.0).abs() > 1e-6 { seen.untouched = false; }
            } else { seen.consumed += 1.0; }
            (last_phase, in_sound, was_silent) = (Some(phase), true, false);
        }
        if in_sound && !was_silent {
            let waiting = q.lock().unwrap().len();
            (seen.most, seen.least) = (seen.most.max(waiting), seen.least.min(waiting));
        }
        let ppm = match &stream.readers { Some(r) => r.lock().unwrap()[0].2.ppm(), None => stream.jitter.lock().unwrap().ppm() };
        if ppm != 0.0 { seen.untouched = false; }
        seen.ppm = if ppm.abs() > seen.ppm.abs() { ppm } else { seen.ppm };
        // the pass is done; one that was due to take long takes long
        // (the program went on giving sound meanwhile: the reader's thread does not wait for the engine)
        if let Some(i) = stalls.iter().position(|(at, _)| *at <= now) { now += stalls.remove(i).1; deliver(now, &mut seen); }
        match pacer.after_pass(now) {
            Pace::Wait(d) => now += d,
            Pace::Late => {}
            Pace::Skip(blocks) => { stream.skip(blocks as usize * CHUNK); seen.skipped += blocks; }
        }
    }
    seen.waiting = q.lock().unwrap().len();
    seen
}

/// Nothing missing and nothing extra: every frame the program gave was taken or is still waiting (the phase that went by
/// says how many were taken), give or take the frames the interpolation holds.
fn whole(seen: &Seen, what: &str) {
    let missing = seen.produced as f64 - seen.consumed - seen.waiting as f64 - (seen.skipped * CHUNK as u64) as f64;
    assert!(missing.abs() <= 12.0, "{what}: {missing:.1} frames unaccounted for ({seen:?})");
}

fn clean(seen: &Seen, what: &str) {
    assert_eq!((seen.gaps, seen.silent, seen.jumps), (0, 0, 0), "{what}: a gap or a jump (the largest {:.3} frames): {seen:?}", seen.worst);
    assert!(seen.least > 0, "{what}: the buffer emptied ({seen:?})");
    whole(seen, what);
}

#[test]
fn sound_that_arrives_in_bursts_is_taken_without_gaps_or_cuts() {
    // the graph cycles of 256, 1024, 2048 and 8192 frames, on time and up to 15 ms late
    for (burst, late) in [(256, 0), (256, 15_000), (1024, 0), (1024, 15_000), (2048, 15_000), (8192, 0), (8192, 15_000), (480, 0)] {
        let what = format!("bursts of {burst}, up to {late} us late");
        let seen = simulate(Plan { burst, late, secs: 120, ..Default::default() });
        clean(&seen, &what);
        // the delay is bounded: what waits is never more than the margin, two bursts and the block being taken
        assert!(seen.start as usize <= (burst + PREBUFFER).min(MAX_PREBUFFER) + 2 * burst + 2 * CHUNK, "{what}: the sound started {} frames late", seen.start);
        assert!(seen.most <= (burst + PREBUFFER).min(MAX_PREBUFFER) + 2 * burst + CHUNK, "{what}: {} frames waiting", seen.most);
        if late == 0 && burst <= 2048 { assert!(seen.untouched, "{what}: with the clocks agreeing the samples are not touched ({seen:?})"); }
    }
}

/// The two clocks apart for a whole recording: no gap, no cut, the delay where it was, and the length right.
fn drift(ppm: f64, secs: u64) {
    let what = format!("{ppm} ppm for {secs} s");
    let seen = simulate(Plan { burst: 1024, late: 5_000, ppm, secs, ..Default::default() });
    clean(&seen, &what);
    assert!(seen.ppm.abs() <= MAX_RATE * 1e6 + 1e-9, "{what}: a rate change of {} ppm", seen.ppm);
    // without a correction the queue would have moved by this many frames; it stayed within 20 ms of where it started
    let apart = (ppm.abs() * 1e-6 * secs as f64 * 48_000.0) as usize;
    assert!(seen.most - seen.least <= 1024 + PREBUFFER + 960, "{what}: the waiting went from {} to {} frames (the clocks moved {apart} apart)", seen.least, seen.most);
    // the length is right: the sound taken is the sound given in that time, not the engine's count of frames
    let given = secs as f64 * 48_000.0 * (1.0 + ppm * 1e-6);
    assert!((seen.consumed + seen.start as f64 * (1.0 + ppm * 1e-6) - given).abs() <= 1024.0 + PREBUFFER as f64 + 960.0, "{what}: took {:.0} frames of sound of {given:.0} given", seen.consumed);
}

#[test]
fn clocks_that_differ_are_followed_for_ten_minutes() {
    for ppm in [-100.0, -50.0, -10.0, 10.0, 50.0, 100.0, 400.0, -400.0] { drift(ppm, 600); }
}

/// The whole hour, at every rate asked for: minutes in a debug build, so it runs in release (`cargo test --release`).
#[test]
#[cfg_attr(debug_assertions, ignore = "an hour of sound per rate: run with --release")]
fn clocks_that_differ_are_followed_for_an_hour() {
    for ppm in [-100.0, -50.0, -10.0, 10.0, 50.0, 100.0] { drift(ppm, 3600); }
}

#[test]
fn clocks_further_apart_than_the_resampler_goes_give_gaps_that_are_counted_not_cuts() {
    // 2000 ppm slow: four times what the resampler follows. The buffer runs dry now and then (silence, counted), and
    // nothing is ever thrown away
    let seen = simulate(Plan { burst: 1024, ppm: -2000.0, secs: 300, ..Default::default() });
    assert!(seen.gaps > 0 && seen.jumps <= seen.gaps && seen.worst.abs() <= 0.5, "{seen:?}");
    whole(&seen, "2000 ppm slow");
}

#[test]
fn an_engine_that_comes_late_makes_up_for_it_and_loses_nothing() {
    // one pass that takes 50, 150, 190, 250 and 900 ms: all within what the engine recovers
    for stall in [50_000u64, 150_000, 190_000, 250_000, 900_000] {
        for burst in [256usize, 1024, 2048] {
            let what = format!("a pass of {} ms, bursts of {burst}", stall / 1000);
            let seen = simulate(Plan { burst, late: 5_000, secs: 30, stalls: vec![(10_000_000, stall), (20_000_000, stall)], ..Default::default() });
            assert_eq!(seen.skipped, 0, "{what}: the engine skipped time");
            clean(&seen, &what);
            assert!(seen.most <= (burst + PREBUFFER) + 2 * burst + CHUNK + (stall as usize * 48 / 1000) + burst, "{what}: {} frames waiting", seen.most);
        }
    }
    // (the longest pass above, 900 ms, is under what the engine makes up for: jitter::CATCH_UP_US)
}

#[test]
fn an_engine_too_far_behind_skips_whole_blocks_and_the_capture_drops_exactly_those() {
    let seen = simulate(Plan { burst: 1024, late: 5_000, secs: 30, stalls: vec![(10_000_000, 1_500_000)], ..Default::default() });
    // 1.5 s behind: 149 blocks of time are skipped (the pass that was due is the 150th), and that sound, no more
    assert_eq!(seen.skipped, 149, "{seen:?}");
    assert_eq!((seen.gaps, seen.jumps), (0, 1), "one cut, where the engine skipped: {seen:?}");
    // (across the cut the phase only says where the sound is within one period of the tone: 109 frames)
    let missing = seen.produced as f64 - seen.consumed - seen.waiting as f64 - (seen.skipped * CHUNK as u64) as f64;
    assert!(missing.abs() <= 12.0 + 109.1 / 2.0, "{missing:.1} frames unaccounted for ({seen:?})");
    // and the sound is as late after it as before
    assert!(seen.most <= 1024 + PREBUFFER + 2 * 1024 + CHUNK + 72_000 + 1024, "{seen:?}");
    assert!(seen.waiting <= 1024 + PREBUFFER + 2 * 1024 + CHUNK, "{} frames waiting at the end", seen.waiting);
}

#[test]
fn a_program_that_stops_gives_silence_for_as_long_as_it_stops_and_loses_nothing() {
    // the program plays for 5 s, stops for 2 s, and plays again
    let seen = simulate(Plan { burst: 1024, late: 5_000, secs: 12, pause: Some((5_000_000, 2_000_000)), ..Default::default() });
    // (where the sound stops the reading goes to the nearest whole frame: at most half a frame, into silence)
    assert!(seen.gaps == 1 && seen.jumps <= 1 && seen.worst.abs() <= 0.5, "{seen:?}");
    assert!((seen.silent as i64 - 96_000).unsigned_abs() as usize <= MAX_PREBUFFER + 2 * 1024, "a stop of 2 s became {} frames of silence", seen.silent);
    whole(&seen, "a stop of 2 s");
}

#[test]
fn the_delay_a_held_burst_leaves_comes_down_slowly_with_nothing_cut() {
    // a program holds 0.3 s, 0.8 s and 2.5 s of sound and gives it all at once: the sound starts again that much late
    for (held_ms, secs, at_most) in [(300u64, 400u64, 3_600usize), (800, 800, 3_600), (2_500, 1_900, 3_600)] {
        let what = format!("{held_ms} ms held");
        let short = simulate(Plan { burst: 480, held: Some((5_000_000, held_ms * 1000)), secs: 12, ..Default::default() });
        assert!(short.waiting as u64 > held_ms * 48 * 8 / 10, "{what}: {} frames waiting right after: the burst did not leave a delay?", short.waiting);
        let seen = simulate(Plan { burst: 480, held: Some((5_000_000, held_ms * 1000)), secs, ..Default::default() });
        // nothing thrown away, no jump in the sound, one silence (while it was held), and the pitch within 0.15 %
        whole(&seen, &what);
        assert_eq!((seen.jumps, seen.gaps), (0, 1), "{what}: {seen:?}");
        assert!(seen.ppm.abs() <= jitter::CATCH_RATE * 1e6 + 1.0, "{what}: {seen:?}");
        // and the delay is back to what a stream of 10 ms blocks needs (under 75 ms)
        assert!(seen.waiting <= at_most, "{what}: {} frames still waiting after {secs} s", seen.waiting);
    }
    // a steady stream is never touched by this: no rate change in ten minutes, whatever its blocks
    for burst in [256, 480, 1024, 2048] {
        let seen = simulate(Plan { burst, secs: 600, ..Default::default() });
        clean(&seen, "steady");
        assert!(seen.untouched, "bursts of {burst}: {seen:?}");
    }
}

#[test]
fn a_device_gets_the_same_buffer_as_a_program() {
    // ALSA gives a period (480 frames) at a time, and a sound card's clock is not the system's
    let seen = simulate(Plan { burst: 480, late: 8_000, ppm: 80.0, secs: 600, device: true, ..Default::default() });
    clean(&seen, "a device 80 ppm fast");
    assert!(seen.most - seen.least <= 480 + PREBUFFER + 960, "{seen:?}");
    let seen = simulate(Plan { burst: 480, late: 8_000, secs: 30, stalls: vec![(10_000_000, 190_000)], device: true, ..Default::default() });
    clean(&seen, "a device and a pass of 190 ms");
}

#[test]
fn a_stream_that_ends_gives_its_last_sound() {
    // less than the buffer waits for: while the stream lives nothing comes out; once it ended, all of it does
    let (stream, q) = fed_stream();
    for i in 0..700 { q.lock().unwrap().push_back([i as f32 + 1.0, 0.0]); }
    let mut block = vec![[0f32; 2]; CHUNK];
    stream.take(&mut block, 0);
    assert!(block.iter().all(|f| f[0] == 0.0), "the buffer is still filling");
    stream.readers.as_ref().unwrap().lock().unwrap()[0].1.alive.store(false, Ordering::SeqCst);
    let mut got = vec![];
    for t in 1..4 { stream.take(&mut block, t * 10_000); got.extend(block.iter().map(|f| f[0]).filter(|v| *v != 0.0)); }
    assert_eq!(got, (1..=700).map(|i| i as f32).collect::<Vec<_>>());
}

#[test]
fn a_program_with_no_sound_yet_is_silence_and_two_streams_are_mixed() {
    let (stream, q) = fed_stream();
    let mut block = vec![[9f32; 2]; CHUNK];
    stream.take(&mut block, 0);
    assert!(block.iter().all(|f| *f == [0.0; 2]), "nothing in the queue: silence, whatever was in the block");
    let q2: Queue = Arc::new(Mutex::new(VecDeque::new()));
    stream.readers.as_ref().unwrap().lock().unwrap().push(("2".into(), fed_reader(&q2), Jitter::default()));
    for _ in 0..MAX_PREBUFFER + 2 * CHUNK { q.lock().unwrap().push_back([0.25, 0.25]); q2.lock().unwrap().push_back([0.5, -0.5]); }
    stream.take(&mut block, 10_000);
    assert!(block.iter().all(|f| *f == [0.75, -0.25]), "the two streams, added: {:?}", block[0]);
}

#[test]
fn a_reader_asked_to_end_before_pw_record_started_still_ends() {
    // the order that used to hang: `stop` finds no pid yet, the thread stores it afterwards and nobody kills the process.
    // Here the thread stands for pw-record: it "starts" late, and ends only when told
    let r = fed_reader(&Arc::new(Mutex::new(VecDeque::new())));
    let (pid, quit, alive) = (r.pid.clone(), r.quit.clone(), r.alive.clone());
    let handle = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        pid.store(-1, Ordering::SeqCst);                      // (not a real process: nothing to signal)
        let told = quit.load(Ordering::SeqCst);               // what Reader::start does right after storing the pid
        alive.store(false, Ordering::SeqCst);
        assert!(told, "the reader was not told to end");
    });
    let mut r = Reader { handle: Some(handle), ..r };
    r.stop();
    assert!(r.quit.load(Ordering::SeqCst) && !r.alive.load(Ordering::SeqCst));
}

#[test]
fn the_engines_clock_waits_makes_up_and_skips() {
    let mut p = Pacer::new(0);
    assert_eq!(p.after_pass(2_000), Pace::Wait(8_000));
    // 900 ms late: the next passes go at once until the clock is reached
    let mut now = 910_000;
    let mut at_once = 0;
    while p.after_pass(now) == Pace::Late { at_once += 1; now += 100; }
    assert!((88..=92).contains(&at_once), "{at_once} passes at once");
    // 1.5 s late: whole blocks are skipped, and what is left is within reach
    let mut p = Pacer::new(0);
    assert_eq!(p.after_pass(1_510_000), Pace::Skip(150));
    assert_eq!(p.after_pass(1_510_100), Pace::Wait(9_900));
}

#[test]
fn only_a_programs_stream_coming_or_going_is_a_reason_to_search() {
    use serde_json::json;
    let mut known = std::collections::HashMap::new();
    let stream = |id: u64, serial: u64, class: &str, name: &str| json!({ "id": id, "type": "PipeWire:Interface:Node",
        "info": { "state": "running", "props": { "media.class": class, "node.name": name, "object.serial": serial } } });
    // the first update is the whole graph: one program playing
    assert!(graph_event(&mut known, &json!([stream(40, 100, "Stream/Output/Audio", "pw-play"), { "id": 30, "type": "PipeWire:Interface:Client", "info": { "props": { "application.name": "pw-play" } } }])));
    // what the search itself causes: a pw-dump client that comes and goes, our reader (an input stream) and its links,
    // our own playback, and the playing stream saying again what it is (its state, its parameters)
    let own = [
        json!([{ "id": 55, "type": "PipeWire:Interface:Client", "info": { "props": { "application.name": "pw-dump" } } }]),
        json!([{ "id": 55, "info": null }]),
        json!([stream(60, 130, "Stream/Input/Audio", "pw-record")]),
        json!([{ "id": 61, "type": "PipeWire:Interface:Link", "info": { "output-node-id": 40, "input-node-id": 60, "props": {} } }]),
        json!([{ "id": 60, "info": null }, { "id": 61, "info": null }]),
        json!([stream(62, 140, "Stream/Output/Audio", "kalango-audio")]),
        json!([stream(40, 100, "Stream/Output/Audio", "pw-play")]),
        json!({ "not": "an array" }),
    ];
    for (i, update) in own.iter().cycle().take(800).enumerate() { assert!(!graph_event(&mut known, update), "update {i} asked for a search: {update}"); }
    // a second program starts; the first one's stream is replaced by another on the same id; one goes away
    assert!(graph_event(&mut known, &json!([stream(70, 150, "Stream/Output/Audio", "firefox")])));
    assert!(graph_event(&mut known, &json!([stream(40, 160, "Stream/Output/Audio", "pw-play")])));
    assert!(graph_event(&mut known, &json!([{ "id": 70, "info": null }])));
    assert!(!graph_event(&mut known, &json!([{ "id": 70, "info": null }])));
}

#[test]
fn a_graph_that_keeps_changing_costs_two_searches_a_second_and_a_quiet_one_costs_one() {
    // the loop of start_app, with the test's clock: every 10 ms it asks scan_due
    let count = |events_every_ms: Option<u64>| {
        let (mut last, mut pending, mut quick, mut scans) = (0u64, false, 0u32, 0u32);
        for now in (0..20_000u64).step_by(10) {
            if events_every_ms.is_some_and(|e| now % e == 0) { pending = true; }
            if scan_due((now - last) as u128, pending, quick) {
                quick = if pending { quick + 1 } else { 0 };
                (last, pending, scans) = (now, false, scans + 1);
            }
        }
        scans
    };
    // nothing changing: the look once a second and no more (20 s)
    assert!((19..=20).contains(&count(None)), "{}", count(None));
    // something changing all the time (every 10 ms): two a second, not ten
    assert!((38..=42).contains(&count(Some(10))), "{}", count(Some(10)));
    // one change now and then is answered within about 100 ms
    assert!(scan_due(110, true, 0) && !scan_due(90, true, 0) && !scan_due(400, true, 2) && scan_due(510, true, 2));
}

#[test]
fn a_stream_that_cannot_be_read_is_tried_less_and_less_often() {
    let waits: Vec<u64> = (1..=8).map(|n| retry_after(n).as_millis() as u64).collect();
    assert_eq!(waits, [400, 800, 1600, 3200, 6400, 10_000, 10_000, 10_000]);
    assert_eq!(retry_after(4_000_000_000).as_millis(), 10_000);
    // a reader that had been reading and ended: its stream is read again 100 ms later, not at once
    assert_eq!((retry_after_death(0).as_millis(), retry_after_death(1).as_millis()), (100, 400));
}

#[test]
fn a_source_that_pauses_loses_nothing_and_a_queue_that_overflows_says_how_much() {
    let tone = |n: usize| (0..n).map(|i| [(i as f32 * 0.05).sin(), 0.0]);
    // sound for 2 s, then four times: nothing for `pause_ms` and sound again for 1 s
    let run = |stream: &Stream, q: &Queue, pause_ms: u64| {
        let (mut now, mut block, mut silent) = (0u64, vec![[0f32; 2]; CHUNK], 0u64);
        let mut plan = vec![(2000u64, true)];
        for _ in 0..4 { plan.push((pause_ms, false)); plan.push((1000, true)); }
        for (ms, fed) in plan {
            for _ in (0..ms).step_by(10) {
                if fed { jitter::push(&mut q.lock().unwrap(), tone(CHUNK)); }
                stream.take(&mut block, now);
                if now > 1_000_000 && block.iter().all(|f| f[0] == 0.0 && f[1] == 0.0) { silent += 1; }
                now += 10_000;
            }
        }
        (stream.take_lost(), silent * 10)
    };
    for pause_ms in [100, 400, 900, 3000] {
        // a device, and a program's stream: the silence is as long as the pauses (plus the buffer filling again) and
        // nothing is said to be lost, because nothing was
        let (device, q) = fed_device();
        let (lost, silent_ms) = run(&device, &q, pause_ms);
        assert_eq!(lost, 0, "a device that gave nothing for {pause_ms} ms, four times");
        assert!(silent_ms >= 4 * pause_ms.saturating_sub(60) && silent_ms <= 4 * (pause_ms + 80), "{silent_ms} ms of silence for four pauses of {pause_ms} ms");
        let q: Queue = Arc::new(Mutex::new(VecDeque::new()));
        let readers: Readers = Arc::new(Mutex::new(vec![("1".into(), fed_reader(&q), Jitter::default())]));
        let program = Stream { queue: Arc::new(Mutex::new(VecDeque::new())), stop: Arc::new(AtomicBool::new(false)), error: Arc::new(Mutex::new(None)), handle: None,
            readers: Some(readers), jitter: Mutex::new(Jitter::default()), lost: Default::default(), gone: Default::default() };
        assert_eq!(run(&program, &q, pause_ms).0, 0, "a program that paused for {pause_ms} ms, four times");
    }
    // a queue that overflows threw sound away: it says how much
    let mut q = VecDeque::new();
    assert_eq!(jitter::push(&mut q, tone(jitter::QUEUE_FRAMES + 700)), 700);
    assert_eq!(jitter::push(&mut q, tone(10)), 10);
    assert_eq!(unread_frames(std::time::Duration::from_millis(250)), 12_000);
}

/// A device for the tests: gives 10 ms of a constant every 10 ms, until the test unplugs it or makes it overrun.
#[derive(Default)]
struct FakeState {
    unplugged: AtomicBool,
    /// it opens, and every read says "no such device" at once (a card that went away under an open handle)
    broken: AtomicBool,
    /// the next read takes this long and then says "overrun"
    stall_ms: AtomicU64,
    /// overruns to report at once, one after the other (recovered from each time)
    storm: AtomicU64,
    ios: AtomicU64,
    /// tries to open, and the ones that opened
    tries: AtomicU64,
    opens: AtomicU64,
    closes: AtomicU64,
}
struct Fake(Arc<FakeState>);
impl Device for Fake {
    fn open(&mut self) -> Result<(), String> {
        self.0.tries.fetch_add(1, Ordering::SeqCst);
        if self.0.unplugged.load(Ordering::SeqCst) { return Err("could not open the fake device".into()); }
        self.0.opens.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn io(&mut self, buf: &mut [f32]) -> i64 {
        self.0.ios.fetch_add(1, Ordering::SeqCst);
        if self.0.unplugged.load(Ordering::SeqCst) || self.0.broken.load(Ordering::SeqCst) { return -(libc::ENODEV as i64); }
        let stall = self.0.stall_ms.swap(0, Ordering::SeqCst);
        if stall > 0 { std::thread::sleep(std::time::Duration::from_millis(stall)); return -(libc::EPIPE as i64); }
        if self.0.storm.load(Ordering::SeqCst) > 0 { self.0.storm.fetch_sub(1, Ordering::SeqCst); return -(libc::EPIPE as i64); }
        std::thread::sleep(std::time::Duration::from_millis(10));
        buf.fill(0.5);
        (buf.len() / 2) as i64
    }
    fn recover(&mut self, err: i64) -> i64 { if err == -(libc::EPIPE as i64) { 0 } else { err } }
    fn close(&mut self) { self.0.closes.fetch_add(1, Ordering::SeqCst); }
}

#[test]
fn a_device_unplugged_says_so_loses_nothing_waits_and_comes_back() {
    let ms = |n: u64| std::thread::sleep(std::time::Duration::from_millis(n));
    let state = Arc::new(FakeState::default());
    let stream = Stream::start_on(Box::new(Fake(state.clone())), true);
    ms(250);
    assert!(stream.queue.lock().unwrap().len() > 4_800 && stream.gone_text().is_none() && stream.error.lock().unwrap().is_none());
    assert_eq!(stream.take_lost(), 0);

    // an overrun after 300 ms without a read, recovered from: about 300 ms of sound are counted, by the clock
    state.stall_ms.store(300, Ordering::SeqCst);
    ms(450);
    let lost = stream.take_lost();
    assert!((14_000..=16_500).contains(&lost), "{lost} frames for an overrun of 300 ms");
    assert!(stream.gone_text().is_none());

    // overruns one after the other with nothing read between them: three are recovered from, then the device is
    // taken for gone and opened again; what is counted is the time that went by, not a block for each
    stream.queue.lock().unwrap().clear();
    state.storm.store(12, Ordering::SeqCst);
    ms(3200);
    let lost = stream.take_lost();
    assert!(lost < 4_800, "{lost} frames counted for 12 overruns that took no time");
    assert_eq!(state.storm.load(Ordering::SeqCst), 0);
    assert!(stream.gone_text().is_none(), "it works again after the storm");

    // unplugged: said clearly, nothing counted, and the loop waits instead of spinning
    stream.queue.lock().unwrap().clear();
    let (ios, tries) = (state.ios.load(Ordering::SeqCst), state.tries.load(Ordering::SeqCst));
    state.unplugged.store(true, Ordering::SeqCst);
    ms(1500);
    assert_eq!(stream.gone_text().as_deref(), Some(tr("The microphone was disconnected")));
    assert_eq!(stream.take_lost(), 0, "nothing is said to be lost while the device is not there");
    let (ios, tries) = (state.ios.load(Ordering::SeqCst) - ios, state.tries.load(Ordering::SeqCst) - tries);
    assert!(ios <= 2 * DEVICE_ERRORS as u64 && (2..=4).contains(&tries), "{ios} reads and {tries} tries to open in 1.5 s unplugged");
    let waiting = stream.queue.lock().unwrap().len();
    assert!(waiting < 2 * CHUNK, "{waiting} frames arrived from a device that is not there");

    // plugged in again: within the longest wait the sound is back and the notice is gone
    stream.queue.lock().unwrap().clear();
    state.unplugged.store(false, Ordering::SeqCst);
    ms(2300);
    assert!(stream.gone_text().is_none() && stream.error.lock().unwrap().is_none());
    assert!(stream.queue.lock().unwrap().len() > 4_800);
    assert_eq!(state.opens.load(Ordering::SeqCst), state.closes.load(Ordering::SeqCst) + 1, "every device opened was closed, but the one in use");

    // a device that still opens and whose every read fails at once (what turned 7 s into 5.4 million seconds of "loss"
    // and kept a core busy): a few reads in 1.5 s, nothing counted, said clearly; and it comes back too
    let ios = state.ios.load(Ordering::SeqCst);
    state.broken.store(true, Ordering::SeqCst);
    ms(1500);
    let ios = state.ios.load(Ordering::SeqCst) - ios;
    assert!(ios <= 5, "{ios} reads in 1.5 s from a device whose reads fail");
    assert_eq!(stream.take_lost(), 0);
    assert_eq!(stream.gone_text().as_deref(), Some(tr("The microphone was disconnected")));
    assert_eq!(state.opens.load(Ordering::SeqCst), state.closes.load(Ordering::SeqCst), "a device that failed is closed while it waits");
    stream.queue.lock().unwrap().clear();
    state.broken.store(false, Ordering::SeqCst);
    ms(2300);
    assert!(stream.gone_text().is_none() && stream.queue.lock().unwrap().len() > 4_800);

    // a device that opens and never gave a block was not "disconnected": it does not answer
    let mute = Arc::new(FakeState::default());
    mute.broken.store(true, Ordering::SeqCst);
    let never = Stream::start_on(Box::new(Fake(mute.clone())), true);
    ms(100);
    assert_eq!(never.gone_text().as_deref(), Some(tr("The sound device does not answer")));
    assert_eq!(never.take_lost(), 0);
    drop(never);

    // a device that is not there from the start says why it does not open, and is tried again too
    let absent = Arc::new(FakeState::default());
    absent.unplugged.store(true, Ordering::SeqCst);
    let late = Stream::start_on(Box::new(Fake(absent.clone())), true);
    ms(100);
    assert_eq!(late.gone_text().as_deref(), Some("could not open the fake device"));
    absent.unplugged.store(false, Ordering::SeqCst);
    ms(700);
    assert!(late.gone_text().is_none() && late.queue.lock().unwrap().len() > 480);
    // stopping does not wait for a device that is waiting
    absent.unplugged.store(true, Ordering::SeqCst);
    ms(100);
    let t = std::time::Instant::now();
    drop(late);
    drop(stream);
    assert!(t.elapsed() < std::time::Duration::from_millis(300), "{:?}", t.elapsed());
}
