//! A song is encoded ONCE, for all rooms that play it, and kept in memory for a while.
//!
//! Decoding a song and encoding it as Opus is nearly all the work there is; sending Opus that is ready costs a fraction.
//! So the first room that plays a song starts a writer (`producer::write_song`), and every room reads what it has written:
//! for the rest of the producer such a song is an Opus file (`Reader`), whose packets are forwarded untouched. The next
//! room with the same song, or the same room an hour later, opens nothing and encodes nothing.
//!
//! The writer stays some seconds ahead of the room that is furthest, and stops when nobody listens any more. A room that
//! seeks to a part that is not there yet plays on by itself, as if there were no song store.
//!
//! AW_SONG_CACHE_MB = memory for the songs (0 = off). Default: off, but on a small host (see cpushare.rs) a quarter of its
//! memory, 128 MB at most; in the light mode 32 MB at most, only from the second time that somebody plays a song, and for
//! two minutes. A song of 3.5 minutes takes 3.8 MB at 144 kbit/s. Nothing is written to disk.
use crate::{cpushare, framemode};
use std::sync::{atomic::{AtomicBool, AtomicU64, Ordering::Relaxed}, Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use symphonia::core::codecs::{CodecParameters, CODEC_TYPE_OPUS};
use symphonia::core::errors::{seek_error, Error as SymError, Result as SymResult, SeekErrorKind};
use symphonia::core::formats::{Cue, FormatOptions, FormatReader, Packet, SeekMode, SeekTo, SeekedTo, Track};
use symphonia::core::io::{MediaSourceStream, ReadOnlySource};
use symphonia::core::meta::{Metadata, MetadataLog};

pub const PACKET_MS: u64 = 20;
/// packets: with fewer than this ready a song is about to run dry
pub const LOW: usize = 75;
const SAMPLES: u64 = PACKET_MS * 48;
/// longer ones (mixes) are left alone: they are seldom played twice
const LONGEST_MS: u64 = 15 * 60_000;
const KEEP: Duration = Duration::from_secs(6 * 3600);
/// The light mode is to be light on memory too: only songs on repeat, and those that rooms play at the same time
const KEEP_LIGHT: Duration = Duration::from_secs(120);
/// a room that starts the song again (a seek of the client) may need a moment
const GRACE: Duration = Duration::from_secs(3);
/// a writer that gives nothing for this long is not waited for
const PATIENCE: Duration = Duration::from_secs(45);
const CHUNK: usize = 256;

fn keep() -> Duration { if cpushare::light() && !cpushare::small() { KEEP_LIGHT } else { KEEP } }

/// bytes for all songs together
fn budget() -> u64 {
    static B: OnceLock<u64> = OnceLock::new();
    *B.get_or_init(|| {
        // the packets are 20 ms long
        if framemode::is_short() { return 0; }
        // the max mode looks after the peaks of each room
        if cpushare::max() { return 0; }
        match std::env::var("AW_SONG_CACHE_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
            Some(mb) => mb.min(1 << 20) << 20,
            None if cpushare::small() => cpushare::memory_limit().map_or(96 << 20, |b| (b / 4).min(128 << 20)),
            // six songs or so
            None if cpushare::light() => 32 << 20,
            None => 0,
        }
    })
}

pub fn on() -> bool { budget() > 0 }

/// one line for the start-up log
pub fn describe() -> String {
    match budget() { 0 => "off (AW_SONG_CACHE_MB=64 turns it on)".into(), b => format!("each song is encoded once for all rooms, {} MB of memory at most", b >> 20) }
}

/// the encoded packets, back to back
#[derive(Default)]
struct Packets { chunks: Vec<(Vec<u8>, Vec<u32>)>, count: usize }

impl Packets {
    fn push(&mut self, p: &[u8]) {
        if self.count.is_multiple_of(CHUNK) {
            if let Some((data, _)) = self.chunks.last_mut() { data.shrink_to_fit(); }
            self.chunks.push((Vec::with_capacity(p.len().max(64) * CHUNK), Vec::with_capacity(CHUNK)));
        }
        let (data, ends) = self.chunks.last_mut().expect("just made");
        data.extend_from_slice(p);
        ends.push(data.len() as u32);
        self.count += 1;
    }
    fn get(&self, i: usize) -> &[u8] {
        let (data, ends) = &self.chunks[i / CHUNK];
        let k = i % CHUNK;
        &data[if k == 0 { 0 } else { ends[k - 1] as usize }..ends[k] as usize]
    }
    fn bytes(&self) -> u64 { self.chunks.iter().map(|(d, e)| d.capacity() + e.capacity() * 4).sum::<usize>() as u64 }
}

struct State {
    p: Packets,
    end: Option<Result<(), String>>,   // the writer has finished
    readers: Vec<(u64, usize)>,        // (id, next packet)
    used: Instant,                     // the last reader left (or came) then
}

pub struct Song { key: String, pub len_ms: Option<u64>, poor: AtomicBool, reserved: AtomicU64, s: Mutex<State>, more: Condvar, less: Condvar }

/// what the writer should do now
#[derive(Debug, PartialEq)]
pub enum Need { /// this many packets are ready for the room that is furthest
    Lead(usize), Nobody }

impl Song {
    fn new(key: &str, len_ms: Option<u64>, reserved: u64) -> Arc<Song> {
        Arc::new(Song { key: key.into(), len_ms, poor: AtomicBool::new(false), reserved: AtomicU64::new(reserved),
            s: Mutex::new(State { p: Packets::default(), end: None, readers: Vec::new(), used: Instant::now() }), more: Condvar::new(), less: Condvar::new() })
    }
    fn state(&self) -> MutexGuard<'_, State> { self.s.lock().unwrap_or_else(|e| e.into_inner()) }

    // ---- the writer's side
    /// a part of it is written with less quality than configured, for want of CPU
    pub fn is_poor(&self) { self.poor.store(true, Relaxed); }

    /// `ends`: where each packet ends in `data`. Several at a time: every call wakes the rooms that wait.
    pub fn push(&self, data: &[u8], ends: &[usize]) {
        let mut s = self.state();
        let mut from = 0;
        for &e in ends { s.p.push(&data[from..e]); from = e; }
        drop(s);
        self.more.notify_all();
    }

    /// (how much is ready, how far the furthest room is), in packets
    pub fn need(&self) -> (Need, usize) {
        let s = self.state();
        let pos = s.readers.iter().map(|r| r.1).max();
        match pos {
            Some(p) => (Need::Lead(s.p.count - p.min(s.p.count)), p),
            None if s.used.elapsed() > GRACE => (Need::Nobody, 0),
            None => (Need::Lead(usize::MAX), 0),
        }
    }
    /// sleep until less than `packets` are ready, somebody leaves, or half a second has passed
    pub fn wait_for_less(&self, packets: usize) {
        let s = self.state();
        if s.readers.iter().any(|r| s.p.count.saturating_sub(r.1) < packets) { return; }
        let _ = self.less.wait_timeout(s, Duration::from_millis(500));
    }
    /// no more packets will come
    pub fn finish(&self, r: Result<(), String>) {
        let failed = r.is_err();
        let mut s = self.state();
        if let Some((data, _)) = s.p.chunks.last_mut() { data.shrink_to_fit(); }
        self.reserved.store(s.p.bytes(), Relaxed);
        s.end = Some(r);
        s.used = Instant::now();
        drop(s);
        // those who still read an unfinished song keep it, nobody else gets it
        if failed { store().retain(|o| !std::ptr::eq(Arc::as_ptr(o), self)); }
        self.more.notify_all();
    }

    fn reader(self: &Arc<Self>, start_ms: u64) -> Option<Reader> {
        static ID: AtomicU64 = AtomicU64::new(0);
        let mut s = self.state();
        let at = place(&s, start_ms)?;
        let id = ID.fetch_add(1, Relaxed);
        s.readers.push((id, at));
        s.used = Instant::now();
        let mut cp = CodecParameters::new();
        cp.for_codec(CODEC_TYPE_OPUS).with_sample_rate(48_000);
        Some(Reader { song: self.clone(), id, at, tracks: [Track::new(0, cp)], meta: MetadataLog::default() })
    }
}

/// packet number for a position; None: not written yet
fn place(s: &State, ms: u64) -> Option<usize> {
    let i = (ms / PACKET_MS) as usize;
    // to the very end of what is there: the next packet is about to come
    if i <= s.p.count { Some(i) } else if matches!(s.end, Some(Ok(()))) { Some(s.p.count) } else { None }
}

fn store() -> MutexGuard<'static, Vec<Arc<Song>>> {
    static S: Mutex<Vec<Arc<Song>>> = Mutex::new(Vec::new());
    S.lock().unwrap_or_else(|e| e.into_inner())
}

/// The song from this position on, when it is there.
pub fn find(key: &str, start_ms: u64) -> Option<Reader> {
    if !on() { return None; }
    find_in(&mut store(), key, start_ms, at_ease())
}

fn find_in(all: &mut Vec<Arc<Song>>, key: &str, start_ms: u64, at_ease: bool) -> Option<Reader> {
    let i = all.iter().position(|s| s.key == key)?;
    // written when there was too little CPU, and now there is enough: once more, as it should be
    if start_ms == 0 && at_ease && all[i].poor.load(Relaxed) && { let s = all[i].state(); s.readers.is_empty() && s.end.is_some() } {
        all.swap_remove(i);
        return None;
    }
    let song = all[i].clone();
    song.reader(start_ms)
}

pub enum Begin {
    /// write the song, and read it here
    Write(Arc<Song>, Reader),
    /// another room was faster
    Read(Reader),
    No,
}

/// A song that is not in the store was opened at its start: may it be written?
pub fn begin(key: &str, len_ms: Option<u64>, bitrate: i32) -> Begin {
    if budget() == 0 || cpushare::light() && !cpushare::small() && !asked_again(&mut ASKED.lock().unwrap_or_else(|e| e.into_inner()), key) { return Begin::No; }
    begin_in(&mut store(), budget(), key, len_ms, bitrate)
}

/// The light mode keeps no song in memory that is played once: it begins with the second time somebody wants it.
static ASKED: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());
/// longer than the longest song that is kept: it may be on repeat
const ASKED_FOR: Duration = Duration::from_secs(20 * 60);
const ASKED_MOST: usize = 200;

fn asked_again(asked: &mut Vec<(String, Instant)>, key: &str) -> bool {
    asked.retain(|(_, at)| at.elapsed() < ASKED_FOR);
    let old = asked.iter().position(|(k, _)| k == key).map(|i| asked.remove(i));
    if asked.len() >= ASKED_MOST { asked.remove(0); }
    asked.push((key.to_string(), Instant::now()));
    old.is_some()
}

/// Songs that nobody has listened to for a while. Called once a minute, or the last ones would stay when no other song follows.
pub fn forget_old() { if on() { forget_in(&mut store(), keep()); } }

fn forget_in(all: &mut Vec<Arc<Song>>, keep: Duration) {
    all.retain(|s| { let st = s.state(); !st.readers.is_empty() || st.end.is_none() || st.used.elapsed() < keep });
}

fn begin_in(all: &mut Vec<Arc<Song>>, budget: u64, key: &str, len_ms: Option<u64>, bitrate: i32) -> Begin {
    let Some(len) = len_ms.filter(|&l| l > 0 && l <= LONGEST_MS) else { return Begin::No };
    if let Some(s) = all.iter().find(|s| s.key == key) {
        return s.reader(0).map_or(Begin::No, Begin::Read);
    }
    let size = len * (bitrate.max(0) as u64 / 8) / 1000 * 11 / 10 + (64 << 10);
    forget_in(all, keep());
    // the ones nobody has listened to for the longest time make room
    while all.iter().map(|s| s.reserved.load(Relaxed)).sum::<u64>() + size > budget {
        let oldest = all.iter().enumerate().filter_map(|(i, s)| {
            let st = s.state();
            (st.readers.is_empty() && st.end.is_some()).then_some((i, st.used))
        }).min_by_key(|x| x.1);
        match oldest { Some((i, _)) => { all.swap_remove(i); } None => return Begin::No }
    }
    let song = Song::new(key, len_ms, size);
    let Some(r) = song.reader(0) else { return Begin::No };
    all.push(song.clone());
    Begin::Write(song, r)
}

/// (songs, bytes) in the store
pub fn holds() -> (usize, u64) { let s = store(); (s.len(), s.iter().map(|s| s.state().p.bytes()).sum()) }

// ------------------------------------------------------------------ whose turn is it
/// On a small host one writer works at a time, for a second of audio or more: what the CPU caches hold is then used many
/// times. Next is always the one whose rooms would run dry first.
pub struct Turn(u64);

struct Waiting { id: u64, dry: Instant, thread: std::thread::Thread }
/// the writer whose turn it is, and when it was last seen working
struct Queue { now: Option<(u64, Instant)>, waiting: Vec<Waiting> }
static QUEUE: Mutex<Queue> = Mutex::new(Queue { now: None, waiting: Vec::new() });
/// one that was not seen for this long waits for its source: the others go on without it (a small host stands still for
/// up to 100 ms at a time)
const STUCK: Duration = Duration::from_millis(300);

fn queue() -> MutexGuard<'static, Queue> { QUEUE.lock().unwrap_or_else(|e| e.into_inner()) }

impl Queue {
    fn first(&self) -> Option<&Waiting> { self.waiting.iter().min_by_key(|w| w.dry) }
    /// Some: it is the turn of `id` now
    fn try_take(&mut self, id: u64) -> Option<Turn> {
        if self.now.is_some_and(|(_, seen)| seen.elapsed() < STUCK) || self.first().is_some_and(|w| w.id != id) { return None; }
        self.waiting.retain(|w| w.id != id);
        self.now = Some((id, Instant::now()));
        Some(Turn(id))
    }
}

impl Turn {
    /// Waits for the turn. `ready`: this much audio is still there for the rooms.
    pub fn take(ready: Duration) -> Turn {
        static ID: AtomicU64 = AtomicU64::new(0);
        let id = ID.fetch_add(1, Relaxed);
        queue().waiting.push(Waiting { id, dry: Instant::now() + ready, thread: std::thread::current() });
        loop {
            if let Some(t) = queue().try_take(id) { return t; }
            std::thread::park_timeout(STUCK);
        }
    }
    /// Call it now and then while working. False: somebody else needs the turn more (or has taken it already).
    pub fn keep(&self, ready: Duration, done_enough: bool) -> bool {
        let mut q = queue();
        if q.now.is_none_or(|(id, _)| id != self.0) { return false; }
        if done_enough && q.first().is_some_and(|w| w.dry < Instant::now() + ready) { return false; }
        q.now = Some((self.0, Instant::now()));
        true
    }
}
impl Drop for Turn {
    fn drop(&mut self) {
        let mut q = queue();
        if q.now.is_none_or(|(id, _)| id != self.0) { return; }
        q.now = None;
        if let Some(w) = q.first() { w.thread.unpark(); }
    }
}

// ------------------------------------------------------------------ how good
/// Opus settings of a small host, from the best to the cheapest. Measured per song on one core: 0.52, 0.31, 0.25, 0.16 %
/// (the first at 128 kbit/s and complexity 4; 144 and 1, the default now, take a fifth less).
/// (complexity, kbit/s at most, stereo); the first is what is configured.
const LEVELS: [(i32, i32, bool); 4] = [(10, 510, true), (0, 128, true), (0, 80, true), (0, 64, false)];

/// One level for all rooms. When a writer cannot keep up it goes down at once: a little less treble, or mono, is heard by
/// few, gaps are heard by all. It goes up again after a quiet while, and that while gets longer each time it was too early.
struct Level { now: usize, last: Instant, changed: Instant, calm_since: Instant, wait: Duration }
const CALM: Duration = Duration::from_secs(20);

impl Level {
    fn new(t: Instant) -> Self { Self { now: 0, last: t, changed: t, calm_since: t, wait: CALM } }
    /// a writer looks: is it `behind` (nearly nothing ready), or `well` off?
    fn seen(&mut self, t: Instant, behind: bool, well: bool) -> usize {
        // nothing was encoded for a while: whatever it was, it is over
        if self.now > 0 && t - self.last > CALM { (self.now, self.changed, self.calm_since) = (0, t, t); }
        self.last = t;
        if !well { self.calm_since = t; }
        if behind && self.now + 1 < LEVELS.len() && t - self.changed > Duration::from_secs(2) {
            // too early up?
            self.wait = if t - self.changed < Duration::from_secs(90) { (self.wait * 2).min(CALM * 30) } else { CALM };
            self.now += 1;
            (self.changed, self.calm_since) = (t, t);
            tracing::debug!("small host: too little CPU for all songs, encoding level {} of {}", self.now, LEVELS.len() - 1);
        } else if self.now > 0 && t - self.calm_since > self.wait {
            self.now -= 1;
            (self.changed, self.calm_since) = (t, t);
            tracing::debug!("small host: time to spare, encoding level {}", self.now);
        }
        self.now
    }
}

static LEVEL: Mutex<Option<Level>> = Mutex::new(None);

/// is there time to encode with the configured quality?
fn at_ease() -> bool { LEVEL.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_none_or(|l| l.now == 0 || l.last.elapsed() > CALM) }

/// `ready`: packets this writer has ready; `playing`: its rooms are past the start of the song.
/// (complexity, bit/s, stereo) for the next packets.
pub fn quality(ready: usize, playing: bool, complexity: i32, bitrate: i32, crowded: bool) -> (i32, i32, bool) {
    if !cpushare::small() { return (complexity, bitrate, true); }
    let t = Instant::now();
    // a song that comes too slowly from its server is no reason to encode the others worse
    let behind = playing && ready < LOW && cpushare::is_short();
    let now = LEVEL.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(|| Level::new(t)).seen(t, behind, !playing || ready >= 150);
    let (c, kbps, stereo) = LEVELS[now.max(crowded as usize)];
    (complexity.min(c), bitrate.min(kbps * 1000), stereo)
}

// ------------------------------------------------------------------ the reader
/// One room's view of a song: an Opus file with packets of 20 ms.
pub struct Reader { song: Arc<Song>, id: u64, at: usize, tracks: [Track; 1], meta: MetadataLog }

impl Reader {
    pub fn len_ms(&self) -> Option<u64> { self.song.len_ms }
    fn moved(&mut self, s: &mut State, to: usize) {
        self.at = to;
        if let Some(r) = s.readers.iter_mut().find(|r| r.0 == self.id) { r.1 = to; }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let mut s = self.song.state();
        s.readers.retain(|r| r.0 != self.id);
        s.used = Instant::now();
        drop(s);
        self.song.less.notify_all();
    }
}

fn io(kind: std::io::ErrorKind, text: String) -> SymError { SymError::IoError(std::io::Error::new(kind, text)) }

impl FormatReader for Reader {
    fn try_new(_: MediaSourceStream, _: &FormatOptions) -> SymResult<Self> { symphonia::core::errors::unsupported_error("songs: made by the store only") }
    fn cues(&self) -> &[Cue] { &[] }
    fn metadata(&mut self) -> Metadata<'_> { self.meta.metadata() }
    fn tracks(&self) -> &[Track] { &self.tracks }
    fn into_inner(self: Box<Self>) -> MediaSourceStream { MediaSourceStream::new(Box::new(ReadOnlySource::new(std::io::empty())), Default::default()) }

    fn seek(&mut self, _: SeekMode, to: SeekTo) -> SymResult<SeekedTo> {
        let ms = match to { SeekTo::Time { time, .. } => time.seconds * 1000 + (time.frac * 1000.0).round() as u64, SeekTo::TimeStamp { ts, .. } => ts / 48 };
        let song = self.song.clone();
        let mut s = song.state();
        let Some(at) = place(&s, ms) else { return seek_error(SeekErrorKind::OutOfRange) };
        self.moved(&mut s, at);
        drop(s);
        song.less.notify_all();
        Ok(SeekedTo { track_id: 0, required_ts: ms * 48, actual_ts: at as u64 * SAMPLES })
    }

    fn next_packet(&mut self) -> SymResult<Packet> {
        let song = self.song.clone();
        let mut s = song.state();
        let mut t0: Option<Instant> = None;
        loop {
            if self.at < s.p.count {
                let p = Packet::new_from_slice(0, self.at as u64 * SAMPLES, SAMPLES, s.p.get(self.at));
                let to = self.at + 1;
                self.moved(&mut s, to);
                let writing = s.end.is_none();
                drop(s);
                // the writer looks again now and then
                if writing && to.is_multiple_of(16) { song.less.notify_all(); }
                return Ok(p);
            }
            match &s.end {
                Some(Ok(())) => return Err(io(std::io::ErrorKind::UnexpectedEof, "end of song".into())),
                Some(Err(e)) => return Err(io(std::io::ErrorKind::Other, e.clone())),
                None if t0.get_or_insert_with(Instant::now).elapsed() > PATIENCE => return Err(io(std::io::ErrorKind::TimedOut, "the song does not get on".into())),
                None => {}
            }
            song.less.notify_all();
            s = song.more.wait_timeout(s, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use symphonia::core::units::Time;

    fn write(b: Begin) -> (Arc<Song>, Reader) { match b { Begin::Write(s, r) => (s, r), Begin::Read(_) => panic!("read"), Begin::No => panic!("no") } }
    fn to(ms: u64) -> SeekTo { SeekTo::Time { time: Time::new(ms / 1000, (ms % 1000) as f64 / 1000.0), track_id: Some(0) } }
    fn is_eof(e: SymError) -> bool { matches!(e, SymError::IoError(e) if e.kind() == std::io::ErrorKind::UnexpectedEof) }

    #[test]
    fn packets_come_back_as_they_were_put_in() {
        let mut p = Packets::default();
        let all: Vec<Vec<u8>> = (0..1000usize).map(|i| vec![i as u8; i * 7 % 400]).collect();
        for x in &all { p.push(x); }
        for (i, x) in all.iter().enumerate() { assert_eq!(p.get(i), &x[..], "{i}"); }
        let net: usize = all.iter().map(|x| x.len() + 4).sum();
        assert!(p.bytes() as usize <= net + net / 5 + 100_000, "{} for {net}", p.bytes());
    }

    #[test]
    fn the_second_time_counts() {
        let mut asked = Vec::new();
        assert!(!asked_again(&mut asked, "x") && !asked_again(&mut asked, "y") && asked_again(&mut asked, "x") && asked_again(&mut asked, "x"));
        for i in 0..2 * ASKED_MOST { asked_again(&mut asked, &i.to_string()); }
        assert_eq!(asked.len(), ASKED_MOST);
        assert!(!asked_again(&mut asked, "x"));
    }

    #[test]
    fn songs_that_nobody_hears_are_forgotten() {
        let mut all = Vec::new();
        let (song, a) = write(begin_in(&mut all, 10 << 20, "x", Some(2_000), 128_000));
        song.push(&[1; 8], &[8]);
        song.finish(Ok(()));
        forget_in(&mut all, Duration::ZERO);
        assert_eq!(all.len(), 1, "a room is still playing it");
        drop(a);
        forget_in(&mut all, Duration::from_secs(60));
        assert_eq!(all.len(), 1, "it may be on repeat");
        std::thread::sleep(Duration::from_millis(5));
        forget_in(&mut all, Duration::from_millis(1));
        assert!(all.is_empty());
    }

    #[test]
    fn two_rooms_read_what_one_writer_writes() {
        let mut all = Vec::new();
        let (song, mut a) = write(begin_in(&mut all, 10 << 20, "x", Some(2_000), 128_000));
        let Begin::Read(mut b) = begin_in(&mut all, 10 << 20, "x", Some(2_000), 128_000) else { panic!() };
        assert_eq!(song.need(), (Need::Lead(0), 0));
        for i in 0..25u8 { song.push(&[2 * i, 2 * i, 2 * i + 1, 2 * i + 1], &[2, 4]); }
        for i in 0..30u8 { assert_eq!(&*a.next_packet().unwrap().data, &[i, i]); }
        assert_eq!(&*b.next_packet().unwrap().data, &[0, 0]);
        assert_eq!(song.need(), (Need::Lead(20), 30), "the room that is furthest counts");
        // not there yet; back is always possible
        assert!(b.seek(SeekMode::Accurate, to(1_500)).is_err());
        assert_eq!(&*b.next_packet().unwrap().data, &[1, 1], "a refused seek changes nothing");
        b.seek(SeekMode::Accurate, to(800)).unwrap();
        assert_eq!(&*b.next_packet().unwrap().data, &[40, 40]);
        song.finish(Ok(()));
        b.seek(SeekMode::Accurate, to(60_000)).unwrap();
        assert!(is_eof(b.next_packet().err().unwrap()));
        for i in 30..50u8 { assert_eq!(&*a.next_packet().unwrap().data, &[i, i]); }
        assert!(is_eof(a.next_packet().err().unwrap()));
        drop((a, b));
        // later: all of it is there at once
        let Begin::Read(mut c) = begin_in(&mut all, 10 << 20, "x", Some(2_000), 128_000) else { panic!() };
        assert_eq!(&*c.next_packet().unwrap().data, &[0, 0]);
    }

    #[test]
    fn a_song_written_in_a_hurry_is_written_again_when_there_is_time() {
        let mut all = Vec::new();
        let (song, a) = write(begin_in(&mut all, 10 << 20, "x", Some(2_000), 128_000));
        song.is_poor();
        song.push(&[1, 2], &[1, 2]);
        assert!(find_in(&mut all, "x", 0, true).is_some(), "it is still being written");
        song.finish(Ok(()));
        assert!(find_in(&mut all, "x", 0, true).is_some(), "somebody listens to it");
        drop(a);
        assert!(find_in(&mut all, "x", 0, false).is_some(), "no time for it");
        assert!(find_in(&mut all, "x", 20, true).is_some(), "from the middle on it cannot be written");
        assert!(find_in(&mut all, "x", 0, true).is_none() && all.is_empty());
        // one that is as it should be stays
        let (song, a) = write(begin_in(&mut all, 10 << 20, "x", Some(2_000), 128_000));
        song.finish(Ok(()));
        drop(a);
        assert!(find_in(&mut all, "x", 0, true).is_some());
    }

    #[test]
    fn after_a_rest_the_best_quality_is_tried_first() {
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);
        let mut l = Level::new(t);
        for s in 1..4 { l.seen(at(s * 3000), true, false); }
        assert_eq!(l.now, 3);
        assert_eq!(l.seen(at(20_000), false, false), 3, "others were at it all the time");
        assert_eq!(l.seen(at(41_000), false, false), 0);
    }

    #[test]
    fn a_reader_waits_for_the_writer_and_hears_of_its_failure() {
        let (song, mut a) = write(begin_in(&mut Vec::new(), 10 << 20, "y", Some(2_000), 128_000));
        let w = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            song.push(&[1], &[1]);
            std::thread::sleep(Duration::from_millis(60));
            song.finish(Err("connection lost".into()));
        });
        assert_eq!(&*a.next_packet().unwrap().data, &[1]);
        assert!(a.next_packet().err().unwrap().to_string().contains("connection lost"));
        w.join().unwrap();
    }

    #[test]
    fn the_memory_is_limited() {
        let (mut all, room) = (Vec::new(), 5u64 << 19);   // 2.5 MB
        // about 1 MB each
        let add = |k: &str, all: &mut Vec<Arc<Song>>| { let (s, r) = write(begin_in(all, room, k, Some(60_000), 128_000)); for _ in 0..3000 { s.push(&[7; 320], &[320]); } s.finish(Ok(())); r };
        let a = add("a", &mut all);
        drop(add("b", &mut all));
        std::thread::sleep(Duration::from_millis(5));
        let c = add("c", &mut all);
        let names = |all: &Vec<Arc<Song>>| { let mut v: Vec<String> = all.iter().map(|s| s.key.clone()).collect(); v.sort(); v.join("") };
        assert_eq!(names(&all), "ac", "nobody was listening to b");
        assert!(matches!(begin_in(&mut all, room, "d", Some(60_000), 128_000), Begin::No), "a and c are being played");
        drop((a, c));
        assert!(matches!(begin_in(&mut all, room, "long", Some(16 * 60_000), 128_000), Begin::No));
        assert!(matches!(begin_in(&mut all, room, "endless", None, 128_000), Begin::No));
        assert!(matches!(begin_in(&mut all, room, "d", Some(60_000), 128_000), Begin::Write(..)));
    }

    #[test]
    fn the_writer_that_runs_dry_first_is_next() {
        let sec = Duration::from_secs;
        let a = Turn::take(sec(5));
        assert!(a.keep(sec(5), true), "nobody else is waiting");
        let order = Arc::new(Mutex::new(Vec::new()));
        let waiting: Vec<_> = [4u64, 1, 3].into_iter().map(|s| {
            let o = order.clone();
            std::thread::spawn(move || { let t = Turn::take(sec(s)); o.lock().unwrap().push(s); std::thread::sleep(Duration::from_millis(10)); drop(t); })
        }).collect();
        while queue().waiting.len() < 3 { std::thread::yield_now(); }
        assert!(a.keep(sec(5), false), "not enough done yet");
        assert!(!a.keep(sec(5), true) && a.keep(Duration::ZERO, true));
        drop(a);
        for w in waiting { w.join().unwrap(); }
        assert_eq!(*order.lock().unwrap(), [1, 3, 4]);
        // one that hangs in its source does not stop the others, and what it does later counts for nothing
        let stuck = Turn::take(sec(1));
        let t0 = Instant::now();
        let b = Turn::take(sec(1));
        assert!(t0.elapsed() >= STUCK / 2 && !stuck.keep(sec(1), false));
        drop(stuck);
        assert!(b.keep(sec(1), false));
    }

    #[test]
    fn the_level_falls_fast_and_rises_slowly() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut l = Level::new(t);
        assert_eq!(l.seen(at(1), true, false), 0, "not within the first moments");
        assert_eq!(l.seen(at(3), true, false), 1);
        assert_eq!(l.seen(at(4), true, false), 1);
        assert_eq!(l.seen(at(6), true, false), 2);
        assert_eq!(l.seen(at(20), false, true), 2);
        // it was too little within 90 s twice: 80 s of quiet before the next try
        for s in 21..=80 { assert_eq!(l.seen(at(s), false, true), 2); }
        assert_eq!(l.seen(at(81), false, false), 2, "not that quiet");
        for s in 82..=160 { assert_eq!(l.seen(at(s), false, true), 2); }
        assert_eq!(l.seen(at(162), false, true), 1);
        for s in 163..600 { l.seen(at(s), false, true); }
        assert_eq!(l.now, 0);
        for s in 600..700 { l.seen(at(s), true, false); }
        assert_eq!(l.now, LEVELS.len() - 1);
    }
}
