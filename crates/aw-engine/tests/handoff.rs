//! The real producer: a queued track that has begun to fade in cannot be taken back, and a seek goes to the track being heard.
mod common;
use aw_engine::{dsp::FilterChain, producer::*};
use std::sync::{atomic::Ordering::SeqCst, Arc, Mutex};
use std::time::{Duration, Instant};

struct Rig { ctl: Arc<Control>, rx: rtrb::Consumer<Packet>, seen: Arc<Mutex<Vec<String>>>, files: [std::path::PathBuf; 2] }

impl Rig {
    /// A (30 s) is playing and a manual fade into B (12 s) is asked for
    fn new(name: &str) -> Rig {
        let files = ["a", "b"].map(|n| std::env::temp_dir().join(format!("aw-handoff-{}-{name}-{n}.wav", std::process::id())));
        common::write_sine_wav(&files[0], 48000, 30.0, 440.0, 0.3);
        common::write_sine_wav(&files[1], 48000, 12.0, 880.0, 0.3);
        let (ctl, seen) = (Control::new(), Arc::new(Mutex::new(Vec::new())));
        ctl.set_crossfade(4000, true);
        let s = seen.clone();
        ctl.set_on_handoff(Some(Arc::new(move |h| s.lock().unwrap().push(format!("{h:?}")))));
        ctl.set_next(Some(NextTrack { input: Input::File(files[1].clone()), start_ms: 0, len_ms: Some(12_000) }));
        ctl.request_skip();
        let (tx, rx) = packet_ring();
        spawn(Input::File(files[0].clone()), Arc::new(Mutex::new(FilterChain::new(48000))), tx, ctl.clone(), 0);
        Rig { ctl, rx, seen, files }
    }
    /// play in real time until `done`
    fn until(&mut self, what: &str, done: impl Fn(&Control) -> bool) {
        let t = Instant::now();
        while !done(&self.ctl) {
            assert!(t.elapsed() < Duration::from_secs(15), "waited too long: {what}");
            let _ = self.rx.pop();
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn seen(&self) -> Vec<String> { self.seen.lock().unwrap().clone() }
}
impl Drop for Rig {
    fn drop(&mut self) { self.ctl.stop.store(true, SeqCst); for f in &self.files { let _ = std::fs::remove_file(f); } }
}

#[test]
fn a_track_that_is_fading_in_cannot_be_taken_back() {
    let mut r = Rig::new("late");
    assert!(r.ctl.has_next());
    r.until("the fade starts", |c| !c.has_next());
    assert!(!r.ctl.take_back());
    r.until("the hand-off", |c| c.track_seq.load(SeqCst) == 1);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(r.seen(), ["Manual"]);
}

#[test]
fn a_seek_early_in_a_fade_keeps_the_next_track() {
    let mut r = Rig::new("early-seek");
    r.until("the fade starts", |c| !c.has_next());
    r.ctl.seek_ms.store(5_000, SeqCst);
    r.until("the seek and the hand-off", |c| c.seek_ms.load(SeqCst) < 0 && c.track_seq.load(SeqCst) == 1);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(r.seen(), ["Manual"]);
}

#[test]
fn a_seek_after_the_hand_off_moves_the_new_track() {
    let mut r = Rig::new("late-seek");
    r.until("the hand-off", |c| c.track_seq.load(SeqCst) == 1);
    r.ctl.seek_ms.store(8_000, SeqCst);
    r.until("the seek", |c| c.seek_ms.load(SeqCst) < 0);
    // B has 4 s left from there; A would still have 22 s
    r.until("the end of B", |c| c.finished.load(SeqCst));
    assert!(r.ctl.position_ms.load(SeqCst) <= 12_500);
    assert_eq!(r.seen(), ["Manual"]);
}

#[test]
fn a_held_track_is_not_claimed_and_plays_after_the_edit() {
    let ctl = Control::new();
    assert!(!ctl.hold_next(), "nothing to hold");
    ctl.set_next(Some(NextTrack { input: Input::Url("x".into()), start_ms: 0, len_ms: None }));
    let id = ctl.next_id.load(SeqCst);
    assert!(ctl.hold_next());
    let c = ctl.clone();
    let producer = std::thread::spawn(move || c.claim_next(id).is_some());
    std::thread::sleep(Duration::from_millis(50));
    assert!(ctl.has_next());
    ctl.release_next();
    assert!(producer.join().unwrap());
    assert!(!ctl.take_back());
}

/// A (20 s) is followed by B (12 s). How much sound comes out, in ms?
fn length_of_both(name: &str, fade_ms: u32, smart: bool) -> u64 {
    let files = ["a", "b"].map(|n| std::env::temp_dir().join(format!("aw-handoff-{}-{name}-{n}.wav", std::process::id())));
    common::write_sine_wav(&files[0], 48000, 20.0, 440.0, 0.3);
    common::write_sine_wav(&files[1], 48000, 12.0, 880.0, 0.3);
    let ctl = Control::new();
    ctl.set_crossfade(fade_ms, smart);
    ctl.set_next(Some(NextTrack { input: Input::File(files[1].clone()), start_ms: 0, len_ms: Some(12_000) }));
    let (tx, mut rx) = packet_ring();
    let (c, a) = (ctl.clone(), Input::File(files[0].clone()));
    let h = std::thread::spawn(move || run(a, Arc::new(Mutex::new(FilterChain::new(48000))), tx, c, 0, false));
    let mut samples = 0u64;
    loop {
        match rx.pop() {
            // slowly enough for the loader to be ready in time, as it is in real life
            Ok(p) => { samples += p.samples as u64; if samples.is_multiple_of(9600) { std::thread::sleep(Duration::from_millis(10)); } }
            Err(_) if ctl.finished.load(SeqCst) && rx.is_empty() => break,
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    let st = h.join().unwrap().unwrap();
    assert_eq!((st.crossfades + st.handoffs, ctl.track_seq.load(SeqCst)), (1, 1));
    for f in &files { let _ = std::fs::remove_file(f); }
    samples / 48
}

#[test]
fn the_start_of_the_next_track_is_not_lost() {
    // the loader has decoded the first seconds of B before it is B's turn: they have to be heard too
    let t = std::thread::scope(|s| [("gapless", 0, true), ("gapless-fixed", 0, false), ("short-fade", 2_000, true)]
        .map(|(n, ms, smart)| s.spawn(move || (n, length_of_both(n, ms, smart), 32_000 - ms as u64))).map(|h| h.join().unwrap()));
    for (name, got, want) in t { assert!(got.abs_diff(want) <= 60, "{name}: {got} ms, expected {want}"); }
}

/// An MP4 file in fragments does not say how long it is (it says 0): with a crossfade it was left for the next track at once.
#[test]
fn a_file_that_says_it_is_empty_is_played() {
    let f = |n: &str| std::env::temp_dir().join(format!("aw-handoff-{}-frag-{n}", std::process::id()));
    let (wav, m4a) = (f("a.wav"), f("a.m4a"));
    common::write_sine_wav(&wav, 44100, 20.0, 440.0, 0.3);
    let made = std::process::Command::new("ffmpeg").args(["-nostdin", "-v", "error", "-y", "-i"]).arg(&wav)
        .args(["-c:a", "aac", "-movflags", "frag_keyframe+empty_moov", "-frag_duration", "1000000"]).arg(&m4a).status();
    if made.is_ok_and(|s| s.success()) {
        let ctl = Control::new();
        ctl.set_crossfade(4000, true);
        ctl.len_hint_ms.store(20_000, SeqCst);
        ctl.set_next(Some(NextTrack { input: Input::File(wav.clone()), start_ms: 0, len_ms: Some(20_000) }));
        let (tx, mut rx) = packet_ring();
        spawn(Input::File(m4a.clone()), Arc::new(Mutex::new(FilterChain::new(48000))), tx, ctl.clone(), 0);
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(3) { let _ = rx.pop(); std::thread::sleep(Duration::from_millis(20)); }
        ctl.stop.store(true, SeqCst);
        assert_eq!((ctl.cur_len_ms.load(SeqCst), ctl.track_seq.load(SeqCst)), (20_000, 0));
    } else {
        eprintln!("skipped: no ffmpeg here");
    }
    for p in [wav, m4a] { let _ = std::fs::remove_file(p); }
}
