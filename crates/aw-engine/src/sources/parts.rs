//! An upload that somebody listens to here and there instead of from one end to the other: its pieces are fetched in any
//! order, several at once. Nearly all of the time of a comparison goes into waiting for servers, not into computing.
//!
//! The pieces are the segments of an HLS stream, or parts of an MP3 file with a steady bit rate.
use super::{fmp4, hls::{self, read_list, List}, http};
use crate::{cpushare, hifi::mp3_head};
use std::{collections::VecDeque, io::{self, Read}, sync::{Arc, Condvar, Mutex, MutexGuard}, time::Duration};

/// segments of one upload fetched at the same time for who only listens here and there
const AT_ONCE: usize = 6;
/// the same on a small host: each connection costs computing time, too
const AT_ONCE_SMALL: usize = 2;
/// nothing is waited for longer than this: every request has given up by then
const PART_WAIT: Duration = Duration::from_secs(40);
/// a piece of an MP3 file, in seconds: a little more than what is listened to at a time
const PIECE_S: f64 = 5.0;
/// The first so many seconds of a segment can be had without the rest of it.
const START_S: f64 = 4.2;
/// How many bytes that takes when no segment has come yet: enough for 160 kbit/s.
const START_BYTES: f64 = 94_000.0;
/// the list of its samples, that comes first
const START_HEAD: f64 = 4_000.0;
/// what is read of its start, to learn how it is made
const HEAD: usize = 8 * 1024;

/// The first MP3 frame from byte `from` on: another one follows it.
fn first_frame(b: &[u8], from: usize) -> Option<usize> {
    (from..b.len()).find(|i| mp3_head(&b[*i..]).is_some_and(|f| b.get(i + f.len..).and_then(mp3_head).is_some_and(|g| g.rate == f.rate)))
}

/// Where the audio of an MP3 file begins and how many bytes a second takes. None: that changes (or a picture comes first).
fn steady(head: &[u8]) -> Option<(usize, f64)> {
    let start = if head.starts_with(b"ID3") && head.len() > 10 { 10 + head[6..10].iter().fold(0, |n, b| n << 7 | (*b as usize & 0x7F)) } else { 0 };
    let first = first_frame(head, start)?;
    // "Info" instead: the same bit rate throughout
    if [13, 21, 36].iter().any(|i| head.get(first + i..first + i + 4).is_some_and(|t| t == b"Xing" || t == b"VBRI")) { return None; }
    let (mut at, mut kbps) = (first, None);
    while let Some(f) = head.get(at..).and_then(mp3_head) {
        if *kbps.get_or_insert(f.kbps) != f.kbps { return None; }
        at += f.len;
    }
    Some((first, kbps? as f64 * 125.0))
}

/// All that was fetched is kept as long as this is.
pub struct Parts { shelf: Arc<Shelf>, begins: Vec<f64>, pub ext: &'static str }

/// where a piece is: a segment of a stream, the start of one, or these bytes of a file
enum From { Segment(String), Start(String), Part(Arc<str>, u64, u64) }

struct Shelf {
    agent: ureq::Agent,
    /// The pieces in their order. With `has_init` the start of each follows, and at last what comes before them all.
    from: Vec<From>,
    has_init: bool,
    /// how many there are without those starts
    pieces: usize,
    /// how long each of those is, in seconds
    lasts: Vec<f64>,
    slots: Mutex<Slots>,
    /// something has come
    news: Condvar,
}

struct Slots {
    got: Vec<Slot>,
    wanted: VecDeque<usize>,
    busy: usize,
    over: bool,
    /// bytes for a second of the audio, once a segment has come
    rate: Option<f64>,
}

#[derive(Clone)]
enum Slot { Unasked, Asked, Here(Arc<Vec<u8>>), Lost(String) }

impl Drop for Parts {
    fn drop(&mut self) { let mut s = self.shelf.slots(); s.over = true; s.wanted.clear(); }
}

impl Parts {
    pub fn open(agent: ureq::Agent, playlist_url: &str, ext: &'static str) -> Result<Self, String> {
        let List { segs, init, begins } = read_list(&agent, playlist_url)?;
        if begins.is_empty() { return Err("hls: the playlist does not say when its segments begin".into()); }
        let has_init = init.is_some();
        let starts: Vec<From> = if has_init { segs.iter().cloned().map(From::Start).collect() } else { Vec::new() };
        Ok(Self::new(agent, segs.into_iter().map(From::Segment).chain(starts).chain(init.map(From::Segment)).collect(), has_init, begins, ext))
    }

    /// The same of an MP3 file: it can be entered anywhere, and one with a steady bit rate tells where each second is.
    pub fn open_mp3(agent: ureq::Agent, url: &str) -> Result<Self, String> {
        let (to, size, head) = http::first_part(&agent, url, HEAD as u64)?;
        let (skip, rate) = steady(&head).ok_or("mp3: no steady bit rate")?;
        let (skip, each) = (skip as u64, (rate * PIECE_S) as u64);
        if size <= skip + rate as u64 { return Err("mp3: hardly any audio".into()); }
        let to: Arc<str> = to.into();
        let n = (size - skip).div_ceil(each);
        let from = (0..n).map(|i| From::Part(to.clone(), skip + i * each, (skip + (i + 1) * each).min(size) - 1)).collect();
        let begins = (0..n).map(|i| i as f64 * PIECE_S).chain([(size - skip) as f64 / rate]).collect();
        Ok(Self::new(agent, from, false, begins, "mp3"))
    }

    fn new(agent: ureq::Agent, from: Vec<From>, has_init: bool, begins: Vec<f64>, ext: &'static str) -> Self {
        let slots = Slots { got: vec![Slot::Unasked; from.len()], wanted: VecDeque::new(), busy: 0, over: false, rate: None };
        let (pieces, lasts) = (begins.len() - 1, begins.windows(2).map(|w| (w[1] - w[0]).max(0.001)).collect());
        Self { shelf: Arc::new(Shelf { agent, from, has_init, pieces, lasts, slots: Mutex::new(slots), news: Condvar::new() }), begins, ext }
    }

    pub fn seconds(&self) -> f64 { self.begins[self.begins.len() - 1] }

    /// the segment that holds this moment
    fn holds(&self, s: f64) -> usize { self.begins[..self.begins.len() - 1].partition_point(|b| *b <= s).saturating_sub(1) }

    pub fn begin_of(&self, s: f64) -> f64 { self.begins[self.holds(s)] }

    /// is the start of this segment enough?
    fn starts(&self, i: usize, from: f64, to: f64) -> bool {
        self.shelf.has_init && from - self.begins[i] < 0.01 && to - self.begins[i] <= START_S && self.begins[i + 1] - self.begins[i] > 1.4 * START_S
    }

    /// which pieces have these seconds
    fn pieces(&self, from: f64, to: f64) -> std::ops::RangeInclusive<usize> {
        let i = self.holds(from);
        if self.starts(i, from, to) && matches!(self.shelf.slots().got[i], Slot::Unasked | Slot::Lost(_)) { return self.shelf.pieces + i..=self.shelf.pieces + i; }
        i..=self.holds(to)
    }

    /// A place for `len` seconds at `at` or before it that takes little to fetch: one segment only, or just its start.
    pub fn handy(&self, at: f64, len: f64) -> f64 {
        let i = self.holds(at);
        if self.starts(i, self.begins[i], self.begins[i] + len) { return self.begins[i]; }
        let latest = self.begins[i + 1] - len;
        if latest >= self.begins[i] { at.min(latest) } else { at }
    }

    /// These seconds will be asked for.
    pub fn expect(&self, from: f64, to: f64) { if from < self.seconds() { self.shelf.want(self.pieces(from, to), false); } }

    /// The audio of these seconds, and when it begins: that is at most a segment earlier. None: the stream ends before.
    /// What comes after `surely` is fetched when it is read, or with `expect`.
    pub fn get(&self, from: f64, surely: f64, to: f64) -> Option<(f64, PartReader)> {
        if from >= self.seconds() { return None; }
        let (begins, now) = (self.begin_of(from), self.pieces(from, surely.min(to)));
        let (next, last) = (*now.start(), if *now.start() < self.shelf.pieces { self.holds(to) } else { *now.end() });
        self.shelf.want(now, true);
        Some((begins, PartReader { shelf: self.shelf.clone(), next, last, cur: io::Cursor::new(Vec::new()), cut: matches!(self.shelf.from[next], From::Part(..)) }))
    }
}

impl Shelf {
    fn slots(&self) -> MutexGuard<'_, Slots> { self.slots.lock().unwrap_or_else(|p| p.into_inner()) }

    /// `now`: somebody waits for them, before all that was asked for earlier
    fn want(self: &Arc<Self>, segs: std::ops::RangeInclusive<usize>, now: bool) {
        let mut s = self.slots();
        let mut new: Vec<usize> = segs.chain(self.has_init.then_some(self.from.len() - 1)).filter(|i| match s.got[*i] { Slot::Unasked => true, Slot::Asked => now && s.wanted.contains(i), _ => false }).collect();
        // the format first, it is short
        if self.has_init { new.sort_by_key(|i| *i != self.from.len() - 1); }
        for i in &new { s.got[*i] = Slot::Asked; }
        if now { s.wanted.retain(|i| !new.contains(i)); for i in new.iter().rev() { s.wanted.push_front(*i); } } else { s.wanted.extend(new); }
        let most = if cpushare::small() { AT_ONCE_SMALL } else { AT_ONCE };
        for _ in 0..s.wanted.len().min(most.saturating_sub(s.busy)) {
            let (me, nice) = (self.clone(), cpushare::is_background());
            let started = std::thread::Builder::new().name("aw-part".into()).stack_size(512 * 1024).spawn(move || { if nice { cpushare::set_background(); } me.fetch(); });
            if started.is_err() { break; }
            s.busy += 1;
        }
        // no thread to be had: whoever waits is told
        if s.busy == 0 { while let Some(i) = s.wanted.pop_front() { s.got[i] = Slot::Lost("hls: cannot start a download thread".into()); } }
    }

    /// one after the other, until nothing is wanted
    fn fetch(&self) {
        loop {
            let i = { let mut s = self.slots(); match s.wanted.pop_front().filter(|_| !s.over) { Some(i) => i, None => { s.busy -= 1; return } } };
            let got = match &self.from[i] {
                From::Segment(u) => hls::download(&self.agent, u),
                From::Start(u) => {
                    let n = self.slots().rate.map_or(START_BYTES, |r| r * (START_S + 0.2) + START_HEAD);
                    http::first_part(&self.agent, u, n as u64).map(|(_, _, v)| v)
                }
                From::Part(u, a, z) => http::part(&self.agent, u, *a, *z),
            };
            let r = match got { Ok(v) => Slot::Here(Arc::new(v)), Err(e) => Slot::Lost(e) };
            let mut s = self.slots();
            if let (Slot::Here(v), true) = (&r, i < self.pieces) { s.rate.get_or_insert(v.len() as f64 / self.lasts[i]); }
            s.got[i] = r;
            drop(s);
            self.news.notify_all();
        }
    }

    fn wait_for(&self, i: usize) -> io::Result<Arc<Vec<u8>>> {
        let (s, _) = self.news.wait_timeout_while(self.slots(), PART_WAIT, |s| matches!(s.got[i], Slot::Asked)).unwrap_or_else(|p| p.into_inner());
        match &s.got[i] { Slot::Here(v) => Ok(v.clone()), Slot::Lost(e) => Err(io::Error::other(e.clone())), _ => Err(io::Error::other("hls: a segment did not come")) }
    }
}

/// see `Parts::get`
pub struct PartReader { shelf: Arc<Shelf>, next: usize, last: usize, cur: io::Cursor<Vec<u8>>, cut: bool }

impl Read for PartReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.cur.read(buf)?;
            if n > 0 || buf.is_empty() || self.next > self.last { return Ok(n); }
            self.shelf.want(self.next..=self.next, true);
            let seg = self.shelf.wait_for(self.next)?;
            self.cur = io::Cursor::new(if self.shelf.has_init {
                let bad = |e: String| io::Error::new(io::ErrorKind::InvalidData, e);
                let asc = fmp4::asc_from_init(&self.shelf.wait_for(self.shelf.from.len() - 1)?).map_err(bad)?;
                fmp4::segment_to_adts(&seg, asc, self.next < self.shelf.pieces).map_err(bad)?
            } else if std::mem::take(&mut self.cut) {
                // It was cut anywhere: the end of a frame in front can look like another format.
                seg[first_frame(&seg, 0).unwrap_or(0)..].to_vec()
            } else { seg.to_vec() });
            self.next += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{hls::tests::server, soundcloud};
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn segments_can_be_had_in_any_order() {
        let (url, asked, most) = server();
        let p = Parts::open(soundcloud::agent(), &url, "mp3").unwrap();
        assert_eq!((p.seconds(), p.begin_of(7.5), p.begin_of(99.0)), (20.0, 7.0, 19.0));
        // a second fits into one segment, two do not
        assert_eq!((p.handy(7.5, 0.4), p.handy(7.8, 0.5), p.handy(7.5, 2.0)), (7.5, 7.5, 7.5));
        let text = |from, to| { let (at, mut r) = p.get(from, to, to).unwrap(); let mut t = String::new(); r.read_to_string(&mut t).map(|_| (at, t)) };
        assert_eq!(text(4.2, 9.9).unwrap(), (4.0, "<4><5><6><7><8><9>".to_string()));
        assert!((2..=AT_ONCE).contains(&most.load(Relaxed)), "{most:?} at once");
        assert_eq!(text(6.0, 6.0).unwrap(), (6.0, "<6>".to_string()));
        p.expect(1.0, 1.5);
        p.expect(15.0, 99.0);
        p.expect(50.0, 60.0);
        assert_eq!(text(18.5, 40.0).unwrap(), (18.0, "<18><19>".to_string()));
        assert_eq!(text(1.0, 1.0).unwrap(), (1.0, "<1>".to_string()));
        assert!(p.get(20.0, 21.0, 21.0).is_none(), "after its end");
        assert!(text(12.0, 14.0).is_err(), "one of them is gone");
        text(15.0, 17.0).unwrap();
        let mut asked = asked.lock().unwrap().clone();
        asked.sort();
        assert_eq!(asked, [1, 4, 5, 6, 7, 8, 9, 12, 14, 15, 16, 17, 18, 19], "each of them once, and no other");
        assert!(Parts::open(soundcloud::agent(), &url.replace("list", "live"), "mp3").is_err(), "it goes on");
    }

    #[test]
    fn a_file_is_cut_where_its_seconds_are() {
        // 128 kbit/s, 44.1 kHz: a frame takes 417 or 418 bytes, the padding is counted
        let frame = |kbps_index: u8, pad: u8, len: usize| { let mut f = vec![0u8; len]; f[..4].copy_from_slice(&[0xFF, 0xFB, kbps_index << 4 | pad << 1, 0x44]); f };
        let file = |n: usize, id3: usize| {
            let mut v = if id3 > 0 { [&b"ID3\x03\x00\x00"[..], &[0, 0, (id3 >> 7) as u8, id3 as u8 & 0x7F], &vec![0u8; id3]].concat() } else { Vec::new() };
            let start = v.len();
            while v.len() < start + n { let pad = u8::from(v.len() % 25 < 24); v.extend(frame(9, pad, 417 + pad as usize)); }
            v
        };
        assert_eq!(steady(&file(HEAD, 0)[..HEAD]), Some((0, 16_000.0)));
        assert_eq!(steady(&file(HEAD, 300)[..HEAD]), Some((310, 16_000.0)));
        assert_eq!(steady(&file(HEAD, 9_000)[..HEAD]), None, "a picture comes first");
        assert_eq!(steady(&[frame(9, 0, 417), frame(10, 0, 522), frame(9, 0, 417)].concat()), None, "the bit rate changes");
        let mut xing = file(HEAD, 0);
        xing[36..40].copy_from_slice(b"Xing");
        assert_eq!(steady(&xing), None);
        assert_eq!(steady(b"<html>not found</html>"), None);

        // served by the byte; the last part is shorter
        let (all, l) = (Arc::new(file(16_000 * 45, 300)), std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let (url, a) = (format!("http://127.0.0.1:{}/a.mp3", l.local_addr().unwrap().port()), all.clone());
        std::thread::spawn(move || for s in l.incoming() {
            let (mut s, mut head) = (s.unwrap(), [0; 2048]);
            let got = s.read(&mut head).unwrap();
            let head = String::from_utf8_lossy(&head[..got]).to_ascii_lowercase();
            let (from, to) = head.split("range: bytes=").nth(1).unwrap().split_once('\r').unwrap().0.split_once('-').unwrap();
            let (from, to) = (from.parse::<usize>().unwrap(), to.parse::<usize>().unwrap().min(a.len() - 1));
            let _ = io::Write::write_all(&mut s, &[format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{to}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", a.len(), to + 1 - from).as_bytes(), &a[from..=to]].concat());
        });
        let p = Parts::open_mp3(soundcloud::agent(), &url).unwrap();
        assert!((p.seconds() - 45.0).abs() < 0.05 && p.begin_of(33.0) == 30.0 && p.begin_of(99.0) == 45.0, "{}", p.seconds());
        let bytes = |from, to| { let (at, mut r) = p.get(from, from, to).unwrap(); let mut v = Vec::new(); r.read_to_end(&mut v).unwrap(); (at, v) };
        let cut = |from: usize| from + first_frame(&all[from..], 0).unwrap();
        assert!(cut(310 + 160_000) - 310 - 160_000 < 420 && bytes(12.0, 25.0) == (10.0, all[cut(310 + 160_000)..310 + 480_000].to_vec()));
        assert!(bytes(41.0, 60.0) == (40.0, all[cut(310 + 640_000)..].to_vec()));
    }
}
