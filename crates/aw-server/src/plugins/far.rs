//! Servers on the other side of the world: QQ Music (China) and JOOX (Asia). An answer takes 0.2 s when the connection
//! is there already; to open one takes three to four trips around the globe first, which is most of a second. So one
//! connection is opened when the server starts and kept open for as long as the source is in use.
//! Optional: AW_KEEP_WARM_MIN=30   how many minutes after the last link (or the start) the connection is still kept
//!                                 (0 = never; a link after a pause then takes up to a second longer).
use super::util;
use aw_engine::{cpushare, sources::soundcloud as sc};
use std::cell::Cell;
use std::sync::{mpsc::{channel, Sender}, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// after 28 s without a request the connections are still there, after 50 s they are gone
const EVERY: Duration = Duration::from_secs(25);

/// An answer takes 0.2 to 0.6 s. A connection over that distance now and then dies without a word, and it was 8 s before the
/// system gave it up: after this time the same is asked on a second one.
const LATE: Duration = Duration::from_millis(700);
/// the agent and its retries give up before that
const MOST: Duration = Duration::from_secs(90);

pub struct Far { door: &'static str, lines: usize, agent: OnceLock<ureq::Agent>, state: Mutex<State> }
struct State { used: Option<Instant>, kept: bool }

/// Err: what was set, when that is not a number
pub fn keep_for() -> Result<Duration, String> {
    match std::env::var("AW_KEEP_WARM_MIN") {
        Ok(v) if !v.trim().is_empty() => v.trim().parse::<u32>().map(|m| Duration::from_secs(m as u64 * 60)).map_err(|_| v),
        _ => Ok(Duration::from_secs(30 * 60)),
    }
}

impl Far {
    /// `door`: an address that costs the service next to nothing to answer; `lines`: how many connections to keep
    pub const fn new(door: &'static str, lines: usize) -> Far { Far { door, lines, agent: OnceLock::new(), state: Mutex::new(State { used: None, kept: false }) } }

    /// GET, as `util::get` does it, over the connection that is kept.
    pub fn get(&'static self, url: &str, headers: &'static [(&str, &str)]) -> Result<String, String> {
        let (a, url) = (self.take(false), url.to_string());
        first_of_two(LATE, MOST, move |tx| { let _ = tx.send(util::get(&a, &url, headers)); })
    }

    /// The start of an answer, up to where `enough` finds what it needs. The rest, which takes more trips, is read when
    /// nobody waits for it any more: the connection is of use again only then.
    pub fn get_start(&'static self, url: &str, enough: fn(&str) -> bool) -> Result<String, String> {
        let (a, url) = (self.take(false), url.to_string());
        first_of_two(LATE, MOST, move |tx| {
            let told = Cell::new(false);
            let all = util::get_and(&a, &url, &[], |r| util::start_of(r.into_reader(), &|b: &[u8]| {
                if !told.get() {
                    let text = String::from_utf8_lossy(b);
                    if enough(&text) { told.set(true); let _ = tx.send(Ok(text.into_owned())); }
                }
                false
            }));
            if !told.get() { let _ = tx.send(all); }
        })
    }

    /// The server starts: the first link should not have to wait for the connection either.
    pub fn open(&'static self) { self.take(true); }

    fn take(&'static self, now: bool) -> ureq::Agent {
        let agent = self.agent.get_or_init(|| sc::new_agent(20)).clone();
        let keep = keep_for().unwrap_or(Duration::ZERO);
        let first = {
            let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            s.used = Some(Instant::now());
            !keep.is_zero() && !std::mem::replace(&mut s.kept, true)
        };
        if first {
            let run = move || {
                if now { self.knock(); }
                while self.wanted(keep) { self.knock(); }
            };
            if std::thread::Builder::new().name("aw-far".into()).stack_size(256 << 10).spawn(run).is_err() {
                self.state.lock().unwrap_or_else(|p| p.into_inner()).kept = false;
            }
        }
        agent
    }

    /// waits for the next turn; false: nobody has used it for so long that it may go
    fn wanted(&self, keep: Duration) -> bool {
        std::thread::sleep(EVERY);
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        s.kept = s.used.is_some_and(|t| t.elapsed() < keep);
        s.kept
    }

    fn knock(&self) {
        let Some(a) = self.agent.get() else { return };
        // all at once, so that each takes a connection of its own; when that is dead, this leaves a new one
        std::thread::scope(|s| for _ in 0..self.lines {
            let (a, door) = (a.clone(), self.door);
            let _ = std::thread::Builder::new().name("aw-far".into()).stack_size(256 << 10).spawn_scoped(s, move || {
                cpushare::set_background();
                let _ = first_of_two(LATE, MOST, move |tx| { let _ = tx.send(util::get(&a, door, &[])); });
            });
        });
    }
}

/// Asks, and once more beside it when there is no answer after `late`: the first good one is taken. `ask` sends one answer,
/// and may have something left to do then. After `most` nobody waits any more.
pub(super) fn first_of_two<T: Send + 'static>(late: Duration, most: Duration, ask: impl Fn(&Sender<Result<T, String>>) + Clone + Send + 'static) -> Result<T, String> {
    let (t0, (tx, rx)) = (Instant::now(), channel());
    let quiet = cpushare::is_background();
    let send = || {
        let (ask, tx) = (ask.clone(), tx.clone());
        let run = move || { if quiet { cpushare::set_background(); } ask(&tx); };
        std::thread::Builder::new().name("aw-far-ask".into()).stack_size(512 << 10).spawn(run).is_ok()
    };
    if !send() { return Err("no thread for the request".into()); }
    // a no is an answer too: `get` has tried again already where that makes sense
    if let Ok(r) = rx.recv_timeout(late) { return r; }
    send();
    drop(tx);
    let mut last = Err("no answer".to_string());
    while let Ok(r) = rx.recv_timeout(most.saturating_sub(t0.elapsed())) {
        if r.is_ok() { return r; }
        last = r;
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::{AtomicU32, Ordering::SeqCst}, Arc};

    /// asks `first_of_two`; the n-th request (from 0) does what `what(n)` says: after how many ms, and which answer
    fn ask(what: fn(u32) -> (u64, Result<&'static str, &'static str>)) -> (Result<String, String>, u32, u128) {
        let n = Arc::new(AtomicU32::new(0));
        let (count, t) = (n.clone(), Instant::now());
        let r = first_of_two(Duration::from_millis(100), Duration::from_millis(1_500), move |tx| {
            let (ms, r) = what(count.fetch_add(1, SeqCst));
            std::thread::sleep(Duration::from_millis(ms));
            let _ = tx.send(r.map(str::to_string).map_err(str::to_string));
        });
        (r, n.load(SeqCst), t.elapsed().as_millis())
    }

    #[test]
    fn a_dead_connection_is_not_waited_for() {
        let (r, n, ms) = ask(|n| if n == 0 { (3_000, Err("timed out")) } else { (50, Ok("b")) });
        assert!(r == Ok("b".into()) && n == 2 && ms < 1_000, "{r:?} {n} {ms}");
        // the first one was only slow
        let (r, n, ms) = ask(|n| if n == 0 { (200, Ok("a")) } else { (3_000, Ok("b")) });
        assert!(r == Ok("a".into()) && n == 2 && ms < 1_000, "{r:?} {n} {ms}");
        // in time: asked once, also when it is a no
        assert_eq!((ask(|_| (0, Ok("a"))).0, ask(|_| (0, Ok("a"))).1), (Ok("a".into()), 1));
        assert_eq!((ask(|_| (0, Err("HTTP 404"))).0, ask(|_| (0, Err("HTTP 404"))).1), (Err("HTTP 404".into()), 1));
        // nobody answers
        let (r, n, ms) = ask(|_| (5_000, Ok("a")));
        assert!(r.is_err() && n == 2 && ms < 3_000, "{r:?} {n} {ms}");
        // both fail
        assert_eq!(ask(|_| (150, Err("HTTP 500"))).0, Err("HTTP 500".into()));
    }
}
