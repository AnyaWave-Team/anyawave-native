//! One tick thread drives MANY players (sharded). Absolute-deadline clock (no drift): one tick every 20 ms in the
//! basic mode, one tick every 10 ms when AW_FRAME_MS=10 (see framemode.rs).
//! Tuned for starved CPUs (e.g. a 0.1 vCPU free host):
//!   AW_SPIN_US        busy-wait before each deadline, default 0 (spinning burns ~1.5% of a core all the time;
//!                     on a 0.1 vCPU quota that is 15% of everything you own). Set 300 on a real VPS.
//!   AW_CATCHUP_FRAMES if a stall (CPU throttling / VM pause) makes us late, send the missed frames back-to-back
//!                     up to this many 20 ms units (default 10 = 200 ms, in 10 ms mode that is 20 ticks);
//!                     beyond that, resync instead of bursting.
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Sender};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use std::time::{Duration, Instant};

/// basic frame (kept for compatibility); the real tick of the shards is `tick_period()`
pub const FRAME: Duration = Duration::from_millis(20);

/// 20 ms (basic) or 10 ms (AW_FRAME_MS=10)
pub fn tick_period() -> Duration { Duration::from_millis(crate::framemode::frame_ms() as u64) }

/// Implemented by a voice connection. Called once per tick (20 ms basic, 10 ms low-latency mode).
pub trait Tickable: Send {
    /// Return false to be removed from the shard.
    fn tick(&mut self, now: Instant) -> bool;
    /// `tick` panicked: the shard drops this player (only this one) right after calling this.
    fn on_panic(&mut self) {}
}

/// One tick of one player; a panic removes that player and never reaches the shard thread.
fn tick_guarded(p: &mut Box<dyn Tickable>, now: Instant) -> bool {
    catch_unwind(AssertUnwindSafe(|| p.tick(now))).unwrap_or_else(|_| {
        tracing::error!("voice sender panicked: this player was removed, the others keep playing");
        let _ = catch_unwind(AssertUnwindSafe(|| p.on_panic()));
        false
    })
}

pub struct Shard { pub tx: Sender<Box<dyn Tickable>> }

fn env_u(k: &str, d: u64) -> u64 { std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d) }

pub fn spawn_shard(name: &str, stop: Arc<AtomicBool>) -> Shard {
    let (tx, rx) = channel::<Box<dyn Tickable>>();
    let spin = Duration::from_micros(env_u("AW_SPIN_US", 0));
    let period = tick_period();
    let period_ms = period.as_millis().max(1) as u64;
    // AW_CATCHUP_FRAMES is counted in 20 ms units; convert to ticks so the allowed burst is the same length of time
    let catchup = ((env_u("AW_CATCHUP_FRAMES", 10) * 20) / period_ms).clamp(1, 1000) as u32;
    std::thread::Builder::new().name(name.into()).spawn(move || {
        set_realtime_priority();
        let mut players: Vec<Box<dyn Tickable>> = Vec::new();
        let mut next = Instant::now() + period;
        while !stop.load(Ordering::Relaxed) {
            while let Ok(p) = rx.try_recv() { players.push(p); }
            let now = Instant::now();
            if now + spin < next { std::thread::sleep(next - now - spin); }
            if !spin.is_zero() { while Instant::now() < next { std::hint::spin_loop(); } }
            let t = Instant::now();
            players.retain_mut(|p| tick_guarded(p, t));
            next += period;
            // missed deadlines are caught up by looping without sleeping (bounded burst)
            if Instant::now() > next + period * catchup { next = Instant::now() + period; }
        }
    }).unwrap();
    Shard { tx }
}

#[cfg(target_os = "linux")]
fn set_realtime_priority() {
    // best effort: SCHED_FIFO needs CAP_SYS_NICE; ignore failure.
    unsafe {
        let p = libc::sched_param { sched_priority: 20 };
        libc::sched_setscheduler(0, libc::SCHED_FIFO, &p);
    }
}
#[cfg(not(target_os = "linux"))]
fn set_realtime_priority() {}

#[cfg(test)]
mod tests {
    use super::*;

    struct Boom;
    impl Tickable for Boom {
        fn tick(&mut self, _: Instant) -> bool { panic!("test panic") }
    }

    #[test]
    fn a_panicking_player_is_removed_without_unwinding() {
        let mut p: Box<dyn Tickable> = Box::new(Boom);
        assert!(!tick_guarded(&mut p, Instant::now()));
    }
}
