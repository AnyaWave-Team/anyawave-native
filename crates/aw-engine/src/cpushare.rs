//! Small hosts (a container with 0.1 CPU): who may use the processor, and when.
//!
//! Such a limit works in periods of 100 ms: once the process has used its 10 ms, ALL its threads stand still until the
//! next period, also the one that sends the audio. So the work that can wait has to leave something over. This module
//! keeps an account that grows with the share of the host and shrinks with everything the process uses:
//! * the threads that send audio, and whatever a user waits for, never ask
//! * a producer with half a second of audio or more in its buffer waits while the account is empty
//! * work in the background (is this upload the song?) waits until the account is half full
//!
//! With more rooms than the share is good for, Opus also gets by with less (`crowded`).
//! And all threads stay on one core (`stay_on_one_core`): the CPU caches then stay warm.
//! On a host with half a core or more nothing here does anything.
//!
//! AW_LIGHT=on is for a host of any size that has better things to do: it takes over what saves work and costs little
//! (`thrifty`), and nothing is slowed down.
//!
//! AW_MAX=on is the other way round: the best sound there is, whatever CPU time, memory and traffic it takes. Not on a
//! small host, and not together with AW_LIGHT=on.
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

pub fn is_on(v: &str) -> bool { matches!(v.trim().to_ascii_lowercase().as_str(), "on" | "1" | "true" | "yes") }

/// the light mode (AW_LIGHT=on)
pub fn light() -> bool {
    static L: OnceLock<bool> = OnceLock::new();
    *L.get_or_init(|| std::env::var("AW_LIGHT").is_ok_and(|v| is_on(&v)))
}

/// the max mode (AW_MAX=on): sound before everything else
pub fn max() -> bool {
    static M: OnceLock<bool> = OnceLock::new();
    *M.get_or_init(|| max_wanted() && !light() && !small())
}
/// it is asked for, which is not enough: see `max`
pub fn max_wanted() -> bool { std::env::var("AW_MAX").is_ok_and(|v| is_on(&v)) }

/// work that only might be of use is left out
pub fn thrifty() -> bool { small() || light() }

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

/// the smallest limit that `v1(folder)` / `v2(folder)` read from the control groups this process is in (`kind`: the v1 name)
#[cfg(target_os = "linux")]
fn smallest_limit(kind: &str, v1: impl Fn(&str) -> Option<f64>, v2: impl Fn(&str) -> Option<f64>) -> Option<f64> {
    let own = read("/proc/self/cgroup").unwrap_or_default();
    let mut found: Vec<f64> = Vec::new();
    for line in own.lines() {
        let mut f = line.splitn(3, ':');
        let (Some(_), Some(kinds), Some(path)) = (f.next(), f.next(), f.next()) else { continue };
        let old = kinds.split(',').any(|k| k == kind);
        if !old && !kinds.is_empty() { continue; }
        // a limit further up counts too
        let mut path = path.trim_end_matches('/');
        loop {
            found.extend(if old { v1(&format!("/sys/fs/cgroup/{kind}{path}")) } else { v2(&format!("/sys/fs/cgroup{path}")) });
            match path.rfind('/') { Some(i) => path = &path[..i], None => break }
        }
    }
    found.into_iter().reduce(f64::min)
}
#[cfg(target_os = "linux")]
fn read(p: &str) -> Option<String> { std::fs::read_to_string(p).ok() }

#[cfg(target_os = "linux")]
fn container_limit() -> Option<f64> {
    smallest_limit("cpu", |d| ratio(&read(&format!("{d}/cpu.cfs_quota_us"))?, &read(&format!("{d}/cpu.cfs_period_us"))?), |d| parse_v2(&read(&format!("{d}/cpu.max"))?))
}
#[cfg(not(target_os = "linux"))]
fn container_limit() -> Option<f64> { None }

/// memory of the container in bytes, None: no limit found
#[cfg(target_os = "linux")]
pub fn memory_limit() -> Option<u64> {
    let bytes = |f: String| read(&f)?.trim().parse::<f64>().ok();
    // v1 says "no limit" with a number near 2^63
    smallest_limit("memory", |d| bytes(format!("{d}/memory.limit_in_bytes")), |d| bytes(format!("{d}/memory.max"))).filter(|b| *b < 1e15).map(|b| b as u64)
}
#[cfg(not(target_os = "linux"))]
pub fn memory_limit() -> Option<u64> { None }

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
fn cpu_ms(clock: libc::clockid_t) -> f64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: a valid pointer to a value of ours
    unsafe { libc::clock_gettime(clock, &mut t); }
    t.tv_sec as f64 * 1000.0 + t.tv_nsec as f64 / 1e6
}
#[cfg(unix)]
fn process_ms() -> f64 { cpu_ms(libc::CLOCK_PROCESS_CPUTIME_ID) }
#[cfg(not(unix))]
fn process_ms() -> f64 { 0.0 }

/// processor time of this thread so far
#[cfg(unix)]
pub fn thread_ms() -> f64 { cpu_ms(libc::CLOCK_THREAD_CPUTIME_ID) }
#[cfg(not(unix))]
pub fn thread_ms() -> f64 { 0.0 }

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

// ------------------------------------------------------------------ one piece of work in each period
/// The limit is counted in periods of 100 ms. The writer of a song (songs.rs) does all it may do in one go at the start of
/// a period of our own, and leaves what the others need for the rest of it. In whatever 100 ms the limit is counted, there
/// is then one such piece only: the process does not come to a stand, and the CPU caches are filled once, not many times.
struct Periods { ms: f64, share: f64, begun: f64, used_at_begin: f64, used_at_stop: Option<f64>, others: f64, last: f64, piece: f64 }
const PERIOD_MS: f64 = 100.0;

impl Periods {
    fn new(cores: f64) -> Self { Self { ms: PERIOD_MS, share: cores * PERIOD_MS * 0.96, begun: 0.0, used_at_begin: 0.0, used_at_stop: None, others: cores * PERIOD_MS * 0.15, last: 0.0, piece: 0.0 } }
    /// None: go on; else how long until the next period. `part` of the share may be used, by all together.
    fn ask(&mut self, now: f64, used: f64, part: f64) -> Option<f64> {
        if now >= self.begun + self.ms {
            // what the others used after the writer had stopped: they will again
            if let Some(u) = self.used_at_stop.take() { self.others += ((used - u) / ((now - self.begun) / self.ms).max(1.0) - self.others) * 0.2; }
            self.begun = (now / self.ms).floor() * self.ms;
            self.used_at_begin = used;
        } else if self.used_at_stop.is_none() {
            // what the writer does between two questions
            self.piece += (used - self.last - self.piece) * 0.1;
        }
        self.last = used;
        // at least a part of the share, or nothing would ever get done
        let may = (self.share * part - 1.15 * self.others).max(self.share * 0.3);
        if used - self.used_at_begin + self.piece < may || used == self.used_at_begin { return None; }
        self.used_at_stop.get_or_insert(used);
        Some(self.begun + self.ms - now)
    }
}

/// what the writers leave alone while no song is about to run dry: a period that is used up stops the sound of all rooms
const CALM: f64 = 0.75;

/// Waits until this period, or the next, has something left for the writer of a song. `hurry`: all of it may be used.
pub fn work_in_one_go(hurry: bool) {
    static P: OnceLock<(Instant, Mutex<Periods>)> = OnceLock::new();
    let Some(cores) = limit().cores.filter(|_| small()) else { return };
    let (start, p) = P.get_or_init(|| (Instant::now(), Mutex::new(Periods::new(cores))));
    loop {
        let wait = { let mut p = p.lock().unwrap_or_else(|p| p.into_inner()); p.ask(start.elapsed().as_secs_f64() * 1000.0, process_ms(), if hurry { 1.0 } else { CALM }) };
        match wait { Some(ms) => std::thread::sleep(Duration::from_secs_f64(ms.max(1.0) / 1000.0)), None => return }
    }
}

/// This thread can wait: those that send audio are let onto the core at once.
pub fn step_back() {
    // SAFETY: changes the priority of the calling thread only; a failure changes nothing
    #[cfg(target_os = "linux")]
    if small() { unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10); } }
}

/// Is there less than half of what the account can hold? Then only what is needed now should be done.
pub fn is_short() -> bool { ask(0.5).is_some() }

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

/// more songs at the same time than a small host can encode with care?
pub fn crowded_with(songs: usize) -> bool { limit().cores.filter(|_| small()).is_some_and(|c| songs as f64 > c * ROOMS_PER_CORE) }

/// A producer is about to encode `ms` of audio. True: a small host has more rooms than it can encode with care.
pub fn crowded(ms: u32) -> bool {
    static E: OnceLock<(Instant, Mutex<Encoded>)> = OnceLock::new();
    let Some(cores) = limit().cores.filter(|_| small()) else { return false };
    let (start, e) = E.get_or_init(|| (Instant::now(), Mutex::new(Encoded { since_ms: 0.0, sum_ms: 0.0, crowded: false })));
    e.lock().unwrap_or_else(|p| p.into_inner()).add(start.elapsed().as_secs_f64() * 1000.0, ms as f64, cores)
}

// ------------------------------------------------------------------ one core
/// A core that others use this much (part of its time) is left, when another one is this much less busy.
const TOO_BUSY: f64 = 0.35;
const LESS_BUSY: f64 = 0.20;
const LOOK_EVERY: Duration = Duration::from_secs(4);

/// On a small host and in the light mode all threads stay on ONE core. A share of a tenth of a core is used up just as fast on several cores,
/// but what the CPU caches hold then has to be fetched again and again: with 20 rooms that is a quarter of all the work.
/// Call it before other threads are started (they stay where the thread that starts them is). A core that turns out to be
/// busy with other programs is left for a quieter one, and when one core is no longer enough (hundreds of rooms) others are
/// used too. AW_ONE_CORE=0 turns it off. The text is for the start-up log.
pub fn stay_on_one_core() -> Option<String> {
    if !thrifty() || std::env::var("AW_ONE_CORE").is_ok_and(|v| v.trim() == "0") { return None; }
    #[cfg(target_os = "linux")]
    return onecore::start();
    #[cfg(not(target_os = "linux"))]
    None
}

/// "cpu3 user nice system idle iowait irq softirq steal ..." -> core 3: (busy, all) since the start of the machine
fn parse_stat(text: &str) -> Vec<(usize, u64, u64)> {
    text.lines().filter_map(|l| {
        let mut f = l.strip_prefix("cpu")?.split_ascii_whitespace();
        let core = f.next()?.parse().ok()?;
        let v: Vec<u64> = f.take(8).filter_map(|x| x.parse().ok()).collect();
        let all: u64 = v.iter().sum();
        Some((core, all.saturating_sub(v.get(3)? + v.get(4).unwrap_or(&0)), all))
    }).collect()
}

/// Which core to go to, None: stay. `busy` = (core, part of the time it was busy), `ours` = what we used of `now`.
fn better_core(now: usize, ours: f64, busy: &[(usize, f64)]) -> Option<usize> {
    let others = busy.iter().find(|(c, _)| *c == now)?.1 - ours;
    let (core, b) = busy.iter().filter(|(c, _)| *c != now).copied().min_by(|a, b| a.1.total_cmp(&b.1))?;
    (others > TOO_BUSY && b < others - LESS_BUSY).then_some(core)
}

/// our cores are this busy, all in all, before another one is taken: work that waits for its turn is late audio
const FULL: f64 = 0.70;
/// one core is given back when the others would then be this busy with our work at most
const ROOMY: f64 = 0.50;

/// How many cores to use, from how many we have now, how much of a core we use (`ours`, 1.5 = one and a half) and how busy
/// those cores are on average, by anyone.
fn cores_needed(now: usize, ours: f64, busy: f64, most: usize) -> usize {
    // busy, but not with our work: more cores are no help (`better_core` is)
    if busy > FULL && ours > now as f64 * FULL / 2.0 { return if busy > 0.9 { now * 2 } else { now + 1 }.min(most.max(1)); }
    if now > 1 && ours < (now - 1) as f64 * ROOMY { now - 1 } else { now }
}

/// For a benchmark of the whole machine: while the answer lives all cores may be used.
pub fn all_cores() -> AllCores {
    #[cfg(target_os = "linux")]
    onecore::loose(true);
    AllCores(())
}
pub struct AllCores(());
impl Drop for AllCores {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        onecore::loose(false);
    }
}

#[cfg(target_os = "linux")]
mod onecore {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// the cores we may use at all; set once we keep to one of them
    static MAY: OnceLock<Vec<usize>> = OnceLock::new();
    /// benchmarks that are running
    static LOOSE: AtomicUsize = AtomicUsize::new(0);

    pub fn loose(on: bool) {
        // `watch` takes the cores back when the last one is over
        if on { LOOSE.fetch_add(1, SeqCst); } else { LOOSE.fetch_sub(1, SeqCst); }
        if let Some(all) = MAY.get().filter(|_| on) { go_to(all); }
    }

    fn allowed() -> Vec<usize> {
        // SAFETY: a zeroed cpu_set_t is an empty set; the pointer is to a value of ours
        unsafe {
            let mut s: libc::cpu_set_t = std::mem::zeroed();
            if libc::sched_getaffinity(0, std::mem::size_of_val(&s), &mut s) != 0 { return Vec::new(); }
            (0..libc::CPU_SETSIZE as usize).filter(|&c| libc::CPU_ISSET(c, &s)).collect()
        }
    }

    /// all threads of this process: to these cores
    fn go_to(cores: &[usize]) -> bool {
        // SAFETY: as above, only cores below CPU_SETSIZE are set
        let set = unsafe {
            let mut s: libc::cpu_set_t = std::mem::zeroed();
            for &c in cores { libc::CPU_SET(c, &mut s); }
            s
        };
        // twice: a thread may have been started by one that was still on the old core
        let mut ok = true;
        for _ in 0..2 {
            let Ok(d) = std::fs::read_dir("/proc/self/task") else { return false };
            for tid in d.flatten().filter_map(|e| e.file_name().to_str()?.parse::<libc::pid_t>().ok()) {
                // a thread that has ended meanwhile is no problem
                // SAFETY: only reads the set
                let r = unsafe { libc::sched_setaffinity(tid, std::mem::size_of_val(&set), &set) };
                ok &= r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            }
        }
        ok
    }

    fn stat() -> Vec<(usize, u64, u64)> { parse_stat(&std::fs::read_to_string("/proc/stat").unwrap_or_default()) }

    /// how busy the allowed cores were since `before`
    fn busy(before: &[(usize, u64, u64)], now: &[(usize, u64, u64)], allowed: &[usize]) -> Vec<(usize, f64)> {
        now.iter().filter(|n| allowed.contains(&n.0)).filter_map(|n| {
            let b = before.iter().find(|b| b.0 == n.0)?;
            let all = n.2.saturating_sub(b.2);
            (all > 0).then(|| (n.0, n.1.saturating_sub(b.1) as f64 / all as f64))
        }).collect()
    }

    pub fn start() -> Option<String> {
        let cores = allowed();
        if cores.len() < 2 { return None; }
        // only where it can be seen how busy the cores are (not in every sandbox), or we could not leave a busy one
        let before = stat();
        std::thread::sleep(Duration::from_millis(100));
        let core = busy(&before, &stat(), &cores).into_iter().min_by(|a, b| a.1.total_cmp(&b.1))?.0;
        if !go_to(&[core]) { go_to(&cores); return None; }
        let _ = MAY.set(cores.clone());
        let watch = std::thread::Builder::new().name("aw-core".into()).stack_size(256 << 10).spawn(move || watch(core, cores));
        if watch.is_err() { return None; }
        Some(format!("core {core} (AW_ONE_CORE=0 turns this off)"))
    }

    fn watch(core: usize, cores: Vec<usize>) {
        let (mut before, mut used, mut at) = (stat(), process_ms(), Instant::now());
        let mut on = vec![core];
        let (mut ours, mut was_loose) = (0.0, false);
        loop {
            // rooms can come quickly: look more often once there is much to do
            std::thread::sleep(if ours > FULL / 2.0 { LOOK_EVERY / 4 } else { LOOK_EVERY });
            let (now, u) = (stat(), process_ms());
            ours = (u - used) / (at.elapsed().as_secs_f64() * 1000.0);
            let b = busy(&before, &now, &cores);
            (before, used, at) = (now, u, Instant::now());
            if LOOSE.load(SeqCst) > 0 { was_loose = true; continue; }
            let mut to = on.clone();
            let mean = b.iter().filter(|(c, _)| on.contains(c)).map(|(_, b)| b).sum::<f64>() / on.len() as f64;
            let n = if small() { 1 } else { cores_needed(on.len(), ours, mean, cores.len()) };
            if n > on.len() {
                let mut free: Vec<_> = b.iter().filter(|(c, _)| !on.contains(c)).collect();
                free.sort_by(|a, b| a.1.total_cmp(&b.1));
                to.extend(free.iter().take(n - on.len()).map(|(c, _)| *c));
            } else if n < on.len() {
                to.truncate(n);
            } else if let (&[only], Some(c)) = (&on[..], better_core(on[0], ours, &b)) {
                tracing::debug!("core {only} is busy with other programs, going on on core {c}");
                to = vec![c];
            }
            if to == on && !was_loose { continue; }
            if to.len() != on.len() { tracing::debug!("{:.0} % of a core used, {:.0} % of ours busy: now on core(s) {to:?}", ours * 100.0, mean * 100.0); }
            if !go_to(&to) { tracing::warn!(easy = "", "could not go to core(s) {to:?}: using all cores again"); go_to(&cores); return; }
            (on, was_loose) = (to, false);
        }
    }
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
    fn more_cores_are_used_only_when_ours_are_full() {
        // a few rooms, also when others are busy
        assert_eq!([cores_needed(1, 0.05, 0.10, 6), cores_needed(1, 0.60, 0.65, 6), cores_needed(1, 0.05, 0.95, 6)], [1, 1, 1]);
        // 55 % of a core is ours, the rest is taken by others and by the network
        assert_eq!(cores_needed(1, 0.55, 0.80, 6), 2);
        // full: quickly, but not more than there are
        assert_eq!([cores_needed(1, 0.98, 1.0, 6), cores_needed(2, 1.9, 0.98, 6), cores_needed(4, 3.9, 0.98, 6), cores_needed(6, 5.9, 1.0, 6), cores_needed(1, 1.0, 1.0, 1)], [2, 4, 6, 6, 1]);
        // and back, without going to and fro
        assert_eq!([cores_needed(2, 0.75, 0.40, 6), cores_needed(2, 0.45, 0.25, 6), cores_needed(6, 0.1, 0.1, 6)], [2, 1, 5]);
        for n in 1..6 { let ours = n as f64 * FULL + 0.01; assert_eq!(cores_needed(n + 1, ours, ours / (n + 1) as f64, 6), n + 1, "{n}"); }
    }

    #[test]
    fn limits_are_read() {
        assert_eq!(parse_v2("10000 100000\n"), Some(0.1));
        assert_eq!(parse_v2("max 100000\n"), None);
        assert_eq!((parse_v2(""), parse_v2("0 100000"), ratio("-1\n", "100000\n")), (None, None, None));
        assert_eq!(ratio("50000\n", "100000\n"), Some(0.5));
    }

    #[test]
    fn a_busy_core_is_left_for_a_quiet_one() {
        let t = "cpu  9 9 9 9\ncpu0 10 0 10 70 10 0 0 0 0 0\ncpu12 50 0 0 50 0 0 0 0 0 0\nintr 5 5\n";
        assert_eq!(parse_stat(t), [(0, 20, 100), (12, 50, 100)]);
        assert!(parse_stat("").is_empty());
        let busy = [(0, 0.60), (1, 0.30), (2, 0.05)];
        assert_eq!(better_core(0, 0.10, &busy), Some(2));
        assert_eq!(better_core(0, 0.40, &busy), None, "most of it is our own work");
        assert_eq!(better_core(1, 0.10, &busy), None, "not busy enough to leave");
        assert_eq!(better_core(0, 0.0, &[(0, 0.60), (1, 0.55)]), None, "nowhere better");
        assert_eq!(better_core(7, 0.0, &busy), None);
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
    fn there_is_one_piece_of_work_in_every_period() {
      // 0.1 cores; the others need 0.02 of a core, evenly
      for (part, most, least) in [(1.0, 10.0, 0.065), (CALM, 7.8, 0.042)] {
        let (mut p, mut now, mut mine) = (Periods::new(0.1), 0.0f64, 0.0f64);
        let mut worked: Vec<(f64, f64)> = Vec::new();   // (at, ms)
        while now < 20_000.0 {
            match p.ask(now, mine + now * 0.02, part) { None => { worked.push((now, 0.5)); mine += 0.5; now += 0.5; } Some(d) => now += d.max(1.0) }
        }
        // whatever 100 ms are looked at: never more than the limit
        for from in (10_000..19_900).step_by(7) {
            let from = from as f64;
            let used: f64 = worked.iter().filter(|w| w.0 >= from && w.0 < from + 100.0).map(|w| w.1).sum::<f64>() + 2.0;
            assert!(used <= most, "{used} ms from {from} on");
        }
        assert!(mine / now > least, "{} of a core is used", mine / now);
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
