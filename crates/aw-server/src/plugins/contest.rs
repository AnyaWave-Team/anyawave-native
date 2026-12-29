//! Several searches bring uploads that may be the song, several threads listen to them: all at once, because nearly all of
//! the time goes into waiting for servers. An upload is heard as soon as it is known. The first clear copy ends it.
//! (One of low quality does not: a few others are still heard, there may be a better one.)
//! A player that waits takes the best so far when its patience ends, and the rest is still heard for the next time.
//!
//! No thread is waited for: one that hangs on a silent server ends on its own, and what it finds then is not used.
use super::{archive, resolve::Cand, soundcheck::{Found, Reference}};
use aw_engine::cpushare;
use std::{
    cmp::Ordering::{Equal, Greater, Less},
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
    /// the same while the extra source still has something: its files take longer to come
    pub for_the_extra: Duration,
    /// nothing has been found by then: what the search by name says is the answer
    pub at_all: Duration,
}

pub struct Outcome {
    pub copy: Option<Found>,
    pub near: Option<Found>,
    pub heard: usize,
    /// too much could not be heard or searched to say that there is no true copy
    pub unsure: bool,
    /// the same for the extra source
    pub extra_unsure: bool,
}

#[derive(Default)]
struct Inner {
    rules: Option<Arc<Rules>>,
    queue: [VecDeque<Cand>; 2],
    /// uploads at another speed: they take the most work, and one at the right speed is better
    last: VecDeque<Cand>,
    /// link and speed
    seen: HashSet<(String, u64)>,
    /// searches going on, listeners, and what failed: [the usual sources, the extra one]
    searching: [usize; 2],
    search_failed: [bool; 2],
    hearing: [usize; 2],
    /// a player waits
    hurried: bool,
    at_once: usize,
    heard: [usize; 2],
    failed: [usize; 2],
    copy: Option<Found>,
    near: Option<Found>,
    /// there is a clear copy, but of low quality: so many others are still listened to
    spare: Option<usize>,
    /// how low it is: only what is better than that is still of use
    bar: u8,
    /// links of uploads that were heard and are not the song
    refused: HashSet<String>,
    /// answer of the search by name
    named: Option<Result<String, String>>,
    /// nobody has to listen any more
    ended: bool,
    /// the verdict is where players look for it
    published: bool,
}

/// how many others are heard when the clear copy is one of low quality
const SPARE: usize = 5;
/// the same in the max mode
const SPARE_MAX: usize = 10;
/// A copy of low quality has to be closer to the song than another one by this much (see `soundcheck::cost`)
const LOW_COST: f32 = 0.04;

fn better(f: &Found, old: &Found) -> bool {
    match f.low.cmp(&old.low) {
        Less => f.clear || f.cost < old.cost + LOW_COST,
        Greater => !old.clear && f.cost + LOW_COST < old.cost,
        Equal => f.cost < old.cost,
    }
}

impl Inner {
    fn next(&mut self) -> Option<Cand> {
        if self.spare == Some(0) { for q in &mut self.queue { q.clear(); } }
        let usual = self.queue[1].pop_front().or_else(|| self.queue[0].pop_front());
        // the last ones when no others can come, or when nothing has the name of the song
        let turn = self.searching[0] == 0 || matches!(self.named, Some(Err(_)));
        if self.copy.is_some() { self.last.clear(); }
        let next = if usual.is_none() && turn { self.last.pop_front() } else { usual };
        if let (Some(_), Some(n)) = (&next, &mut self.spare) { *n -= 1; }
        next
    }
    /// uploads of a kind that nobody has listened to yet
    fn waiting(&self, kind: usize) -> usize { self.queue[kind].len() + if kind == 0 { self.last.len() } else { 0 } }
}

/// more listeners for the files of the extra source, while a player waits
const EXTRA_LISTENERS: usize = 4;

pub struct Contest { inner: Mutex<Inner>, changed: Condvar, stop: AtomicBool, ear: Ear, deadline: Instant }

/// A search that may still bring uploads. Without `done` (an error, a panic) it counts as failed.
pub struct Search { contest: Arc<Contest>, fine: bool, kind: usize }

/// the extra source is the Internet Archive
fn kind(c: &Cand) -> usize { usize::from(c.url.starts_with(archive::FILES)) }

impl Search {
    pub fn offer(&self, cands: &[Cand]) { self.contest.offer(cands); }
    pub fn done(mut self) { self.fine = true; }
}

impl Drop for Search {
    fn drop(&mut self) {
        let mut s = self.contest.lock();
        s.searching[self.kind] -= 1;
        s.search_failed[self.kind] |= !self.fine;
        self.contest.changed.notify_all();
        self.contest.listen(&mut s);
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
    pub fn search(self: &Arc<Self>) -> Search { self.new_search(0) }
    /// The same in the extra source. When it fails that says little about the others.
    pub fn extra_search(self: &Arc<Self>) -> Search { self.new_search(1) }

    fn new_search(self: &Arc<Self>, kind: usize) -> Search {
        self.lock().searching[kind] += 1;
        Search { contest: self.clone(), fine: false, kind }
    }

    /// Waits until the extra source is needed: a player waits, nothing was found by name, or all the rest was heard. false:
    /// it is not, there is a copy at the right speed. (The max mode asks for a better one too.)
    pub fn needs_more(&self) -> bool {
        let mut s = self.lock();
        loop {
            if s.ended { return false; }
            let all = s.rules.is_some() && s.searching[0] == 0 && s.hearing[0] == 0 && s.waiting(0) == 0;
            if all || s.hurried || matches!(s.named, Some(Err(_))) { return s.copy.as_ref().is_none_or(|c| c.respeeded || (c.low > 0 && cpushare::max())); }
            s = self.changed.wait(s).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// how long the song is, once that is known
    pub fn len_ms(&self) -> Option<u64> { self.lock().rules.as_ref().map(|r| r.len_ms) }

    /// nobody has to search or listen any more
    pub fn over(&self) -> bool { self.lock().ended }

    /// Uploads that may be the song, the likeliest first. Those already known are left out.
    fn offer(self: &Arc<Self>, cands: &[Cand]) {
        let mut s = self.lock();
        for c in cands { if !(s.spare.is_some() && c.low >= s.bar) && s.seen.insert((c.url.clone(), c.speed.to_bits())) { if c.speed != 1.0 { s.last.push_back(c.clone()) } else { s.queue[kind(c)].push_back(c.clone()) } } }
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
        s.hurried = true;
        self.changed.notify_all();
        self.listen(&mut s);
    }

    /// starts as many listeners as may be, each hears one upload after the other
    fn listen(self: &Arc<Self>, s: &mut Inner) {
        let Some(rules) = s.rules.clone() else { return };
        loop {
            // the others are often still being heard when the files of the extra source come
            let most = s.at_once + if s.hurried && !s.queue[1].is_empty() { EXTRA_LISTENERS } else { 0 };
            if s.ended || s.hearing[0] + s.hearing[1] >= most { return; }
            let Some(first) = s.next() else { return };
            let (me, rules, k) = (self.clone(), rules.clone(), kind(&first));
            let started = std::thread::Builder::new().name("aw-listen".to_string()).spawn(move || {
                super::soundcheck::be_nice();
                let mut next = Some(first);
                while let Some(c) = next {
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (me.ear)(&rules, &c, me.deadline, &me.stop)));
                    next = me.heard(&c, r.unwrap_or_else(|_| Err("the comparison ended early".to_string())));
                }
            });
            if started.is_err() { s.failed[k] += 1; s.heard[k] += 1; return; }
            s.hearing[k] += 1;
        }
    }

    /// takes note of a result and gives the listener its next upload
    fn heard(&self, c: &Cand, r: Result<Option<Found>, String>) -> Option<Cand> {
        let (mut s, k) = (self.lock(), kind(c));
        s.heard[k] += 1;
        s.hearing[k] -= 1;
        match r {
            Ok(Some(f)) => {
                s.ended |= f.clear && f.low == 0;
                if f.clear && f.low > 0 && (s.spare.is_none() || f.low < s.bar) {
                    s.spare.get_or_insert(if cpushare::max() { SPARE_MAX } else { SPARE });
                    s.bar = f.low;
                    for q in &mut s.queue { q.retain(|c| c.low < f.low); }
                }
                let place = if f.copy { &mut s.copy } else { &mut s.near };
                if place.as_ref().is_none_or(|old| better(&f, old)) { *place = Some(f); }
            }
            Ok(None) => if c.speed == 1.0 { s.refused.insert(c.url.clone()); },
            Err(e) => {
                tracing::debug!("resolve: \"{}\" could not be compared: {e}", c.title);
                s.failed[k] += 1;
            }
        }
        if s.ended { self.stop.store(true, Relaxed); }
        let next = if s.ended { None } else { s.next() };
        if let Some(n) = &next { s.hearing[kind(n)] += 1; }
        self.changed.notify_all();
        next
    }

    /// Waits until a clear copy is found, everything is heard, or the time is over. Then the contest is closed.
    pub fn outcome(&self) -> Outcome {
        let mut s = self.lock();
        while !s.ended && (s.searching != [0, 0] || s.hearing != [0, 0] || s.waiting(0) + s.waiting(1) > 0) {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() { break; }
            s = self.changed.wait_timeout(s, left).unwrap_or_else(|p| p.into_inner()).0;
        }
        s.ended = true;
        self.stop.store(true, Relaxed);
        // what is still going on has not been heard
        let unsure = [0, 1].map(|k| {
            let open = s.hearing[k] + s.waiting(k);
            // one file of the extra source that did not come in time may have been the one: asking again soon is cheap
            let most = if k == 1 { 0 } else { (s.heard[k] + open) / 2 };
            s.search_failed[k] || s.searching[k] > 0 || s.failed[k] + open > most
        });
        s.queue = Default::default();
        s.last.clear();
        self.changed.notify_all();
        Outcome { copy: s.copy.clone(), near: s.near.clone(), heard: s.heard[0] + s.heard[1], unsure: unsure[0], extra_unsure: unsure[1] }
    }

    /// The verdict is in the cache, or there will be none.
    pub fn publish(&self) {
        let mut s = self.lock();
        (s.ended, s.published) = (true, true);
        self.stop.store(true, Relaxed);
        self.changed.notify_all();
    }

    pub fn set_named(self: &Arc<Self>, r: Result<String, String>) {
        let mut s = self.lock();
        s.named = Some(r);
        self.changed.notify_all();
        self.listen(&mut s);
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
            // one whose speed was changed gives way to what is being heard right now
            let better_may_come = s.hearing != [0, 0] && t < p.for_a_copy;
            if t >= p.for_the_best { if let Some(c) = s.copy.as_ref().filter(|c| !c.respeeded || !better_may_come) { return Some(c.clone()); } }
            let more = s.searching[1] > 0 || s.hearing[1] > 0 || !s.queue[1].is_empty();
            if t >= if more { p.for_the_extra } else { p.for_a_copy } {
                if let Some(c) = &s.near { return Some(c.clone()); }
                // Known not to be the song: the others get a little longer.
                let wrong = matches!(&s.named, Some(Ok(u)) if s.refused.contains(u)) && s.hearing[0] + s.waiting(0) > 0 && t < p.for_the_extra;
                if matches!(s.named, Some(Ok(_))) && !wrong { return None; }
            }
            if t >= p.at_all { return None; }
            let until = [p.for_the_best, p.for_a_copy, p.for_the_extra, p.at_all].into_iter().find(|d| *d > t).unwrap_or(p.at_all);
            s = self.changed.wait_timeout(s, until - t).unwrap_or_else(|p| p.into_inner()).0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    fn cand(url: &str) -> Cand { Cand { title: url.into(), author: String::new(), duration_ms: 0, preview_only: false, url: url.into(), doubtful: false, speed: 1.0, bytes: 0, low: 0 } }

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
            "copy" | "near" => Ok(Some(Found { cost: cost(), distance: cost(), url: c.url.clone(), title: c.url.clone(), lead_ms: 0, copy: f[0] == "copy", clear: f[0] == "copy" && cost() < 0.1, respeeded: c.speed != 1.0, low: c.low })),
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
    fn the_better_the_copy_the_less_is_still_heard() {
        // the max mode: 2 = 96 kbit/s, 1 = what most uploads have, 0 = as good as it gets
        let run = |urls: &[(&str, u8)]| {
            let c = Contest::new(ear, 1, MS(3_000));
            let search = c.search();
            search.offer(&urls.iter().map(|(u, low)| Cand { low: *low, ..cand(u) }).collect::<Vec<_>>());
            search.done();
            c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
            c.outcome()
        };
        let o = run(&[("copy 1 0.01", 2), ("copy 1 0.02", 2), ("copy 1 0.03", 1), ("copy 1 0.04", 1), ("copy 1 0.05", 0), ("copy 1 0.001", 0)]);
        assert_eq!((o.copy.unwrap().url.as_str(), o.heard), ("copy 1 0.05", 3), "one of each, and the best ends it");
        let o = run(&[("copy 1 0.03", 1), ("copy 1 0.01", 2), ("other 1", 0)]);
        assert_eq!((o.copy.unwrap().url.as_str(), o.heard), ("copy 1 0.03", 2), "nothing better came");
    }

    #[test]
    fn a_copy_of_low_quality_is_taken_only_when_there_is_no_better_one() {
        let run = |low: &[&str], urls: &[&str]| {
            let c = Contest::new(ear, 1, MS(1500));
            let search = c.search();
            search.offer(&urls.iter().map(|u| Cand { low: low.contains(u) as u8, ..cand(u) }).collect::<Vec<_>>());
            search.done();
            c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
            let o = c.outcome();
            (url(o.copy).unwrap(), o.heard)
        };
        let l = "copy 5 0.02";
        assert_eq!(run(&[l], &[l, "other 5", "copy 5 0.09", "copy 5 0.01"]), ("copy 5 0.09".into(), 3), "a clear one ends it");
        assert_eq!(run(&[l], &[l, "copy 5 0.12"]), (l.into(), 2), "not at the price of a worse match");
        assert_eq!(run(&["copy 5 0.11"], &["copy 5 0.11", "copy 5 0.13"]), ("copy 5 0.13".into(), 2));
        assert_eq!(run(&["copy 6 0.11"], &["copy 5 0.13", "copy 6 0.11"]), ("copy 5 0.13".into(), 2));
        // others of low quality are not heard any more, and only so many of the rest
        assert_eq!(run(&[l, "copy 5 0.03"], &[l, "copy 5 0.03", "other 1", "other 2", "other 3", "other 4", "other 5", "other 6", "other 7"]), (l.into(), 1 + SPARE));
        // a player does not wait for a better one for longer than for any other
        let c = Contest::new(ear, 1, MS(1500));
        c.set_named(Ok("by name".into()));
        let search = c.search();
        search.offer(&[Cand { low: 1, ..cand(l) }, cand("copy 900 0.01")]);
        search.done();
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        let t = Instant::now();
        let p = Patience { for_the_best: MS(60), for_a_copy: MS(300), for_the_extra: MS(300), at_all: MS(1000) };
        assert_eq!(url(c.best_in_time(t, p)).as_deref(), Some(l));
        assert!(t.elapsed() < MS(300), "{:?}", t.elapsed());
        assert_eq!(url(c.outcome().copy).as_deref(), Some("copy 900 0.01"), "for the next time");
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
        let p = Patience { for_the_best: MS(60), for_a_copy: MS(120), for_the_extra: MS(160), at_all: MS(200) };
        let wait = |c: &Contest| { let t = Instant::now(); (url(c.best_in_time(t, p)), t.elapsed().as_millis() / 10 * 10) };
        let c = run(9, &["copy 10 0.15", "other 300"]);
        let (u, ms) = wait(&c);
        assert!(u.as_deref() == Some("copy 10 0.15") && (60..110).contains(&ms), "{u:?} {ms}");
        let c = run(9, &["copy 90 0.15", "near 10 0.3", "other 300"]);
        let (u, ms) = wait(&c);
        // (the copy began a moment before the clock did: 89 ms count as 80)
        assert!(u.as_deref() == Some("copy 90 0.15") && (80..120).contains(&ms), "{u:?} {ms}");
        let c = run(9, &["near 10 0.3", "other 300"]);
        let (u, ms) = wait(&c);
        assert!(u.as_deref() == Some("near 10 0.3") && (120..170).contains(&ms), "{u:?} {ms}");
        // only the name is known
        let c = run(9, &["other 300"]);
        c.set_named(Ok("https://name".into()));
        let (u, ms) = wait(&c);
        assert!(u.is_none() && (120..170).contains(&ms), "{u:?} {ms}");
        assert_eq!(c.named(), Ok("https://name".into()));
        // the match by name was heard and is another song: the others may take until the extra source would be given up
        let c = run(9, &["other 10", "near 135 0.3"]);
        c.set_named(Ok("other 10".into()));
        let (u, ms) = wait(&c);
        assert!(u.as_deref() == Some("near 135 0.3") && (130..160).contains(&ms), "{u:?} {ms}");
        let c = run(9, &["other 10", "other 300"]);
        c.set_named(Ok("other 10".into()));
        let (u, ms) = wait(&c);
        assert!(u.is_none() && (160..200).contains(&ms), "{u:?} {ms}");
        let c = run(9, &["other 10", "other 60"]);
        c.set_named(Ok("other 10".into()));
        assert!((120..160).contains(&wait(&c).1), "nothing else to wait for");
        // the extra source is still at it
        let (c, s) = run_any(&["near 10 0.3"], true);
        s.offer(&[extra("other 300")]);
        let (u, ms) = wait(&c);
        assert!(u.as_deref() == Some("near 10 0.3") && (160..200).contains(&ms), "{u:?} {ms}");
        // nothing at all
        let c = run(9, &["other 300"]);
        c.set_named(Err("no match".into()));
        let (u, ms) = wait(&c);
        assert!(u.is_none() && (200..260).contains(&ms), "{u:?} {ms}");
        // settled: no waiting
        c.publish();
        assert!(wait(&c).1 < 30);
    }

    fn extra(url: &str) -> Cand { let c = cand(&format!("{}x {url}", archive::FILES)); Cand { title: url.into(), ..c } }
    /// `ear` for both kinds
    fn any_ear(r: &Rules, c: &Cand, deadline: Instant, stop: &AtomicBool) -> Result<Option<Found>, String> {
        ear(r, &cand(c.url.split_once("x ").filter(|(a, _)| *a == archive::FILES).map_or(c.url.as_str(), |(_, b)| b)), deadline, stop)
    }
    fn run_any(urls: &[&str], hurried: bool) -> (Arc<Contest>, Search) {
        let c = Contest::new(any_ear, 9, MS(400));
        if hurried { c.hurry(0); }
        let (search, more) = (c.search(), c.extra_search());
        search.offer(&urls.iter().map(|u| cand(u)).collect::<Vec<_>>());
        search.done();
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        (c, more)
    }

    #[test]
    fn the_extra_source_waits_until_it_is_needed() {
        let asked = |c: &Contest| { let t = Instant::now(); (c.needs_more(), t.elapsed().as_millis() / 10 * 10) };
        let (c, _s) = run_any(&["other 80", "near 20 0.3"], false);
        let (yes, ms) = asked(&c);
        // the clock starts a little after the listening
        assert!(yes && (60..130).contains(&ms), "after the rest: {ms}");
        let (c, _s) = run_any(&["other 80"], true);
        assert!(asked(&c).1 < 30, "a player waits");
        let (c, _s) = run_any(&["other 80"], false);
        c.set_named(Err("nothing".into()));
        let (yes, ms) = asked(&c);
        assert!(yes && ms < 30, "nothing to play: {ms}");
        for d in ["0.05", "0.15"] {
            let (c, _s) = run_any(&[&format!("copy 20 {d}"), "other 40"], false);
            assert!(!asked(&c).0, "there is a copy");
        }
    }

    #[test]
    fn what_the_extra_source_has_counts_but_not_its_trouble() {
        let (c, s) = run_any(&["other 10"], false);
        s.offer(&[extra("other 5"), extra("copy 20 0.15")]);
        s.done();
        let o = c.outcome();
        assert!(o.copy.is_some() && o.heard == 3 && !o.unsure && !o.extra_unsure);
        let (c, s) = run_any(&["other 10"], false);
        s.offer(&[extra("error 5"), extra("error 6")]);
        s.done();
        let o = c.outcome();
        assert!(!o.unsure && o.extra_unsure, "its files could not be read");
        let (c, s) = run_any(&["other 10"], false);
        s.offer(&[extra("other 5"), extra("other 6"), extra("other 9000")]);
        s.done();
        let o = c.outcome();
        assert!(!o.unsure && o.extra_unsure, "one did not come in time");
        let (c, s) = run_any(&["other 10"], false);
        s.offer(&[extra("other 5"), extra("other 6")]);
        s.done();
        assert!(!c.outcome().extra_unsure, "all heard");
        let (c, s) = run_any(&["other 10"], false);
        drop(s);
        let o = c.outcome();
        assert!(!o.unsure && o.extra_unsure, "it did not answer");
        let (c, s) = run_any(&["error 10", "error 11"], false);
        s.done();
        let o = c.outcome();
        assert!(o.unsure && !o.extra_unsure);
    }

    #[test]
    fn uploads_at_another_speed_come_last() {
        let slowed = |u: &str| Cand { speed: 1.1, ..cand(u) };
        // the usual ones have a clear copy: nobody listens to the other
        let c = Contest::new(ear, 1, MS(400));
        let s = c.search();
        s.offer(&[slowed("copy 5 0.30"), cand("other 20"), cand("copy 20 0.05")]);
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        s.done();
        let o = c.outcome();
        assert_eq!((url(o.copy).as_deref(), o.heard), (Some("copy 20 0.05"), 2));
        // one that is not beyond doubt will do as well
        let c = Contest::new(ear, 1, MS(400));
        let s = c.search();
        s.offer(&[slowed("copy 5 0.01"), cand("copy 5 0.15")]);
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        s.done();
        assert_eq!(c.outcome().heard, 1);
        // a player takes it, but not while one that may be better is being heard
        let p = Patience { for_the_best: MS(30), for_a_copy: MS(120), for_the_extra: MS(160), at_all: MS(200) };
        for (other, least, most) in [("other 80", 80, 115), ("other 300", 120, 155)] {
            let c = Contest::new(ear, 9, MS(400));
            let s = c.search();
            s.offer(&[slowed("copy 5 0.30"), cand(other)]);
            c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
            let t = Instant::now();
            s.done();
            assert_eq!(url(c.best_in_time(t, p)).as_deref(), Some("copy 5 0.30"));
            assert!((least..most).contains(&t.elapsed().as_millis()), "{other}: {:?}", t.elapsed());
            assert!(c.needs_more(), "the extra source may have a better one");
        }
        // while more may come it waits, then it is heard
        let c = Contest::new(ear, 9, MS(400));
        let s = c.search();
        s.offer(&[slowed("copy 5 0.30"), cand("other 5")]);
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        std::thread::sleep(MS(60));
        assert!(c.lock().copy.is_none());
        s.done();
        assert_eq!(url(c.outcome().copy).as_deref(), Some("copy 5 0.30"));
        // nothing has the name of the song: at once
        let c = Contest::new(ear, 9, MS(400));
        let s = c.search();
        s.offer(&[slowed("copy 5 0.30")]);
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        c.set_named(Err("no match".into()));
        std::thread::sleep(MS(60));
        assert!(c.lock().copy.is_some());
        drop(s);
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
