//! Small hosts (a container with 0.1 CPU): who may use the processor, and when.
//!
//! Such a limit works in periods of 100 ms: once the process has used its 10 ms, ALL its threads stand still until the
//! next period, also the one that sends the audio. So the work that can wait has to leave something over. This module
//! keeps an account that grows with the share of the host and shrinks with everything the process uses:
//! * the threads that send audio, and whatever a user waits for, never ask
//! * a producer with half a second of audio or more in its buffer waits while the account is empty
//! * work in the background (is this upload the song?) waits until the account is half full
//! With more rooms than the share is good for, Opus also gets by with less (`crowded`).
//! On a host with half a core or more nothing here does anything.
//!
//! AW_CPU_LIMIT = cores this process may use, for example 0.1 (default: read from the container's limit; 0 = no limit)
use std::{cell::Cell, sync::{Mutex, OnceLock}, time::{Duration, Instant}};

/// hosts with less than this are small
const SMALL: f64 = 0.5;
/// the account grows by this part of the share: the rest is for bursts of the threads that never ask
const PART: f64 = 0.9;
/// the account holds this many ms of the share at most (7 ms of processor time at 0.1 cores, of the 10 in
/// a period): less would take turns more often than the CPU cache likes, more would use up a period at once
const HOLDS_MS: f64 = 70.0;

struct Limit { cores: Option<f64>, from: &'static str }

fn limit() -> &'static Limit {
    static L: OnceLock<Limit> = OnceLock::new();
    L.get_or_init(|| match std::env::var("AW_CPU_LIMIT").ok().and_then(|v| v.trim().parse::<f64>().ok()).filter(|v| v.is_finite() && *v >= 0.0) {
        Some(v) => Limit { cores: (v > 0.0).then(|| v.max(0.02)), from: "AW_CPU_LIMIT" },
        None => Limit { cores: container_limit(), from: "limit of the container" },
    })
}

/// true on a host with less than half a core
pub fn small() -> bool { limit().cores.is_some_and(|c| c < SMALL) }

/// one line for the start-up log
pub fn describe() -> String {
    match limit() {
        Limit { cores: Some(c), from } if small() => format!("{c:.2} cores ({from}): small host, playing comes first and searching ahead is slowed down"),
        Limit { cores: Some(c), from } => format!("{c:.2} cores ({from})"),
        Limit { cores: None, .. } => "no limit found (set it on a small host, for example 0.1)".into(),
    }
}

/// "10000 100000" -> 0.1; "max 100000" -> None
fn parse_v2(text: &str) -> Option<f64> {
    let mut p = text.split_whitespace();
    ratio(p.next()?, p.next()?)
}

fn ratio(quota: &str, period: &str) -> Option<f64> {
    let (q, p) = (quota.trim().parse::<f64>().ok()?, period.trim().parse::<f64>().ok()?);
    (q > 0.0 && p > 0.0).then(|| q / p)
}

#[cfg(target_os = "linux")]
fn container_limit() -> Option<f64> {
    let read = |p: &str| std::fs::read_to_string(p).ok();
    let own = read("/proc/self/cgroup").unwrap_or_default();
    let mut found: Vec<f64> = Vec::new();
    for line in own.lines() {
        let mut f = line.splitn(3, ':');
        let (Some(_), Some(kind), Some(path)) = (f.next(), f.next(), f.next()) else { continue };
        let v1 = kind.split(',').any(|k| k == "cpu");
        if !v1 && !kind.is_empty() { continue; }
        // a limit further up counts too
        let mut path = path.trim_end_matches('/');
        loop {
            found.extend(if v1 {
                let d = format!("/sys/fs/cgroup/cpu{path}");
                read(&format!("{d}/cpu.cfs_quota_us")).zip(read(&format!("{d}/cpu.cfs_period_us"))).and_then(|(q, p)| ratio(&q, &p))
            } else {
                read(&format!("/sys/fs/cgroup{path}/cpu.max")).and_then(|t| parse_v2(&t))
            });
            match path.rfind('/') { Some(i) => path = &path[..i], None => break }
        }
    }
    found.into_iter().reduce(f64::min)
}
#[cfg(not(target_os = "linux"))]
fn container_limit() -> Option<f64> { None }

// ------------------------------------------------------------------ the account
struct Account { cores: f64, has_ms: f64, used_ms: f64, at_ms: f64 }

impl Account {
    fn new(cores: f64) -> Self { Self { cores, has_ms: cores * HOLDS_MS, used_ms: 0.0, at_ms: 0.0 } }
    fn full(&self) -> f64 { self.cores * HOLDS_MS }

    /// `now_ms`: the clock; `used_ms`: all the process has used so far. How long to wait until the account holds more
    /// than `part` of what it can; None: go on.
    fn ask(&mut self, now_ms: f64, used_ms: f64, part: f64) -> Option<Duration> {
        let grown = (now_ms - self.at_ms).max(0.0) * self.cores * PART;
        // a long burst is not held against the others for ever
        self.has_ms = (self.has_ms + grown - (used_ms - self.used_ms).max(0.0)).clamp(-2.0 * self.full(), self.full());
        (self.at_ms, self.used_ms) = (now_ms, used_ms);
        let short = part * self.full() - self.has_ms;
        (short >= 0.0).then(|| Duration::from_secs_f64((short / (self.cores * PART)).clamp(5.0, 50.0) / 1000.0))
    }
}

#[cfg(unix)]
fn process_ms() -> f64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid pointer to a value of ours
    unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t); }
    t.tv_sec as f64 * 1000.0 + t.tv_nsec as f64 / 1e6
}
#[cfg(not(unix))]
fn process_ms() -> f64 { 0.0 }

fn ask(part: f64) -> Option<Duration> {
    static A: OnceLock<(Instant, Mutex<Account>)> = OnceLock::new();
    let cores = limit().cores.filter(|_| small())?;
    let (start, account) = A.get_or_init(|| (Instant::now(), Mutex::new(Account::new(cores))));
    let mut a = account.lock().unwrap_or_else(|p| p.into_inner());
    // read under the lock, so that both only grow
    a.ask(start.elapsed().as_secs_f64() * 1000.0, process_ms(), part)
}

/// For a producer whose buffer is well filled: how long to wait before the next frame. None: go on.
pub fn producer_waits() -> Option<Duration> { ask(0.0) }

/// rooms per core that can be encoded with some care (measured: 1.5 to 2 % of a core each on a small host)
const ROOMS_PER_CORE: f64 = 45.0;
/// the encoded audio is counted over this long
const COUNTED_MS: f64 = 4000.0;

struct Encoded { since_ms: f64, sum_ms: f64, crowded: bool }

impl Encoded {
    /// `ms` more of audio were encoded, by any room
    fn add(&mut self, now_ms: f64, ms: f64, cores: f64) -> bool {
        self.sum_ms += ms;
        let over = now_ms - self.since_ms;
        if over >= COUNTED_MS {
            self.crowded = self.sum_ms / over > cores * ROOMS_PER_CORE;
            (self.since_ms, self.sum_ms) = (now_ms, 0.0);
        }
        self.crowded
    }
}

/// A producer is about to encode `ms` of audio. True: a small host has more rooms than it can encode with care.
pub fn crowded(ms: u32) -> bool {
    static E: OnceLock<(Instant, Mutex<Encoded>)> = OnceLock::new();
    let Some(cores) = limit().cores.filter(|_| small()) else { return false };
    let (start, e) = E.get_or_init(|| (Instant::now(), Mutex::new(Encoded { since_ms: 0.0, sum_ms: 0.0, crowded: false })));
    e.lock().unwrap_or_else(|p| p.into_inner()).add(start.elapsed().as_secs_f64() * 1000.0, ms as f64, cores)
}

thread_local! { static BACKGROUND: Cell<bool> = const { Cell::new(false) }; }

/// Nobody waits for what this thread does. Threads it starts have to be told themselves.
pub fn set_background() { BACKGROUND.with(|b| b.set(true)); }
pub fn is_background() -> bool { BACKGROUND.with(Cell::get) }

/// longest wait at one `pace`: with rooms that need all of the share, work in the background still gets on a little
const PATIENCE: Duration = Duration::from_millis(1500);

/// Called now and then by work that may run in the background: lets the audio go first.
pub fn pace() {
    if !is_background() || !small() { return; }
    let t0 = Instant::now();
    while let Some(d) = ask(0.5) {
        if t0.elapsed() > PATIENCE { return; }
        std::thread::sleep(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_are_read() {
        assert_eq!(parse_v2("10000 100000\n"), Some(0.1));
        assert_eq!(parse_v2("max 100000\n"), None);
        assert_eq!((parse_v2(""), parse_v2("0 100000"), ratio("-1\n", "100000\n")), (None, None, None));
        assert_eq!(ratio("50000\n", "100000\n"), Some(0.5));
    }

    #[test]
    fn the_account_keeps_the_process_below_its_share() {
        // 0.1 cores, work in pieces of 0.4 ms whenever it is allowed, for 10 s
        for (part, others) in [(0.0, 0.0), (0.5, 0.0), (0.5, 0.05)] {
            let (mut a, mut now, mut mine) = (Account::new(0.1), 0.0f64, 0.0f64);
            while now < 10_000.0 {
                match a.ask(now, mine + now * others, part) { None => { mine += 0.4; now += 0.4; } Some(d) => now += d.as_secs_f64() * 1000.0 }
            }
            let all = (mine + now * others) / now;
            assert!((0.07..=0.092).contains(&all), "part {part}, others {others}: {all}");
        }
    }

    #[test]
    fn background_work_stops_first() {
        let mut a = Account::new(0.1);
        assert_eq!(a.ask(0.0, 0.0, 0.5), None);
        // 5 of its 7 ms are gone
        assert_eq!(a.ask(0.0, 5.0, 0.0), None, "a producer goes on");
        assert!(a.ask(0.0, 5.0, 0.5).is_some(), "the background does not");
        assert!(a.ask(0.0, 500.0, 0.0).is_some());
        assert_eq!(a.ask(200.0, 500.0, 0.0), None, "a burst is forgiven after a moment");
    }

    #[test]
    fn a_small_host_is_crowded_with_many_rooms_only() {
        for (rooms, want) in [(1, false), (4, false), (5, true), (8, true)] {
            let mut e = Encoded { since_ms: 0.0, sum_ms: 0.0, crowded: false };
            let mut last = false;
            for tick in 1..1000 { for _ in 0..rooms { last = e.add(tick as f64 * 20.0, 20.0, 0.1); } }
            assert_eq!(last, want, "{rooms} rooms");
            // they left, one is still there
            for tick in 1000..1500 { last = e.add(tick as f64 * 20.0, 20.0, 0.1); }
            assert!(!last);
        }
    }
}
