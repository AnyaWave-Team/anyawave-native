//! While the buffer is full the producer sleeps: a seek, a skip and the end of a pause must not wait for it.
mod common;
use aw_engine::{dsp::FilterChain, producer::*};
use std::sync::{atomic::Ordering::SeqCst, Arc, Mutex};
use std::time::{Duration, Instant};

struct Rig { ctl: Arc<Control>, rx: rtrb::Consumer<Packet>, file: std::path::PathBuf }

impl Rig {
    /// 30 s of sound, the buffer is full and the producer asleep. Nobody listens yet.
    fn new(name: &str) -> Rig {
        let file = std::env::temp_dir().join(format!("aw-asleep-{}-{name}.wav", std::process::id()));
        common::write_sine_wav(&file, 48000, 30.0, 440.0, 0.3);
        let (ctl, (tx, rx)) = (Control::new(), packet_ring());
        spawn(Input::File(file.clone()), Arc::new(Mutex::new(FilterChain::new(48000))), tx, ctl.clone(), 0);
        let r = Rig { ctl, rx, file };
        r.until("the buffer is full", |r| r.rx.slots() >= cfg().target_ahead);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(r.rx.slots(), cfg().target_ahead);
        r
    }
    fn until(&self, what: &str, done: impl Fn(&Rig) -> bool) {
        let t = Instant::now();
        while !done(self) {
            assert!(t.elapsed() < Duration::from_secs(10), "waited too long: {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
impl Drop for Rig { fn drop(&mut self) { self.ctl.stop_now(); let _ = std::fs::remove_file(&self.file); } }

#[test]
fn a_seek_in_a_pause_is_done_before_the_pause_ends() {
    let mut r = Rig::new("pause");
    r.ctl.set_paused(true);
    std::thread::sleep(Duration::from_millis(50));
    r.ctl.seek_to(20_000);
    // nobody takes anything out of the buffer, and yet there is sound from the new place in it
    let old = cfg().target_ahead;
    r.until("sound from the new place", |r| r.rx.slots() >= old + 10);
    let epoch = r.ctl.epoch.load(SeqCst);
    assert_eq!(epoch, 1);
    r.ctl.set_paused(false);
    // the sender drops what is from before the seek in one go; from then on a packet every 20 ms
    let mut now = std::iter::from_fn(|| r.rx.pop().ok()).find(|p| p.epoch == epoch);
    let first = now.as_ref().expect("a packet from the new place").pos_ms;
    assert!((20_000..20_100).contains(&first), "{first}");
    let mut missing = 0;
    for _ in 0..100 { if now.is_none() { missing += 1; } std::thread::sleep(Duration::from_millis(20)); now = r.rx.pop().ok(); }
    assert_eq!(missing, 0, "the buffer ran dry");
}

#[test]
fn the_buffer_never_gets_low_while_the_producer_sleeps() {
    let mut r = Rig::new("play");
    let mut least = usize::MAX;
    for _ in 0..150 { r.rx.pop().unwrap(); std::thread::sleep(Duration::from_millis(20)); least = least.min(r.rx.slots()); }
    // a burst is 8 packets; the rest is for a slow test machine
    assert!(least + cfg().burst + 12 >= cfg().target_ahead, "{least} of {}", cfg().target_ahead);
}

#[test]
fn a_stop_ends_the_producer_at_once() {
    let r = Rig::new("stop");
    r.ctl.set_paused(true);
    std::thread::sleep(Duration::from_millis(50));
    let t = Instant::now();
    r.ctl.stop_now();
    r.until("the end", |r| r.ctl.finished.load(SeqCst));
    assert!(t.elapsed() < Duration::from_millis(200), "{:?}", t.elapsed());
}
