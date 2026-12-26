//! Several searches bring uploads that may be the song, several threads listen to them: all at once, because nearly all of
//! the time goes into waiting for servers. An upload is heard as soon as it is known. The first clear copy ends it.
//! A player that waits takes the best so far when its patience ends, and the rest is still heard for the next time.
//!
//! No thread is waited for: one that hangs on a silent server ends on its own, and what it finds then is not used.
use super::{resolve::Cand, soundcheck::{Found, Reference}};
use std::{
    collections::{HashSet, VecDeque},
    sync::{atomic::{AtomicBool, Ordering::Relaxed}, Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// what the uploads are compared with, and how long the song is
pub struct Rules { pub reference: Reference, pub len_ms: u64 }

/// Listens to one upload, until the deadline or the flag. Ok(None): it is not the song.
pub type Ear = fn(&Rules, &Cand, Instant, &AtomicBool) -> Result<Option<Found>, String>;

/// how long a player waits
#[derive(Clone, Copy)]
pub struct Patience {
    /// from then on any true copy will do, also when a better one may follow
    pub for_the_best: Duration,
    /// from then on the closest upload will do, or the match by name
    pub for_a_copy: Duration,
    /// nothing has been found by then: what the search by name says is the answer
    pub at_all: Duration,
}

pub struct Outcome {
    pub copy: Option<Found>,
    pub near: Option<Found>,
    pub heard: usize,
    /// too much could not be heard or searched to say that there is no true copy
    pub unsure: bool,
}

#[derive(Default)]
struct Inner {
    rules: Option<Arc<Rules>>,
    queue: VecDeque<Cand>,
    seen: HashSet<String>,
    searching: usize,
    search_failed: bool,
    hearing: usize,
    at_once: usize,
    heard: usize,
    failed: usize,
    copy: Option<Found>,
    near: Option<Found>,
    /// answer of the search by name
    named: Option<Result<String, String>>,
    /// nobody has to listen any more
    ended: bool,
    /// the verdict is where players look for it
    published: bool,
}

pub struct Contest { inner: Mutex<Inner>, changed: Condvar, stop: AtomicBool, ear: Ear, deadline: Instant }

/// A search that may still bring uploads. Without `done` (an error, a panic) it counts as failed.
pub struct Search { contest: Arc<Contest>, fine: bool }

impl Search {
    pub fn offer(&self, cands: &[Cand]) { self.contest.offer(cands); }
    pub fn done(mut self) { self.fine = true; }
}

impl Drop for Search {
    fn drop(&mut self) {
        let mut s = self.contest.lock();
        s.searching -= 1;
        s.search_failed |= !self.fine;
        self.contest.changed.notify_all();
    }
}

impl Contest {
    /// `at_once`: uploads heard at the same time
    pub fn new(ear: Ear, at_once: usize, budget: Duration) -> Arc<Self> {
        let inner = Inner { at_once, ..Default::default() };
        Arc::new(Self { inner: Mutex::new(inner), changed: Condvar::new(), stop: AtomicBool::new(false), ear, deadline: Instant::now() + budget })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> { self.inner.lock().unwrap_or_else(|p| p.into_inner()) }

    /// Announces a search. All must be announced before `outcome` is asked for, or by a search that is not over.
    pub fn search(self: &Arc<Self>) -> Search {
        self.lock().searching += 1;
        Search { contest: self.clone(), fine: false }
    }

    /// Uploads that may be the song, the likeliest first. Those already known are left out.
    fn offer(self: &Arc<Self>, cands: &[Cand]) {
        let mut s = self.lock();
        for c in cands { if s.seen.insert(c.url.clone()) { s.queue.push_back(c.clone()); } }
        self.listen(&mut s);
    }

    /// The preview is there: listening begins.
    pub fn begin(self: &Arc<Self>, rules: impl Into<Arc<Rules>>) {
        let mut s = self.lock();
        s.rules = Some(rules.into());
        self.listen(&mut s);
    }

    /// somebody waits now
    pub fn hurry(self: &Arc<Self>, at_once: usize) {
        let mut s = self.lock();
        s.at_once = s.at_once.max(at_once);
        self.listen(&mut s);
    }

    /// starts as many listeners as may be, each hears one upload after the other
    fn listen(self: &Arc<Self>, s: &mut Inner) {
        let Some(rules) = s.rules.clone() else { return };
        while !s.ended && s.hearing < s.at_once && !s.queue.is_empty() {
            let (me, rules, first) = (self.clone(), rules.clone(), s.queue.pop_front());
            let started = std::thread::Builder::new().name("aw-listen".to_string()).spawn(move || {
                super::soundcheck::be_nice();
                let mut next = first;
                while let Some(c) = next {
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (me.ear)(&rules, &c, me.deadline, &me.stop)));
                    next = me.heard(&c, r.unwrap_or_else(|_| Err("the comparison ended early".to_string())));
                }
            });
            if started.is_err() { s.failed += 1; s.heard += 1; return; }
            s.hearing += 1;
        }
    }

    /// takes note of a result and gives the listener its next upload
    fn heard(&self, c: &Cand, r: Result<Option<Found>, String>) -> Option<Cand> {
        let mut s = self.lock();
        s.heard += 1;
        match r {
            Ok(Some(f)) => {
                s.ended |= f.clear;
                let place = if f.copy { &mut s.copy } else { &mut s.near };
                if place.as_ref().is_none_or(|old| f.cost < old.cost) { *place = Some(f); }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::debug!("resolve: \"{}\" could not be compared: {e}", c.title);
                s.failed += 1;
            }
        }
        if s.ended { self.stop.store(true, Relaxed); }
        let next = if s.ended { None } else { s.queue.pop_front() };
        if next.is_none() { s.hearing -= 1; }
        self.changed.notify_all();
        next
    }

    /// Waits until a clear copy is found, everything is heard, or the time is over. Then the contest is closed.
    pub fn outcome(&self) -> Outcome {
        let mut s = self.lock();
        while !s.ended && (s.searching > 0 || s.hearing > 0 || !s.queue.is_empty()) {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() { break; }
            s = self.changed.wait_timeout(s, left).unwrap_or_else(|p| p.into_inner()).0;
        }
        s.ended = true;
        self.stop.store(true, Relaxed);
        // what is still going on has not been heard
        let (open, all) = (s.hearing + s.queue.len(), s.heard + s.hearing + s.queue.len());
        s.queue.clear();
        Outcome { copy: s.copy.clone(), near: s.near.clone(), heard: s.heard, unsure: s.search_failed || s.searching > 0 || (s.failed + open) * 2 > all }
    }

    /// The verdict is in the cache, or there will be none.
    pub fn publish(&self) {
        let mut s = self.lock();
        (s.ended, s.published) = (true, true);
        self.stop.store(true, Relaxed);
        self.changed.notify_all();
    }

    pub fn set_named(&self, r: Result<String, String>) {
        self.lock().named = Some(r);
        self.changed.notify_all();
    }

    /// the answer of the search by name, waits for it
    pub fn named(&self) -> Result<String, String> {
        let s = self.changed.wait_while(self.lock(), |s| s.named.is_none()).unwrap_or_else(|p| p.into_inner());
        s.named.clone().unwrap_or_else(|| Err("resolve: the search ended early".to_string()))
    }

    /// Waits for the verdict as long as `p` allows. None: it is there, or nothing better than the match by name will
    /// come. Some: the best so far.
    pub fn best_in_time(&self, since: Instant, p: Patience) -> Option<Found> {
        let mut s = self.lock();
        loop {
            if s.published { return None; }
            let t = since.elapsed();
            if t >= p.for_the_best { if let Some(c) = &s.copy { return Some(c.clone()); } }
            if t >= p.for_a_copy {
                if let Some(c) = &s.near { return Some(c.clone()); }
                if matches!(s.named, Some(Ok(_))) { return None; }
            }
            if t >= p.at_all { return None; }
            let until = [p.for_the_best, p.for_a_copy, p.at_all].into_iter().find(|d| *d > t).unwrap_or(p.at_all);
            s = self.changed.wait_timeout(s, until - t).unwrap_or_else(|p| p.into_inner()).0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn cand(url: &str) -> Cand { Cand { title: url.into(), author: String::new(), duration_ms: 0, preview_only: false, url: url.into(), doubtful: false } }

    /// "copy 100 0.05": after 100 ms a copy at this distance; also "near", "other" and "error"
    fn ear(_: &Rules, c: &Cand, deadline: Instant, stop: &AtomicBool) -> Result<Option<Found>, String> {
        let f: Vec<&str> = c.url.split(' ').collect();
        let until = Instant::now() + MS(f[1].parse().unwrap());
        while Instant::now() < until {
            if stop.load(Relaxed) || Instant::now() > deadline { return Err("stopped".into()); }
            std::thread::sleep(MS(2));
        }
        let cost = || f[2].parse::<f32>().unwrap();
        match f[0] {
            "copy" | "near" => Ok(Some(Found { cost: cost(), distance: cost(), url: c.url.clone(), title: c.url.clone(), lead_ms: 0, copy: f[0] == "copy", clear: f[0] == "copy" && cost() < 0.1 })),
            "other" => Ok(None),
            _ => Err("no".into()),
        }
    }

    fn run(at_once: usize, urls: &[&str]) -> Arc<Contest> {
        let c = Contest::new(ear, at_once, MS(400));
        let search = c.search();
        search.offer(&urls.iter().map(|u| cand(u)).collect::<Vec<_>>());
        search.done();
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        c
    }

    fn url(f: Option<Found>) -> Option<String> { f.map(|f| f.url) }

    #[test]
    fn a_clear_copy_ends_it_and_nobody_is_waited_for() {
        let t = Instant::now();
        let o = run(9, &["other 10", "copy 30 0.15", "copy 60 0.05", "copy 5000 0.01", "error 20"]).outcome();
        assert_eq!(url(o.copy).as_deref(), Some("copy 60 0.05"));
        assert!(t.elapsed() < MS(200), "{:?}", t.elapsed());
    }

    #[test]
    fn the_best_of_all_counts_when_none_is_clear() {
        let o = run(2, &["near 5 0.30", "copy 20 0.19", "copy 20 0.15", "near 5 0.25", "copy 5 0.18", "error 1", "other 1"]).outcome();
        assert_eq!((url(o.copy).as_deref(), url(o.near).as_deref()), (Some("copy 20 0.15"), Some("near 5 0.25")));
        assert_eq!((o.heard, o.unsure), (7, false));
    }

    #[test]
    fn it_is_not_sure_when_too_much_was_not_heard() {
        assert!(run(9, &["error 1 a", "error 1 b", "other 1"]).outcome().unsure);
        assert!(!run(9, &["error 1", "other 1 a", "other 1 b"]).outcome().unsure);
        let t = Instant::now();
        assert!(run(9, &["other 9000 a", "other 9000 b", "other 1"]).outcome().unsure, "still hanging at the deadline");
        assert!(t.elapsed() < MS(700));
        let c = run(9, &["other 1"]);
        drop(c.search());
        assert!(c.outcome().unsure, "a search that failed");
        assert!(!run(9, &[]).outcome().unsure, "nothing was found: that is certain");
    }

    #[test]
    fn an_upload_is_heard_once_and_also_when_it_comes_late() {
        let c = run(9, &["other 1", "other 1"]);
        let late = c.search();
        let c2 = c.clone();
        std::thread::spawn(move || { std::thread::sleep(MS(50)); late.offer(&[cand("other 1"), cand("copy 10 0.05")]); late.done(); drop(c2); });
        let o = c.outcome();
        assert_eq!((url(o.copy).as_deref(), o.heard), (Some("copy 10 0.05"), 2));
    }

    #[test]
    fn a_player_takes_what_is_there_when_its_patience_ends() {
        let p = Patience { for_the_best: MS(60), for_a_copy: MS(120), at_all: MS(200) };
        let wait = |c: &Contest| { let t = Instant::now(); (url(c.best_in_time(t, p)), t.elapsed().as_millis() / 10 * 10) };
        let c = run(9, &["copy 10 0.15", "other 300"]);
        let (u, ms) = wait(&c);
        assert!(u.as_deref() == Some("copy 10 0.15") && (60..110).contains(&ms), "{u:?} {ms}");
        let c = run(9, &["copy 90 0.15", "near 10 0.3", "other 300"]);
        let (u, ms) = wait(&c);
        assert!(u.as_deref() == Some("copy 90 0.15") && (90..120).contains(&ms), "{u:?} {ms}");
        let c = run(9, &["near 10 0.3", "other 300"]);
        let (u, ms) = wait(&c);
        assert!(u.as_deref() == Some("near 10 0.3") && (120..170).contains(&ms), "{u:?} {ms}");
        // only the name is known
        let c = run(9, &["other 300"]);
        c.set_named(Ok("https://name".into()));
        let (u, ms) = wait(&c);
        assert!(u.is_none() && (120..170).contains(&ms), "{u:?} {ms}");
        assert_eq!(c.named(), Ok("https://name".into()));
        // nothing at all
        let c = run(9, &["other 300"]);
        c.set_named(Err("no match".into()));
        let (u, ms) = wait(&c);
        assert!(u.is_none() && (200..260).contains(&ms), "{u:?} {ms}");
        // settled: no waiting
        c.publish();
        assert!(wait(&c).1 < 30);
    }

    #[test]
    fn who_hurries_gets_more_listeners() {
        let all = (0..8).map(|i| format!("other 100 {i}")).collect::<Vec<_>>();
        let c = run(1, &all.iter().map(String::as_str).collect::<Vec<_>>());
        c.hurry(8);
        let t = Instant::now();
        assert_eq!(c.outcome().heard, 8);
        assert!(t.elapsed() < MS(250), "{:?}", t.elapsed());
    }
}
