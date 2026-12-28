//! One tick thread drives MANY players (sharded). Absolute-deadline clock (no drift): one tick every 20 ms in the
//! basic mode, every 10 or 5 ms when AW_FRAME_MS=10 or 5 (see framemode.rs).
//! Tuned for starved CPUs (e.g. a 0.1 vCPU free host):
//!   AW_SPIN_US        busy-wait before each deadline, default 0 (spinning burns ~1.5% of a core all the time;
//!                     on a 0.1 vCPU quota that is 15% of everything you own). Set 300 on a real VPS.
//!   AW_SEND_MS        20, or 40 to wake up half as often (see `ticks_at_once`; the light mode does)
//!   AW_CATCHUP_FRAMES if a stall (CPU throttling / VM pause) makes us late, send the missed frames back-to-back
//!                     up to this many 20 ms units (default 10 = 200 ms, in 5 ms mode that is 40 ticks);
//!                     beyond that, resync instead of bursting.
//! Logging (see vlog.rs): a shard that wakes up very late or needs longer than one tick for its players warns at once
//! (at most every 10 s); with AW_LOG_VERBOSE a stats line per shard is logged every AW_LOG_STATS_SECS seconds
//! (players, how late the ticks started, how long the work took) and every player joining / leaving is logged.
use crate::say;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{channel, Sender, RecvTimeoutError};
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use std::time::{Duration, Instant};

/// basic frame (kept for compatibility); the real tick of the shards is `tick_period()`
pub const FRAME: Duration = Duration::from_millis(20);

/// 20 ms (basic), 10 ms or 5 ms (AW_FRAME_MS)
pub fn tick_period() -> Duration { Duration::from_millis(crate::framemode::frame_ms() as u64) }

/// Implemented by a voice connection. Called once per tick (20 ms basic, 10 or 5 ms in the short modes).
pub trait Tickable: Send {
    /// Return false to be removed from the shard.
    fn tick(&mut self, now: Instant) -> bool;
    /// It is on a shard now, whose next tick has this number. Players that do something every few ticks only can do it at
    /// the same tick as the others: the shard then has work in one go and idle ticks in between.
    fn joined(&mut self, _next_tick: u64) {}
    /// The shard goes to sleep now: whatever a tick kept back has to go out.
    fn before_sleep(&mut self) {}
    /// `tick` panicked: the shard drops this player (only this one) right after calling this.
    fn on_panic(&mut self) {}
}

/// One tick of one player; a panic removes that player and never reaches the shard thread.
fn tick_guarded(p: &mut Box<dyn Tickable>, now: Instant) -> bool {
    catch_unwind(AssertUnwindSafe(|| p.tick(now))).unwrap_or_else(|_| {
        tracing::error!(easy = %say!(en: "The sound of one room broke and was stopped, the other rooms play on", th: "เสียงของห้องหนึ่งผิดพลาดและถูกหยุด ห้องอื่นยังเล่นปกติ", es: "El audio de una sala falló y se detuvo, las demás siguen"), "voice sender panicked: this player was removed, the others keep playing");
        let _ = catch_unwind(AssertUnwindSafe(|| p.on_panic()));
        false
    })
}

pub struct Shard { pub tx: Sender<Box<dyn Tickable>> }

/// numbers of one stats period of a shard
struct Window { since: Instant, ticks: u64, late_sum: Duration, late_max: Duration, late_5ms: u64, work_sum: Duration, work_max: Duration, players_max: usize }
impl Window {
    fn new() -> Self { Window { since: Instant::now(), ticks: 0, late_sum: Duration::ZERO, late_max: Duration::ZERO, late_5ms: 0, work_sum: Duration::ZERO, work_max: Duration::ZERO, players_max: 0 } }
    fn add(&mut self, late: Duration, work: Duration, players: usize) {
        self.ticks += 1;
        self.late_sum += late;
        if late > self.late_max { self.late_max = late; }
        if late >= Duration::from_millis(5) { self.late_5ms += 1; }
        self.work_sum += work;
        if work > self.work_max { self.work_max = work; }
        if players > self.players_max { self.players_max = players; }
    }
    fn line(&self, name: &str, players: usize, period: Duration) -> String {
        let n = self.ticks.max(1) as f64;
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        format!("shard {name}: {players} player(s) (max {}), {} ticks of {} ms in {:.1} s; tick start lateness avg {:.2} ms / max {:.1} ms, {} tick(s) 5 ms or more late; work per tick avg {:.3} ms / max {:.2} ms",
            self.players_max, self.ticks, period.as_millis(), self.since.elapsed().as_secs_f64(), ms(self.late_sum) / n, ms(self.late_max), self.late_5ms, ms(self.work_sum) / n, ms(self.work_max))
    }
}

/// Ticks at one go. AW_SEND_MS=40 (what the light mode does): the thread wakes up every 40 ms and sends two packets one after
/// the other. They are the same packets as ever, every other one a little early: a listener's buffer evens that out.
pub fn ticks_at_once() -> u32 {
    if crate::framemode::is_short() { return 1; }
    match std::env::var("AW_SEND_MS").ok().as_deref().map(str::trim) {
        Some("40") => 2,
        Some("20") => 1,
        _ => if crate::cpushare::light() { 2 } else { 1 },
    }
}

fn env_u(k: &str, d: u64) -> u64 { std::env::var(k).ok().and_then(|v| v.parse().ok()).unwrap_or(d) }

/// how often an empty shard looks at its stop flag
const IDLE_WAIT: Duration = Duration::from_millis(500);
/// a tick has to be this late, and 3 ticks, before it is worth a warning: less than that nobody hears
const WARN_LATE: Duration = Duration::from_millis(30);

/// A computer that is too busy is one thing to know, however many shards notice it and in how many ways.
fn once_a_minute(text: impl FnOnce() -> String) -> String {
    static TOLD: std::sync::Mutex<crate::vlog::Throttle> = std::sync::Mutex::new(crate::vlog::Throttle::new());
    if TOLD.lock().unwrap_or_else(|e| e.into_inner()).ready(Duration::from_secs(60)) { text() } else { String::new() }
}

pub fn spawn_shard(name: &str, stop: Arc<AtomicBool>) -> Shard {
    let (tx, rx) = channel::<Box<dyn Tickable>>();
    let spin = Duration::from_micros(env_u("AW_SPIN_US", 0));
    let at_once = ticks_at_once();
    let period = tick_period() * at_once;
    let period_ms = period.as_millis().max(1) as u64;
    // AW_CATCHUP_FRAMES is counted in 20 ms units; convert to ticks so the allowed burst is the same length of time
    let catchup = ((env_u("AW_CATCHUP_FRAMES", 10) * 20) / period_ms).clamp(1, 1000) as u32;
    let nm = name.to_string();
    std::thread::Builder::new().name(name.into()).spawn(move || {
        let rt = set_realtime_priority();
        tracing::debug!("shard {nm}: started, tick {} ms, spin {} us, catch-up {catchup} ticks, realtime priority {}", period_ms, spin.as_micros(), if rt { "granted" } else { "not granted (needs CAP_SYS_NICE, fine)" });
        let mut players: Vec<Box<dyn Tickable>> = Vec::new();
        let mut ticks = 0u64;
        let mut next = Instant::now() + period;
        let stat_every = crate::vlog::stats_interval();
        let mut win = Window::new();
        let (mut warn_late, mut warn_work, mut warn_sync) = (crate::vlog::Throttle::new(), crate::vlog::Throttle::new(), crate::vlog::Throttle::new());
        while !stop.load(Ordering::Relaxed) {
            // no players: sleep until one arrives instead of ticking (and spinning) for nothing
            if players.is_empty() {
                match rx.recv_timeout(IDLE_WAIT) {
                    Ok(mut p) => {
                        p.joined(ticks);
                        players.push(p);
                        tracing::debug!("shard {nm}: player added, {} on this shard", players.len());
                        next = Instant::now() + period;
                        win = Window::new();
                    }
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            while let Ok(mut p) = rx.try_recv() { p.joined(ticks); players.push(p); tracing::debug!("shard {nm}: player added, {} on this shard", players.len()); }
            let now = Instant::now();
            if now + spin < next { std::thread::sleep(next - now - spin); }
            if !spin.is_zero() { while Instant::now() < next { std::hint::spin_loop(); } }
            let t = Instant::now();
            let late = t.saturating_duration_since(next);
            let before = players.len();
            players.retain_mut(|p| { let stays = (0..at_once).all(|_| tick_guarded(p, t)); p.before_sleep(); stays });
            ticks += at_once as u64;
            if players.len() != before { tracing::debug!("shard {nm}: {} player(s) removed (ended, closed or crashed), {} left", before - players.len(), players.len()); }
            let work = t.elapsed();
            win.add(late, work, players.len());
            if late >= (period * 3).max(WARN_LATE) && !players.is_empty() && warn_late.ready(Duration::from_secs(10)) {
                tracing::warn!(easy = %once_a_minute(|| say!(en: "This computer was busy for {ms} ms, the music may stutter", th: "เครื่องทำงานไม่ทัน {ms} มิลลิวินาที เสียงอาจสะดุด", es: "El equipo estuvo ocupado {ms} ms, la música puede cortarse", ms = late.as_millis())), "shard {nm}: a tick started {} ms late (limit for one tick: {period_ms} ms): CPU throttling or a paused VM? Audio may stutter. (AW_SPIN_US / AW_CATCHUP_FRAMES tune this)", late.as_millis());
            }
            if work > period && warn_work.ready(Duration::from_secs(10)) {
                tracing::warn!(easy = %once_a_minute(|| say!(en: "This computer is too slow for {n} rooms at once", th: "เครื่องนี้ช้าเกินไปสำหรับ {n} ห้องพร้อมกัน", es: "Este equipo es demasiado lento para {n} salas a la vez", n = players.len())), "shard {nm}: one tick of {} player(s) took {} ms, longer than the {period_ms} ms tick: this host is too slow for that many rooms on one shard", players.len(), work.as_millis());
            }
            next += period;
            // missed deadlines are caught up by looping without sleeping (bounded burst)
            let end = Instant::now();
            if end > next + period * catchup {
                if warn_sync.ready(Duration::from_secs(10)) {
                    tracing::warn!(easy = %once_a_minute(|| say!(en: "This computer fell {ms} ms behind, that bit of music was skipped", th: "เครื่องตามไม่ทัน {ms} มิลลิวินาที ข้ามเสียงช่วงนั้นไป", es: "El equipo se retrasó {ms} ms, se saltó ese trozo de música", ms = end.saturating_duration_since(next).as_millis())), "shard {nm}: fell {} ms behind (more than {catchup} ticks): resynchronising, the audio of that time is skipped", end.saturating_duration_since(next).as_millis());
                }
                next = Instant::now() + period;
            }
            if let Some(iv) = stat_every {
                if win.since.elapsed() >= iv {
                    tracing::debug!("{}", win.line(&nm, players.len(), period));
                    win = Window::new();
                }
            }
        }
        tracing::debug!("shard {nm}: stopped");
    }).unwrap();
    Shard { tx }
}

/// true when the scheduler priority was raised
#[cfg(target_os = "linux")]
fn set_realtime_priority() -> bool {
    // best effort: SCHED_FIFO needs CAP_SYS_NICE; ignore failure.
    unsafe {
        let p = libc::sched_param { sched_priority: 20 };
        libc::sched_setscheduler(0, libc::SCHED_FIFO, &p) == 0
    }
}
#[cfg(not(target_os = "linux"))]
fn set_realtime_priority() -> bool { false }

#[cfg(test)]
mod tests {
    use super::*;

    struct Boom;
    impl Tickable for Boom {
        fn tick(&mut self, _: Instant) -> bool { panic!("test panic") }
    }

    #[test]
    fn stats_line_reports_lateness_and_work() {
        let mut w = Window::new();
        w.add(Duration::from_millis(1), Duration::from_micros(200), 3);
        w.add(Duration::from_millis(9), Duration::from_micros(400), 4);
        let l = w.line("aw-shard-0", 4, Duration::from_millis(20));
        assert!(l.contains("shard aw-shard-0: 4 player(s) (max 4)"), "{l}");
        assert!(l.contains("2 ticks of 20 ms") && l.contains("1 tick(s) 5 ms or more late"), "{l}");
        assert!(l.contains("max 9.0 ms") && l.contains("avg 5.00 ms"), "{l}");
        assert!(l.contains("avg 0.300 ms / max 0.40 ms"), "{l}");
    }

    #[test]
    fn a_panicking_player_is_removed_without_unwinding() {
        let mut p: Box<dyn Tickable> = Box::new(Boom);
        assert!(!tick_guarded(&mut p, Instant::now()));
    }
}
