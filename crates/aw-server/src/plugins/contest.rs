//! Several searches bring uploads that may be the song, several threads listen to them: all at once, because nearly all of
//! the time goes into waiting for servers. An upload is heard as soon as it is known. The first clear copy ends it.
//! (One of low quality does not: a few others are still heard, there may be a better one.)
//! A player that waits takes the best so far when its patience ends, and the rest is still heard for the next time.
//!
//! No thread is waited for: one that hangs on a silent server ends on its own, and what it finds then is not used.
use super::{archive, resolve::{Cand, GOOD_HOPE, LIKELY_HOPE}, soundcheck::{Found, Reference, SAME}};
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
    /// from then on the recording itself will do when it is longer or shorter than the song
    pub for_the_recording: Duration,
    /// From then on a true copy whose speed had to be changed back will do, also when others are still being heard. (Measured: what
    /// the Internet Archive has is there after 3 to 4 s.)
    pub for_a_respeeded_one: Duration,
    /// from then on the closest upload will do: the recording itself, but altered
    pub for_a_copy: Duration,
    /// from then on one that nobody has listened to will do, if it is nearly always the song (LIKELY_HOPE)
    pub for_a_likely_one: Duration,
    /// the same for one that is mostly the song (GOOD_HOPE), when all searches have answered
    pub for_a_hopeful_one: Duration,
    /// Nothing has been found by then: what the search by name says is the answer. Not before, unless everything was heard:
    /// where it had to be taken early (measured on 100 songs) it was another recording nearly every time.
    pub at_all: Duration,
    /// When every search has answered and nothing else is left, an upload that has been listened to for longer than this is not
    /// waited for. Measured: true copies on SoundCloud took 0.8 s as a rule and 4 s at most with three songs at once, while some
    /// files of Audius that were not the song took 14 s.
    pub for_each: Duration,
}

/// what the files of the extra source get on top of that: they come slowly
const EXTRA_TIME: Duration = Duration::from_secs(2);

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
    /// Uploads at another speed: they take the most work, and one at the right speed is better. Then other versions, for want of
    /// the song.
    last: VecDeque<Cand>,
    /// link and speed
    seen: HashSet<(String, u64)>,
    /// What may well be the song, going by its description, until somebody has listened to it and it is not
    hopes: Vec<Cand>,
    /// searches going on, listeners, and what failed: [the usual sources, the extra one]
    searching: [usize; 2],
    search_failed: [bool; 2],
    hearing: [usize; 2],
    /// since when each of them is heard, and its kind
    since: Vec<(String, u64, Instant, usize)>,
    /// links of uploads that were opened before the preview was there
    opened: Vec<String>,
    /// a player waits, and has its answer
    hurried: bool,
    served: bool,
    /// one upload was opened for the player already
    readied: bool,
    at_once: usize,
    heard: [usize; 2],
    failed: [usize; 2],
    copy: Option<Found>,
    near: Option<Found>,
    /// the other version of the song that sounds most like it
    version: Option<Found>,
    /// links of uploads that were heard and are not the song
    refused: HashSet<String>,
    /// there is a clear copy, but of low quality: so many others are still listened to
    spare: Option<usize>,
    /// how low it is: only what is better than that is still of use
    bar: u8,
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
        let hope = |q: &VecDeque<Cand>| q.front().map(|c| c.hope);
        let k = usize::from(hope(&self.queue[1]) >= hope(&self.queue[0]));
        let usual = self.queue[k].pop_front();
        // the last ones when no others can come, or when nothing has the name of the song
        let turn = self.searching[0] == 0 || matches!(self.named, Some(Err(_)));
        if self.copy.is_some() { self.last.clear(); }
        if self.near.is_some() { self.last.retain(|c| !c.cover); }
        let next = if usual.is_none() && turn { self.last.pop_front() } else { usual };
        if let (Some(_), Some(n)) = (&next, &mut self.spare) { *n -= 1; }
        next
    }
    fn begins(&mut self, c: &Cand) {
        self.hearing[kind(c)] += 1;
        self.since.push((c.url.clone(), c.speed.to_bits(), Instant::now(), kind(c)));
    }
    /// When only uploads that take unusually long are left: none before that time. None: more than that is going on.
    fn only_slow_ones_after(&self, each: Duration) -> Option<Instant> {
        if self.rules.is_none() || self.searching != [0, 0] || self.waiting(0) + self.waiting(1) > 0 { return None; }
        self.since.iter().map(|(_, _, t, k)| *t + each + if *k == 1 { EXTRA_TIME } else { Duration::ZERO }).max()
    }
    /// uploads of a kind that nobody has listened to yet
    fn waiting(&self, kind: usize) -> usize { self.queue[kind].len() + if kind == 0 { self.last.len() } else { 0 } }
}

/// more listeners for the files of the extra source, while a player waits
const EXTRA_LISTENERS: usize = 4;

pub struct Contest { inner: Mutex<Inner>, changed: Condvar, stop: AtomicBool, ear: Ear, opener: Option<fn(&str)>, began: Instant, deadline: Instant }

fn likeliest_of(s: &Inner) -> Option<Cand> { s.hopes.iter().rev().max_by_key(|c| (c.hope, !c.url.ends_with(".m4a"))).cloned() }

/// without a player it goes slower, so not all of that time counts
const HEAD_START: Duration = Duration::from_secs(3);

/// so many uploads are opened while the preview is still being fetched, when a player waits
const OPEN_AHEAD: usize = 6;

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
    /// `opener`: opens an upload that will be heard as soon as the preview is there
    pub fn new(ear: Ear, opener: Option<fn(&str)>, at_once: usize, budget: Duration) -> Arc<Self> {
        let inner = Inner { at_once, ..Default::default() };
        Arc::new(Self { inner: Mutex::new(inner), changed: Condvar::new(), stop: AtomicBool::new(false), ear, opener, began: Instant::now(), deadline: Instant::now() + budget })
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

    /// Waits until all searches have answered or the player has what it waited for.
    pub fn searched(&self) {
        let s = self.lock();
        drop(self.changed.wait_while(s, |s| s.searching != [0, 0] && s.hurried && !s.served && !s.ended));
    }

    /// how long the song is, once that is known
    pub fn len_ms(&self) -> Option<u64> { self.lock().rules.as_ref().map(|r| r.len_ms) }

    /// nobody has to search or listen any more
    pub fn over(&self) -> bool { self.lock().ended }

    /// Uploads that may be the song. Those already known are left out.
    fn offer(self: &Arc<Self>, cands: &[Cand]) {
        let mut s = self.lock();
        for c in cands {
            if s.spare.is_some() && c.low >= s.bar || !s.seen.insert((c.url.clone(), c.speed.to_bits())) { continue; }
            if c.hope >= GOOD_HOPE { s.hopes.push(c.clone()); }
            if c.speed != 1.0 || c.cover { s.last.push_back(c.clone()) } else { s.queue[kind(c)].push_back(c.clone()) }
        }
        s.last.make_contiguous().sort_by_key(|c| c.cover);
        // the likeliest of all first; those with equal hope stay in their order
        for q in &mut s.queue { q.make_contiguous().sort_by_key(|c| std::cmp::Reverse(c.hope)); }
        self.open_ahead(&mut s);
        self.ready_ahead(&mut s);
        self.listen(&mut s);
    }

    /// The likeliest one is made ready to be played while it is listened to. When it is another one in the end nothing is lost.
    fn ready_ahead(&self, s: &mut Inner) {
        if self.opener.is_none() || !s.hurried || s.ended || s.readied { return; }
        let Some(url) = likeliest_of(s).map(|c| c.url) else { return };
        s.readied = true;
        let _ = std::thread::Builder::new().name("aw-open".to_string()).spawn(move || aw_engine::sources::get_ready(&url, false));
    }

    /// The preview often comes later than the first uploads: those that will be heard first are opened meanwhile.
    fn open_ahead(&self, s: &mut Inner) {
        let Some(open) = self.opener.filter(|_| s.hurried && !s.ended && s.rules.is_none()) else { return };
        let first: Vec<String> = s.queue[0].iter().take(OPEN_AHEAD.min(s.at_once)).map(|c| c.url.clone()).collect();
        for url in first {
            if s.opened.len() >= OPEN_AHEAD || s.opened.contains(&url) { continue; }
            s.opened.push(url.clone());
            let _ = std::thread::Builder::new().name("aw-open".to_string()).spawn(move || open(&url));
        }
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
        self.ready_ahead(&mut s);
        self.listen(&mut s);
    }

    /// starts as many listeners as may be, each hears one upload after the other
    fn listen(self: &Arc<Self>, s: &mut Inner) {
        let Some(rules) = s.rules.clone() else { return };
        loop {
            // the others are often still being heard when the files of the extra source come
            let most = s.at_once + if s.hurried && !s.queue[1].is_empty() { if cpushare::small() { 1 } else { EXTRA_LISTENERS } } else { 0 };
            if s.ended || s.hearing[0] + s.hearing[1] >= most { return; }
            let Some(first) = s.next() else { return };
            let (me, rules, k) = (self.clone(), rules.clone(), kind(&first));
            s.begins(&first);
            let started = std::thread::Builder::new().name("aw-listen".to_string()).spawn(move || {
                super::soundcheck::be_nice();
                let mut next = Some(first);
                while let Some(c) = next {
                    let t0 = Instant::now();
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (me.ear)(&rules, &c, me.deadline, &me.stop)));
                    tracing::debug!("resolve: {} s for {} (speed {:.2}, cover {}, hope {})", t0.elapsed().as_secs_f32(), c.url, c.speed, c.cover, c.hope);
                    next = me.heard(&c, r.unwrap_or_else(|_| Err("the comparison ended early".to_string())));
                }
            });
            if started.is_err() { s.failed[k] += 1; s.heard[k] += 1; s.hearing[k] -= 1; s.since.pop(); return; }
        }
    }

    /// takes note of a result and gives the listener its next upload
    fn heard(&self, c: &Cand, r: Result<Option<Found>, String>) -> Option<Cand> {
        let (mut s, k) = (self.lock(), kind(c));
        s.heard[k] += 1;
        s.hearing[k] -= 1;
        if let Some(i) = s.since.iter().position(|(u, v, ..)| *u == c.url && *v == c.speed.to_bits()) { s.since.swap_remove(i); }
        // one that took too long to read may be the song all the same
        let refused = match &r { Ok(f) => f.as_ref().is_none_or(|f| f.version), Err(_) => !s.ended && Instant::now() < self.deadline };
        if refused { s.hopes.retain(|h| h.url != c.url); }
        if refused && r.is_ok() { s.refused.insert(c.url.clone()); }
        match r {
            Ok(Some(f)) if f.version => if s.version.as_ref().is_none_or(|old| f.cost < old.cost) { s.version = Some(f); },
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
            Ok(None) => {}
            Err(e) => {
                tracing::debug!("resolve: \"{}\" could not be compared: {e}", c.title);
                s.failed[k] += 1;
            }
        }
        if s.ended { self.stop.store(true, Relaxed); }
        let next = if s.ended { None } else { s.next() };
        if let Some(n) = &next { s.begins(n); }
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

    /// Waits for the verdict as long as `p` allows. None: it is there, or nothing better than the match by name has
    /// come. Some: the best so far.
    /// Who asks while it is already going on waits that much less, up to HEAD_START: nearly the same is known by then.
    pub fn best_in_time(&self, since: Instant, p: Patience) -> Option<Found> {
        // a small host gets much less done ahead
        let most = if cpushare::small() { Duration::ZERO } else { HEAD_START };
        let since = since.checked_sub(since.saturating_duration_since(self.began).min(most)).unwrap_or(since);
        let best = self.wait_for_the_best(since, p);
        self.lock().served = true;
        self.changed.notify_all();
        best
    }

    fn wait_for_the_best(&self, since: Instant, p: Patience) -> Option<Found> {
        let mut s = self.lock();
        loop {
            if s.published { return None; }
            let t = since.elapsed();
            // one whose speed was changed gives way to what is being heard right now
            let better_may_come = s.hearing != [0, 0] && t < p.for_a_respeeded_one;
            if t >= p.for_the_best { if let Some(c) = s.copy.as_ref().filter(|c| !c.respeeded || !better_may_come) { return Some(c.clone()); } }
            if t >= p.for_the_recording { if let Some(c) = s.near.as_ref().filter(|c| c.distance <= SAME) { return Some(c.clone()); } }
            if t >= p.for_a_copy { if let Some(c) = &s.near { return Some(c.clone()); } }
            let hope = s.hopes.iter().map(|c| c.hope).max().unwrap_or(0);
            // (an M4A begins so late that it is worth waiting for another one, or for what is being heard)
            let likely = s.hopes.iter().any(|c| c.hope >= LIKELY_HOPE && !c.url.ends_with(".m4a"));
            if t >= p.for_a_likely_one && likely || t >= p.for_a_hopeful_one && hope > 0 && s.searching == [0, 0] { return None; }
            if t >= p.at_all { return None; }
            let slow = s.only_slow_ones_after(p.for_each).map(|at| at.saturating_duration_since(since));
            if slow.is_some_and(|at| t >= at) { return s.copy.as_ref().or(s.near.as_ref()).cloned(); }
            let until = [p.for_the_best, p.for_the_recording, p.for_a_respeeded_one, p.for_a_copy, p.for_a_likely_one, p.for_a_hopeful_one, p.at_all].into_iter().chain(slow).filter(|d| *d > t).min().unwrap_or(p.at_all);
            s = self.changed.wait_timeout(s, until - t).unwrap_or_else(|p| p.into_inner()).0;
        }
    }

    /// The best of what was heard, for when there is no verdict: too much could not be heard to be sure.
    pub fn best_heard(&self) -> Option<Found> {
        let s = self.lock();
        s.copy.as_ref().or(s.near.as_ref()).cloned()
    }

    /// What to play instead of the match by name, when that was heard and is not the song, or when there is none: another
    /// version that at least sounds like it.
    pub fn version(&self) -> Option<Found> {
        let s = self.lock();
        s.version.as_ref().filter(|_| !matches!(&s.named, Some(Ok(u)) if !s.refused.contains(u))).cloned()
    }

    /// What to play when nothing was heard in time that is the song: the upload with the most hope that nobody has refused.
    /// Of equal ones rather no M4A: its index can be at the end of the file, and to fetch that first takes seconds.
    pub fn likeliest(&self) -> Option<Cand> { likeliest_of(&self.lock()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;
    fn patience(best: u64, copy: u64, all: u64) -> Patience { Patience { for_the_best: MS(best), for_the_recording: MS(copy), for_a_respeeded_one: MS(copy), for_a_copy: MS(copy), for_a_likely_one: MS(all), for_a_hopeful_one: MS(all), at_all: MS(all), for_each: MS(60_000) } }

    fn cand(url: &str) -> Cand { Cand { title: url.into(), author: String::new(), duration_ms: 0, preview_only: false, url: url.into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false } }

    /// "copy 100 0.05": after 100 ms a copy at this distance; also "near", "version", "other" and "error"
    fn ear(_: &Rules, c: &Cand, deadline: Instant, stop: &AtomicBool) -> Result<Option<Found>, String> {
        let f: Vec<&str> = c.url.split(' ').collect();
        let until = Instant::now() + MS(f[1].parse().unwrap());
        while Instant::now() < until {
            if stop.load(Relaxed) || Instant::now() > deadline { return Err("stopped".into()); }
            std::thread::sleep(MS(2));
        }
        let cost = || f[2].parse::<f32>().unwrap();
        match f[0] {
            "copy" | "near" | "version" => Ok(Some(Found { cost: cost(), distance: cost(), url: c.url.clone(), title: c.url.clone(), lead_ms: 0, copy: f[0] == "copy", clear: f[0] == "copy" && cost() < 0.1, respeeded: c.speed != 1.0, low: c.low, version: f[0] == "version" })),
            "other" => Ok(None),
            _ => Err("no".into()),
        }
    }

    fn run(at_once: usize, urls: &[&str]) -> Arc<Contest> {
        let c = Contest::new(ear, None, at_once, MS(400));
        let search = c.search();
        search.offer(&urls.iter().map(|u| cand(u)).collect::<Vec<_>>());
        search.done();
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        c
    }

    fn url(f: Option<Found>) -> Option<String> { f.map(|f| f.url) }

    #[test]
    fn the_first_ones_are_opened_while_the_preview_is_fetched() {
        static OPENED: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let c = Contest::new(ear, Some(|u| OPENED.lock().unwrap().push(u.into())), 2, MS(400));
        let search = c.search();
        search.offer(&[cand("other 1 a")]);
        c.hurry(0);
        search.offer(&[cand("other 1 b"), Cand { hope: 1, ..cand("other 1 c") }]);
        let until = Instant::now() + MS(2_000);
        while OPENED.lock().unwrap().len() < 2 && Instant::now() < until { std::thread::sleep(MS(2)); }
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        search.offer(&[Cand { hope: 1, ..cand("other 1 d") }]);
        search.done();
        assert_eq!(c.outcome().heard, 4);
        let mut opened = OPENED.lock().unwrap().clone();
        opened.sort();
        assert_eq!(opened, ["other 1 a", "other 1 c"], "nobody waits at first, then two are heard at a time, then all are opened by who hears them");
    }

    #[test]
    fn a_copy_at_another_speed_waits_for_a_better_one_but_not_long() {
        let p = Patience { for_a_respeeded_one: MS(150), ..patience(50, 2_000, 2_500) };
        let play = |other: &str| {
            let c = Contest::new(ear, None, 2, MS(3_000));
            let search = c.search();
            search.offer(&[Cand { speed: 1.25, ..cand("copy 10 0.12") }, cand(other)]);
            search.done();
            c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
            (url(c.best_in_time(Instant::now(), p)).unwrap_or_default(), c.began.elapsed())
        };
        let (u, t) = play("copy 2500 0.15");
        assert!(u == "copy 10 0.12" && t >= MS(150) && t < MS(1_500), "{u} {t:?}");
        assert_eq!(play("copy 60 0.11").0, "copy 60 0.11", "one at the right speed is better");
    }

    #[test]
    fn one_slow_upload_does_not_hold_up_the_rest() {
        let p = Patience { for_each: MS(300), ..patience(50, 3_000, 4_000) };
        let play = |urls: &[&str], searching: bool| {
            let c = Contest::new(ear, None, 2, MS(5_000));
            let search = c.search();
            search.offer(&urls.iter().map(|u| cand(u)).collect::<Vec<_>>());
            let open = if searching { Some(search) } else { search.done(); None };
            c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
            let t = Instant::now();
            let f = url(c.best_in_time(t, p));
            drop(open);
            assert!(!c.over(), "it is still heard for the next time");
            (f, t.elapsed())
        };
        let (f, t) = play(&["near 10 0.3", "other 4500"], false);
        assert!(f.as_deref() == Some("near 10 0.3") && t >= MS(200) && t < MS(2_500), "{f:?} {t:?}");
        let (f, t) = play(&["other 10", "other 4500"], false);
        assert!(f.is_none() && t < MS(2_500), "nothing was found: who waits may take what the names say, {f:?} {t:?}");
        let (_, t) = play(&["near 10 0.3", "other 4500"], true);
        assert!(t >= MS(2_900), "a search may still bring the song: {t:?}");
    }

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
            let c = Contest::new(ear, None, 1, MS(3_000));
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
            let c = Contest::new(ear, None, 1, MS(1500));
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
        let c = Contest::new(ear, None, 1, MS(1500));
        c.set_named(Ok("by name".into()));
        let search = c.search();
        search.offer(&[Cand { low: 1, ..cand(l) }, cand("copy 900 0.01")]);
        search.done();
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        let t = Instant::now();
        let p = patience(60, 300, 1000);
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
    fn the_likeliest_uploads_are_heard_first() {
        let hope = |u: &str, hope| Cand { hope, ..cand(u) };
        let c = Contest::new(|_, c, _, _| { ORDER.lock().unwrap().push(c.url.clone()); Ok(None) }, None, 1, MS(2000));
        static ORDER: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let file = |n: &str| format!("{}{n}", archive::FILES);
        let search = c.search();
        search.offer(&[hope("a", 0), hope("b", 2), hope("c", 0)]);
        search.offer(&[hope("d", 4), hope(&file("e"), 2), hope(&file("f"), 3), hope("g", 2)]);
        search.done();
        assert_eq!(c.likeliest().unwrap().url, "d");
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        let o = c.outcome();
        assert_eq!((o.heard, ORDER.lock().unwrap().join(" ").replace(archive::FILES, "")), (7, "d f e b g a c".to_string()));
        assert!(c.likeliest().is_none(), "all were refused");
    }

    #[test]
    fn another_version_stands_in_for_what_is_not_the_song() {
        let over = |urls: &[&str], named: Result<String, String>| {
            let c = run(9, urls);
            c.set_named(named);
            let o = c.outcome();
            assert!(o.copy.is_none());
            (url(c.version()), url(o.near))
        };
        let two = ["version 10 0.37", "version 20 0.35", "other 10"];
        let best = Some("version 20 0.35".to_string());
        assert_eq!(over(&two, Err("no match".into())), (best.clone(), None), "better than nothing");
        assert_eq!(over(&two, Ok("other 10".into())), (best.clone(), None), "better than what was heard and is not the song");
        assert_eq!(over(&two, Ok("version 10 0.37".into())), (best, None));
        assert_eq!(over(&two, Ok("https://unheard".into())), (None, None), "that one may be the song");
        assert_eq!(over(&["other 10"], Err("no match".into())), (None, None));
        // covers come last, and not at all when something close to the song is there
        let c = Contest::new(ear, None, 1, MS(400));
        let search = c.search();
        search.offer(&[Cand { cover: true, doubtful: true, ..cand("version 5 0.3") }, cand("near 5 0.3")]);
        search.done();
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        let o = c.outcome();
        assert_eq!((url(o.near).as_deref(), o.heard), (Some("near 5 0.3"), 1));
    }

    #[test]
    fn an_upload_that_took_too_long_is_not_refused() {
        let c = Contest::new(ear, None, 3, MS(150));
        let search = c.search();
        search.offer(&["other 10", "error 10", "copy 2000 0.05"].map(|u| Cand { hope: 2, ..cand(u) }));
        search.done();
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        assert!(c.outcome().copy.is_none());
        std::thread::sleep(MS(50));
        assert_eq!(c.likeliest().map(|c| c.url).as_deref(), Some("copy 2000 0.05"));
    }

    #[test]
    fn an_upload_that_nobody_has_heard_can_be_good_enough() {
        let hope = |u: &str, hope| Cand { hope, ..cand(u) };
        let p = Patience { for_a_likely_one: MS(100), for_a_hopeful_one: MS(300), ..patience(20, 500, 700) };
        let wait = |cands: &[Cand], searching: bool| {
            let c = Contest::new(ear, None, 1, MS(5000));
            let (search, _open) = (c.search(), searching.then(|| c.search()));
            search.offer(cands);
            search.done();
            let t = Instant::now();
            let heard = url(c.best_in_time(t, p));
            assert_eq!(heard, None);
            (t.elapsed().as_millis() / 200, c.likeliest().map(|c| c.url))
        };
        let (likely, hopeful, none) = (hope("likely", 4), hope("hopeful", 2), hope("none", 1));
        assert_eq!(wait(&[none.clone(), hopeful.clone(), likely], true), (0, Some("likely".into())));
        assert_eq!(wait(&[none.clone(), hopeful.clone()], false), (1, Some("hopeful".into())));
        assert_eq!(wait(&[hopeful], true), (3, Some("hopeful".into())), "a better one may still come");
        assert_eq!(wait(&[none], false), (3, None));
        // who comes while it is going on has less to wait
        let c = Contest::new(ear, None, 1, MS(5000));
        let _open = c.search();
        std::thread::sleep(MS(500));
        let t = Instant::now();
        assert!(c.best_in_time(t, p).is_none() && t.elapsed() < MS(400), "{:?}", t.elapsed());
        assert_eq!(wait(&[hope("a.m4a", 3), hope("b.mp3", 3)], true).1, wait(&[hope("b.mp3", 3), hope("a.m4a", 3)], true).1);
        assert_eq!(wait(&[hope("a.m4a", 3), hope("b.mp3", 3)], true).1, Some("b.mp3".into()), "it begins sooner");
        assert_eq!(wait(&[hope("a.m4a", 4), hope("b.mp3", 3)], true).1, Some("a.m4a".into()));
        assert_eq!(wait(&[hope("a.m4a", 3)], true), (3, Some("a.m4a".into())), "alone it is not taken at once");
    }

    #[test]
    fn a_player_takes_what_is_there_when_its_patience_ends() {
        let p = patience(60, 120, 200);
        let wait = |c: &Contest| (url(c.best_in_time(Instant::now(), p)), c.began.elapsed().as_millis() / 10 * 10);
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
        // only the name is known: that is not enough while others are still being heard, and a copy that comes late is taken
        let c = run(9, &["other 300"]);
        c.set_named(Ok("https://name".into()));
        let (u, ms) = wait(&c);
        assert!(u.is_none() && (200..260).contains(&ms), "{u:?} {ms}");
        assert_eq!(c.named(), Ok("https://name".into()));
        for name in ["https://name", "other 10"] {
            let c = run(9, &["other 10", "copy 175 0.15", "other 300"]);
            c.set_named(Ok(name.into()));
            let (u, ms) = wait(&c);
            assert!(u.as_deref() == Some("copy 175 0.15") && (130..200).contains(&ms), "{name}: {u:?} {ms}");
        }
        // the same for one from the extra source
        let (c, s) = run_any(&["other 10"], true);
        c.set_named(Ok("other 10".into()));
        s.offer(&[extra("copy 175 0.15"), extra("other 300")]);
        let (u, ms) = wait(&c);
        assert!(u.is_some() && (130..200).contains(&ms), "{u:?} {ms}");
        // it ended without a verdict: what was heard is still there
        let c = run(9, &["near 10 0.3", "error 1 a", "error 1 b"]);
        c.outcome();
        c.publish();
        assert_eq!((url(c.best_in_time(Instant::now(), p)), url(c.best_heard()).as_deref()), (None, Some("near 10 0.3")));
        // nothing at all
        let c = run(9, &["other 300"]);
        c.set_named(Err("no match".into()));
        let (u, ms) = wait(&c);
        assert!(u.is_none() && (200..260).contains(&ms), "{u:?} {ms}");
        // settled: no waiting
        c.publish();
        let t = Instant::now();
        assert!(c.best_in_time(t, p).is_none() && t.elapsed() < MS(30));
    }

    fn extra(url: &str) -> Cand { let c = cand(&format!("{}x {url}", archive::FILES)); Cand { title: url.into(), ..c } }
    /// `ear` for both kinds
    fn any_ear(r: &Rules, c: &Cand, deadline: Instant, stop: &AtomicBool) -> Result<Option<Found>, String> {
        ear(r, &cand(c.url.split_once("x ").filter(|(a, _)| *a == archive::FILES).map_or(c.url.as_str(), |(_, b)| b)), deadline, stop)
    }
    fn run_any(urls: &[&str], hurried: bool) -> (Arc<Contest>, Search) {
        let c = Contest::new(any_ear, None, 9, MS(400));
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
        let c = Contest::new(ear, None, 1, MS(400));
        let s = c.search();
        s.offer(&[slowed("copy 5 0.30"), cand("other 20"), cand("copy 20 0.05")]);
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        s.done();
        let o = c.outcome();
        assert_eq!((url(o.copy).as_deref(), o.heard), (Some("copy 20 0.05"), 2));
        // one that is not beyond doubt will do as well
        let c = Contest::new(ear, None, 1, MS(400));
        let s = c.search();
        s.offer(&[slowed("copy 5 0.01"), cand("copy 5 0.15")]);
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        s.done();
        assert_eq!(c.outcome().heard, 1);
        // a player takes it, but not while one that may be better is being heard
        let p = patience(30, 120, 200);
        for (other, least, most) in [("other 80", 80, 115), ("other 300", 120, 155)] {
            let c = Contest::new(ear, None, 9, MS(400));
            let s = c.search();
            s.offer(&[slowed("copy 5 0.30"), cand(other)]);
            c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
            s.done();
            assert_eq!(url(c.best_in_time(Instant::now(), p)).as_deref(), Some("copy 5 0.30"));
            assert!((least..most).contains(&c.began.elapsed().as_millis()), "{other}: {:?}", c.began.elapsed());
            assert!(c.needs_more(), "the extra source may have a better one");
        }
        // while more may come it waits, then it is heard
        let c = Contest::new(ear, None, 9, MS(400));
        let s = c.search();
        s.offer(&[slowed("copy 5 0.30"), cand("other 5")]);
        c.begin(Rules { reference: Reference::nothing(), len_ms: 0 });
        std::thread::sleep(MS(60));
        assert!(c.lock().copy.is_none());
        s.done();
        assert_eq!(url(c.outcome().copy).as_deref(), Some("copy 5 0.30"));
        // nothing has the name of the song: at once
        let c = Contest::new(ear, None, 9, MS(400));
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
