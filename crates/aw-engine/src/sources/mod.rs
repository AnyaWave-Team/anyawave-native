//! Audio sources: plain HTTP(S) (seekable via Range requests), live radio streams (`<url>#aw-live`: endless, reconnects,
//! also reads SHOUTcast 1 "ICY 200 OK" answers) and SoundCloud (search / resolve / stream).
//! Plugins can register ONE URL resolver (see `set_url_resolver`): it may rewrite a special URL into a playable one
//! right before it is opened (used to match Spotify / YouTube / Apple Music metadata to a SoundCloud track).
pub mod fmp4;
pub mod hls;
pub mod http;
pub mod net;
pub mod parts;
pub mod shortcut;
pub mod slimjson;
pub mod soundcloud;

use parts::Parts;
use soundcloud::Stream;
use std::{io::Read, sync::{Arc, Mutex, OnceLock}, time::{Duration, Instant}};
use symphonia::core::io::{MediaSource, ReadOnlySource};

/// `Some(Ok(url))` = open this URL instead, `Some(Err(e))` = fail with `e`, `None` = not mine, open `u` as is
pub type UrlResolver = fn(&str) -> Option<Result<String, String>>;
static RESOLVER: OnceLock<UrlResolver> = OnceLock::new();

pub fn set_url_resolver(f: UrlResolver) {
    let _ = RESOLVER.set(f);
}

/// told about a URL whose resolved address could not be opened, so that the resolver does not give it again
static OPEN_FAILED: OnceLock<fn(&str)> = OnceLock::new();

pub fn set_open_failed(f: fn(&str)) {
    let _ = OPEN_FAILED.set(f);
}

/// address of a file -> that of the lossless one it was made from, and how many bytes of it a second of sound takes.
/// None: there is none, or nobody knows.
pub type Original = fn(&str) -> Option<(String, u64)>;
static ORIGINAL: OnceLock<Original> = OnceLock::new();

pub fn set_original(f: Original) { let _ = ORIGINAL.set(f); }

/// (address asked for, address it was resolved to) -> what identifies the song, always the same for the same audio.
/// None: not known, the song is not shared between rooms (see songs.rs).
pub type SongKey = fn(&str, &str) -> Option<String>;
static SONG_KEY: OnceLock<SongKey> = OnceLock::new();

pub fn set_song_key(f: SongKey) { let _ = SONG_KEY.set(f); }

/// For a track that rooms may share: the address to open (looked up here, open that one) and its key, if it has one.
/// None: rooms share nothing.
pub fn look_up(u: &str) -> Option<Result<(String, Option<String>), String>> {
    let f = SONG_KEY.get()?;
    let real = match RESOLVER.get().and_then(|r| r(u)) { Some(Ok(r)) => r, Some(Err(e)) => return Some(Err(e)), None => u.to_string() };
    let key = f(u, &real);
    Some(Ok((real, key)))
}

/// The address `real` that `u` was resolved to could not be opened.
pub fn open_failed(u: &str, real: &str) { if u != real { if let Some(f) = OPEN_FAILED.get() { f(u) } } }

/// A resolver (plugin) marks a radio station's stream address with this suffix: the engine then opens it as a live
/// stream. The suffix is a URL fragment, so it is never sent to the server.
pub const LIVE_MARK: &str = "#aw-live";

/// A resolver marks a file whose first part is not the song (the opening scene of a music video) with this suffix and
/// the milliseconds to leave out: `<url>#aw-skip=41000`. For the player the track begins there.
/// `<url>#aw-skip=0+247000`: and it is 247 s long, whatever follows in the file (an album in one piece, a song in a loop).
/// `<url>#aw-skip=0*1.1107`: and it is played this much faster than it was recorded, the pitch goes along. That undoes what
/// the uploader did ("slowed", "sped up"). What is left out is counted in the file, the length as it is heard.
pub const SKIP_MARK: &str = "#aw-skip=";

/// its stream addresses redirect twice (see shortcut.rs)
const AUDIUS_HOST: &str = "api.audius.co";

/// which part of the file is the track: how much to leave out, how long it is when more follows, and how fast to play it
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Part {
    pub skip_ms: u64,
    pub len_ms: Option<u64>,
    pub speed: f64,
    /// how long the whole file is, when its playlist says so. What the player was told can be wrong: of a song that needs a
    /// subscription there are only 30 s.
    pub file_ms: Option<u64>,
}

impl Default for Part { fn default() -> Self { Self { skip_ms: 0, len_ms: None, speed: 1.0, file_ms: None } } }

/// the address without its mark, and what the mark says
pub fn split_part(u: &str) -> (&str, Part) {
    let read = |v: &str| -> Option<Part> {
        let (v, speed) = match v.split_once('*') { Some((v, s)) => (v, s.parse().ok().filter(|s| (0.5..=2.0).contains(s))?), None => (v, 1.0) };
        let (skip, len) = v.split_once('+').map_or((v, None), |(s, l)| (s, Some(l)));
        Some(Part { skip_ms: skip.parse().ok()?, len_ms: match len { Some(l) => Some(l.parse().ok()?), None => None }, speed, file_ms: None })
    };
    u.rsplit_once(SKIP_MARK).and_then(|(base, v)| Some((base, read(v)?))).unwrap_or((u, Part::default()))
}

/// what `open_url` gives, and the part of it that is the track
pub type Opened = (Box<dyn MediaSource>, Option<String>, Part);

fn ext_of_url(u: &str) -> Option<String> {
    let path = u.split('?').next().unwrap_or(u);
    std::path::Path::new(path).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase())
}

/// Open anything the player may be asked to play. Returns the byte source and a format hint (file extension).
/// Blocking: runs on the producer thread.
pub fn open_url(u: &str) -> Result<(Box<dyn MediaSource>, Option<String>), String> {
    open_track(u).map(|(src, ext, _)| (src, ext))
}

/// Like `open_url`, for who plays the track: it has to begin after the part to leave out.
pub fn open_track(u: &str) -> Result<Opened, String> {
    match RESOLVER.get().and_then(|f| f(u)) {
        Some(Ok(r)) => open_resolved(&r).inspect_err(|_| if let Some(f) = OPEN_FAILED.get() { f(u) }),
        Some(Err(e)) => Err(e),
        None => open_resolved(u),
    }
}

/// read of an original before it is trusted
const TRIAL: usize = 384 * 1024;
/// it must have come by then
const TRIAL_WAIT: Duration = Duration::from_secs(4);
/// no other original is tried for so long after one was too slow
const SLOW_PAUSE: Duration = Duration::from_secs(600);
static SLOW: Mutex<Option<Instant>> = Mutex::new(None);

/// The file from its start, if it comes at twice the speed that playing it takes. It cannot be moved within: to find a
/// place in a FLAC takes a dozen requests, one after the other.
fn on_trial(url: String, need: u64) -> Option<Box<dyn MediaSource>> {
    let paused = || SLOW.lock().unwrap_or_else(|p| p.into_inner());
    if paused().is_some_and(|t| t.elapsed() < SLOW_PAUSE) { return None; }
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new().name("aw-original".into()).stack_size(512 * 1024).spawn(move || {
        // Some(None): there, but too slow
        let tried = http::HttpSource::open(soundcloud::agent_waiting(8), &url).ok().map(|mut src| {
            let (since, mut head) = (Instant::now(), Vec::with_capacity(TRIAL));
            let fine = src.by_ref().take(TRIAL as u64).read_to_end(&mut head).is_ok();
            (fine && since.elapsed().as_secs_f64() * need as f64 * 2.0 <= TRIAL as f64).then(|| std::io::Cursor::new(head).chain(src))
        });
        let _ = tx.send(tried);
    }).ok()?;
    match rx.recv_timeout(TRIAL_WAIT) {
        Ok(Some(Some(src))) => Some(Box::new(ReadOnlySource::new(src))),
        Ok(None) => None,
        _ => { *paused() = Some(Instant::now()); None }
    }
}

/// For who wants the best there is and can wait a little: the lossless original of what `open_track` would open, if it has
/// one that comes fast enough, and the address `u` was resolved to, for `open_found`. Only for a track that is played from
/// the start of its file (`from_start`: it is played from its own start).
pub fn open_original(u: &str, from_start: bool) -> Result<(Option<Opened>, String), String> {
    let real = match RESOLVER.get().and_then(|f| f(u)) { Some(r) => r?, None => u.to_string() };
    let (file, part) = split_part(&real);
    let original = ORIGINAL.get().filter(|_| from_start && part.skip_ms == 0).and_then(|f| f(file))
        .and_then(|(o, need)| { let ext = ext_of_url(&o); on_trial(o, need).map(|src| (src, ext, part)) });
    Ok((original, real))
}

/// `open_track` for who knows already that `u` was resolved to `real`
pub fn open_found(u: &str, real: &str) -> Result<Opened, String> { open_resolved(real).inspect_err(|_| open_failed(u, real)) }

fn open_resolved(u: &str) -> Result<Opened, String> {
    let (u, part) = split_part(u);
    open_plain(u).map(|(src, ext, file_ms)| (src, ext, Part { file_ms, ..part }))
}

/// the bytes, their format and, if known, how long they play
type Plain = (Box<dyn MediaSource>, Option<String>, Option<u64>);

fn open_plain(u: &str) -> Result<Plain, String> {
    if let Some(base) = u.strip_suffix(LIVE_MARK) {
        return Ok((Box::new(http::LiveSource::open(base)?), ext_of_url(base), None));
    }
    // a server answers in 1 to 2 s or, now and then, not at all: ask again soon (the reader resumes where it stopped)
    let agent = soundcloud::patient(0);
    if soundcloud::is_soundcloud(u) {
        // the address may be known from a moment ago (the upload was compared with the song, now it is played)
        if let Some(s) = soundcloud::recent_stream(u) {
            if let Ok(o) = open_stream(agent.clone(), s) { return Ok(o); }
        }
        open_stream(agent.clone(), soundcloud::stream_for_permalink(&agent, u)?)
    } else {
        Ok((Box::new(http::HttpSource::open(agent, u)?), ext_of_url(u), None))
    }
}

/// What is opened before anybody asks for it, by its address. It is given once.
struct Ahead<T>(Mutex<Vec<(String, Arc<OnceLock<Mutex<Option<T>>>>, Instant)>>);

/// what was opened ahead is of use for so long
const AHEAD_KEEP: Duration = Duration::from_secs(20);

impl<T> Ahead<T> {
    const fn new() -> Self { Self(Mutex::new(Vec::new())) }

    fn open(&self, u: &str, f: impl FnOnce() -> T) {
        let slot = {
            let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
            g.retain(|(_, _, t)| t.elapsed() < AHEAD_KEEP);
            if g.iter().any(|(o, _, _)| o == u) { return; }
            let slot = Arc::default();
            g.push((u.to_string(), Arc::clone(&slot), Instant::now()));
            slot
        };
        slot.get_or_init(|| Mutex::new(Some(f())));
    }

    /// Waits for it when it is being opened just now.
    fn take(&self, u: &str, f: impl Fn() -> T) -> T {
        let slot = {
            let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
            g.iter().position(|(o, _, t)| o == u && t.elapsed() < AHEAD_KEEP).map(|i| g.swap_remove(i).1)
        };
        slot.and_then(|s| s.get_or_init(|| Mutex::new(Some(f()))).lock().unwrap_or_else(|p| p.into_inner()).take()).unwrap_or_else(f)
    }
}

type OpenedParts = Result<Option<Parts>, String>;
static AHEAD: Ahead<OpenedParts> = Ahead::new();

/// Opens an upload for the `open_parts` that will follow. Blocking.
pub fn open_ahead(u: &str) { if soundcloud::is_soundcloud(u) { AHEAD.open(u, || open_parts_now(u)); } }

/// An upload whose pieces can be fetched in any order. None: it is not to be had like that, `open_url` opens it. Blocking.
/// (Measured: the servers of Audius take longer for many pieces than for one long answer.)
pub fn open_parts(u: &str) -> Result<Option<Parts>, String> {
    if !soundcloud::is_soundcloud(u) { return Ok(None); }
    AHEAD.take(u, || open_parts_now(u))
}

fn open_parts_now(u: &str) -> OpenedParts {
    let agent = soundcloud::patient(0);
    let s = match soundcloud::recent_stream(u) { Some(s) => s, None => soundcloud::stream_for_permalink(&agent, u)? };
    let p = match s { Stream::Hls { url, ext } => Parts::open(agent, &url, ext), Stream::Progressive(url) => Parts::open_mp3(agent, &url) };
    Ok(p.inspect_err(|e| tracing::debug!("{e}: it is read from its start")).ok())
}

/// An MP3 file from byte `pos` on, see `HttpSource::open_at`. Blocking.
pub fn open_mp3_at(u: &str, pos: u64, size: u64) -> Result<Box<dyn MediaSource>, String> {
    Ok(Box::new(http::HttpSource::open_at(soundcloud::agent_waiting(6), u, pos, size)?))
}

fn open_stream(agent: ureq::Agent, s: Stream) -> Result<Plain, String> {
    Ok(match s {
        Stream::Progressive(url) => (Box::new(http::HttpSource::open(agent, &url)?), Some("mp3".into()), None),
        // ext is "mp3" for MP3-over-HLS and "aac" for AAC-over-HLS (hls.rs turns the fMP4 fragments into ADTS)
        Stream::Hls { url, ext } => {
            let hls = hls::HlsReader::open(agent, &url)?;
            let len_ms = hls.len_ms;
            (Box::new(ReadOnlySource::new(hls)), Some(ext.into()), len_ms)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn what_is_opened_ahead_is_opened_once() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        let (a, n) = (Ahead::new(), AtomicUsize::new(0));
        let slow = || { std::thread::sleep(Duration::from_millis(60)); n.fetch_add(1, Relaxed) };
        std::thread::scope(|s| {
            s.spawn(|| a.open("x", slow));
            while a.0.lock().unwrap().is_empty() { std::thread::yield_now(); }
            assert_eq!((a.take("x", slow), n.load(Relaxed)), (0, 1), "it waits for the one that is on its way");
        });
        assert_eq!((a.take("x", slow), a.take("y", slow)), (1, 2), "it is given once");
    }

    #[test]
    fn the_part_to_leave_out_is_read_from_the_address() {
        assert_eq!(split_part("https://a.b/c?d=e#aw-skip=41000"), ("https://a.b/c?d=e", Part { skip_ms: 41_000, ..Part::default() }));
        assert_eq!(split_part("https://a.b/c#aw-skip=0+247000"), ("https://a.b/c", Part { len_ms: Some(247_000), ..Part::default() }));
        assert_eq!(split_part("https://a.b/c#aw-skip=0*1.1107"), ("https://a.b/c", Part { speed: 1.1107, ..Part::default() }));
        assert_eq!(split_part("https://a.b/c#aw-skip=5+70*0.9"), ("https://a.b/c", Part { skip_ms: 5, len_ms: Some(70), speed: 0.9, file_ms: None }));
        for u in ["https://a.b/c", "https://a.b/c#aw-skip=", "https://a.b/c#aw-skip=-5", "https://a.b/c#aw-skip=5+", "https://a.b/c#aw-skip=5*", "https://a.b/c#aw-skip=5*0", "https://a.b/c#aw-skip=5*NaN", "https://a.b/c#aw-live"] { assert_eq!(split_part(u), (u, Part::default())); }
    }

    /// a radio address must reach `LiveSource`: only that one understands the SHOUTcast 1 "ICY 200 OK" answer
    #[test]
    fn a_live_marked_url_is_opened_as_a_live_stream() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            while let Ok((mut s, _)) = l.accept() {
                let _ = s.read(&mut [0u8; 4096]);
                let _ = s.write_all(b"ICY 200 OK\r\nContent-Type: audio/mpeg\r\n\r\nABCDEFGH");
            }
        });
        let (mut src, ext) = open_url(&format!("http://127.0.0.1:{port}/jazz.mp3{LIVE_MARK}")).map_err(|e| panic!("{e}")).unwrap();
        assert_eq!(ext.as_deref(), Some("mp3"));
        assert!(!src.is_seekable());
        assert_eq!(src.byte_len(), None);
        let mut buf = [0u8; 8];
        src.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"ABCDEFGH");
    }
}
