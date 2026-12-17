//! AW_FRAME_MS=10: the shard thread must really tick every 10 ms (about 100 per second) without drifting.
use aw_engine::scheduler::{spawn_shard, Tickable};
use std::sync::{atomic::{AtomicBool, AtomicU64, Ordering::Relaxed}, Arc, Mutex};
use std::time::{Duration, Instant};

struct Counter { n: Arc<AtomicU64>, stamps: Arc<Mutex<Vec<Instant>>> }
impl Tickable for Counter {
    fn tick(&mut self, now: Instant) -> bool {
        self.n.fetch_add(1, Relaxed);
        self.stamps.lock().unwrap().push(now);
        true
    }
}

#[test]
fn shard_ticks_every_10_ms() {
    std::env::set_var("AW_FRAME_MS", "10");
    assert_eq!(aw_engine::scheduler::tick_period(), Duration::from_millis(10));
    let stop = Arc::new(AtomicBool::new(false));
    let shard = spawn_shard("test-shard", stop.clone());
    let n = Arc::new(AtomicU64::new(0));
    let stamps = Arc::new(Mutex::new(Vec::new()));
    shard.tx.send(Box::new(Counter { n: n.clone(), stamps: stamps.clone() })).unwrap();
    std::thread::sleep(Duration::from_millis(2000));
    stop.store(true, Relaxed);
    let ticks = n.load(Relaxed);
    assert!((190..=205).contains(&ticks), "expected about 200 ticks in 2 s, got {ticks}");
    // no drift: the gap between tick 20 and tick 180 is 160 periods = 1600 ms
    let s = stamps.lock().unwrap();
    let span = s[180].duration_since(s[20]).as_millis();
    assert!((1590..=1612).contains(&span), "160 ticks took {span} ms");
}
