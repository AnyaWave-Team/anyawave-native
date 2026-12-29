//! The light mode (AW_LIGHT=on), in a process of its own: the settings are read once.
use aw_engine::{cpushare, producer::cfg, scheduler::{spawn_shard, Tickable}, songs};
use std::sync::{atomic::AtomicBool, Arc, Mutex};
use std::time::{Duration, Instant};

struct Clock(Arc<Mutex<Vec<Instant>>>);
impl Tickable for Clock {
    fn tick(&mut self, _: Instant) -> bool { self.0.lock().unwrap().push(Instant::now()); true }
}

#[test]
fn light_mode_saves_work_and_not_bits() {
    std::env::set_var("AW_LIGHT", " On ");
    std::env::set_var("AW_CPU_LIMIT", "0");
    // the light mode is one switch: a quality that is set for the normal mode may stay where it is
    std::env::set_var("AW_QUALITY", "max");
    for k in ["AW_BITRATE", "AW_COMPLEXITY", "AW_SONG_CACHE_MB", "AW_FRAME_MS", "AW_BUFFER_MS", "AW_SEND_MS"] { std::env::remove_var(k); }
    assert!(cpushare::light() && cpushare::thrifty() && !cpushare::small(), "a big host stays one: nothing is slowed down");
    assert_eq!((cfg().bitrate, cfg().complexity, cfg().hurried_bitrate), (192_000, 0, 128_000));
    // half a second of sound stays in the buffer when it is time to fill it up
    assert_eq!((cfg().target_ahead, cfg().burst), (50, 24));
    assert!(songs::on());

    // as many packets as ever, in half as many goes
    let (stop, at) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(Vec::new())));
    let shard = spawn_shard("light", stop.clone());
    shard.tx.send(Box::new(Clock(at.clone()))).unwrap();
    std::thread::sleep(Duration::from_millis(1_000));
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let at = at.lock().unwrap();
    assert!((40..=52).contains(&at.len()), "{} packets in a second", at.len());
    assert!(at.as_chunks::<2>().0.iter().all(|p| p[1] - p[0] < Duration::from_millis(15)), "two at a time");
}
