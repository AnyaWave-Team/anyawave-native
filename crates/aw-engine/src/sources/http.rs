//! HTTP source with real seeking: every seek re-opens the stream with a `Range:` request.
//! Servers that ignore Range are still playable, just not seekable.
//!
//! Robustness: a background thread reads the body ahead of the decoder (256 KB to 1 MB), so a short network hiccup
//! no longer drains the audio buffer (= stutter). If the connection breaks or the server cuts the body short, the
//! thread reconnects with `Range: bytes=<position>-` (up to 4 tries with a growing pause) and carries on. The same when
//! nothing comes any more for 5 s: that is less than what is kept in front of the decoder, so nobody hears it.
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use symphonia::core::io::MediaSource;
use super::{shortcut, soundcloud, AUDIUS_HOST};
use crate::cpushare;

/// most bytes taken from the connection at once (a TLS record is never longer)
const CHUNK: usize = 16 * 1024;
const AHEAD_MIN: usize = 256 * 1024;
const AHEAD_MAX: usize = 1024 * 1024;
/// the max mode takes a song into memory as fast as it comes, so much of it at most: a FLAC of ten minutes or more
const WHOLE_MAX: u64 = 96 << 20;
const WAITS_MS: [u64; 4] = [150, 400, 1000, 2000];

type Body = Box<dyn Read + Send + Sync>;

/// most bytes one finite source may deliver (AW_MAX_SOURCE_MB, default 1024). Live radio is not limited.
fn max_bytes() -> u64 { std::env::var("AW_MAX_SOURCE_MB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(1024).saturating_mul(1 << 20) }

/// pause before the next try; false = out of tries (or the reader was dropped)
fn wait_retry(fails: &mut usize, tx: &Feed) -> bool {
    if *fails >= WAITS_MS.len() || tx.stopped() { return false; }
    std::thread::sleep(Duration::from_millis(WAITS_MS[*fails]));
    *fails += 1;
    true
}

/// The body from byte `pos` on, by the shorter way if one is known.
fn fetch(agent: &ureq::Agent, url: &str, pos: u64) -> io::Result<Body> {
    if let Some(short) = shortcut::find(url) {
        match fetch_at(agent, &short, pos) { Ok(b) => return Ok(b), Err(_) => shortcut::drop_it(url) }
    }
    fetch_at(agent, url, pos)
}

fn fetch_at(agent: &ureq::Agent, url: &str, pos: u64) -> io::Result<Body> {
    let r = agent.get(url).set("Range", &format!("bytes={pos}-")).call()
        .map_err(|e| io::Error::other(e.to_string()))?;
    if pos > 0 && r.status() != 206 { return Err(io::Error::other("range not honoured")); }
    Ok(r.into_reader())
}

/// The bytes between the download thread and the decoder: one ring, allocated once.
struct Ring {
    buf: Vec<u8>,
    head: usize,
    len: usize,
    /// the download is over; what is in the ring can still be read
    over: bool,
    error: Option<io::Error>,
    /// the reader is gone
    stop: bool,
}

struct Shared { ring: Mutex<Ring>, filled: Condvar, drained: Condvar, stop: AtomicBool }

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Ring> { self.ring.lock().unwrap_or_else(|e| e.into_inner()) }
}

/// Writing end, owned by the download thread. The stream ends when it is dropped.
struct Feed(Arc<Shared>);

impl Feed {
    fn stopped(&self) -> bool { self.0.stop.load(Relaxed) }

    /// Waits for room. false = the reader was dropped (seek / track change).
    fn send(&self, mut data: &[u8]) -> bool {
        let mut r = self.0.lock();
        while !data.is_empty() {
            let cap = r.buf.len();
            if r.len == cap {
                // refill in larger pieces instead of waking up for every few bytes the decoder takes
                while r.len > refill_at(cap) && !r.stop { r = self.0.drained.wait(r).unwrap_or_else(|e| e.into_inner()); }
            }
            if r.stop { return false; }
            let at = (r.head + r.len) % cap;
            let n = data.len().min(cap - r.len).min(cap - at);
            r.buf[at..at + n].copy_from_slice(&data[..n]);
            r.len += n;
            data = &data[n..];
            self.0.filled.notify_one();
        }
        !r.stop
    }

    fn fail(&self, e: io::Error) { self.0.lock().error = Some(e); }
}

impl Drop for Feed {
    fn drop(&mut self) { self.0.lock().over = true; self.0.filled.notify_one(); }
}

/// Receiving end of the background download.
struct Ahead(Arc<Shared>);

impl Drop for Ahead {
    fn drop(&mut self) {
        self.0.stop.store(true, Relaxed);
        self.0.lock().stop = true;
        self.0.drained.notify_one();
    }
}

fn ahead_ring(size: usize) -> (Feed, Ahead) {
    let ring = Ring { buf: vec![0; size.max(1)], head: 0, len: 0, over: false, error: None, stop: false };
    let s = Arc::new(Shared { ring: Mutex::new(ring), filled: Condvar::new(), drained: Condvar::new(), stop: AtomicBool::new(false) });
    (Feed(s.clone()), Ahead(s))
}

/// a full ring is filled again once no more than this is left in it
fn refill_at(size: usize) -> usize { size - (size / 4).max(1) }

/// How much is downloaded in front of the decoder: 1/16 of the file (about 15 s of a 4 minute song, whatever its
/// bitrate) within limits, and never more than is left of it. `whole`: all of it.
fn ahead_size(len: Option<u64>, pos: u64, whole: bool) -> usize {
    match len {
        Some(l) if whole => l.saturating_sub(pos).min(WHOLE_MAX) as usize,
        Some(l) => (l / 16).clamp(AHEAD_MIN as u64, AHEAD_MAX as u64).min(l.saturating_sub(pos)) as usize,
        None => AHEAD_MIN,
    }
}

impl Ahead {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() { return Ok(0); }
        let mut r = self.0.lock();
        while r.len == 0 {
            if let Some(e) = r.error.take() { return Err(e); }
            if r.over { return Ok(0); }
            r = self.0.filled.wait(r).unwrap_or_else(|e| e.into_inner());
        }
        let (cap, head) = (r.buf.len(), r.head);
        let n = r.len.min(out.len()).min(cap - head);
        out[..n].copy_from_slice(&r.buf[head..head + n]);
        r.head = (head + n) % cap;
        r.len -= n;
        if r.len <= refill_at(cap) { self.0.drained.notify_one(); }
        Ok(n)
    }
}

fn cut_short() -> io::Error { io::Error::new(io::ErrorKind::ConnectionAborted, "the server cut the stream short") }

/// Start the download thread at byte `pos`. `first` = an already open response body for that position.
fn spawn_ahead(url: String, len: Option<u64>, seekable: bool, mut pos: u64, first: Option<Body>) -> io::Result<Ahead> {
    let (tx, ahead) = ahead_ring(ahead_size(len, pos, cpushare::max() && !cpushare::is_background()));
    std::thread::Builder::new().name("aw-http".into()).stack_size(512 * 1024).spawn(move || {
        let mut rd: Option<Body> = first;
        let mut fails = 0usize;
        let mut buf = [0u8; CHUNK];
        loop {
            if tx.stopped() { return; }
            if len.map(|l| pos >= l).unwrap_or(false) { return; }      // every byte delivered
            if rd.is_none() {
                match fetch(&soundcloud::patient(fails.saturating_sub(1)), &url, pos) {
                    Ok(r) => rd = Some(r),
                    Err(e) => {
                        if !wait_retry(&mut fails, &tx) { tx.fail(e); return; }
                        continue;
                    }
                }
            }
            let res = match rd.as_mut() { Some(r) => r.read(&mut buf), None => continue };
            match res {
                Ok(0) => match len {
                    // the server closed early although we know the total size: reconnect where we stopped
                    Some(l) if pos < l && seekable => {
                        rd = None;
                        if !wait_retry(&mut fails, &tx) {
                            tx.fail(cut_short());
                            return;
                        }
                    }
                    Some(l) if pos < l => { tx.fail(cut_short()); return; }
                    _ => return,
                },
                Ok(n) => {
                    fails = 0;
                    pos += n as u64;
                    if !tx.send(&buf[..n]) { return; }           // reader dropped (seek / track change)
                }
                Err(e) => {
                    rd = None;
                    // cannot resume a non-seekable stream; otherwise reconnect
                    if !seekable || !wait_retry(&mut fails, &tx) {
                        // The demuxer takes this kind for the end of the file. It is not: some of the song is missing
                        let early = e.kind() == io::ErrorKind::UnexpectedEof && len.is_some_and(|l| pos < l);
                        tx.fail(if early { cut_short() } else { e });
                        return;
                    }
                }
            }
        }
    })?;
    Ok(ahead)
}

/// first request, with up to 2 retries for network errors, HTTP 429 and 5xx
fn first_request(agent: &ureq::Agent, url: &str, range: &str) -> Result<ureq::Response, String> {
    let mut fails = 0usize;
    let mut agent = agent.clone();
    loop {
        match agent.get(url).set("Range", range).call() {
            Ok(r) => return Ok(r),
            Err(e) => {
                let retry = match &e {
                    ureq::Error::Status(c, _) => *c == 429 || *c >= 500,
                    ureq::Error::Transport(_) => true,
                };
                if !retry || fails >= 2 { return Err(format!("http: {e}")); }
                std::thread::sleep(Duration::from_millis(WAITS_MS[fails]));
                fails += 1;
                agent = soundcloud::patient(fails);
            }
        }
    }
}

/// a shorter way that has not answered by then is not worth waiting for alone
const SHORT_WAIT: Duration = Duration::from_millis(500);

/// The first request by the shorter way if one is known. When that is slow or fails the usual way is tried beside it,
/// and who answers first is taken.
fn open_soonest(agent: &ureq::Agent, url: &str, range: &str) -> Result<ureq::Response, String> {
    let Some(short) = shortcut::find(url) else { return first_request(agent, url, range) };
    let (tx, rx) = mpsc::channel();
    let ask = |to: String, usual: bool| {
        let (agent, tx, range) = (agent.clone(), tx.clone(), range.to_string());
        std::thread::Builder::new().name("aw-open".into()).stack_size(512 * 1024).spawn(move || {
            let r = if usual { first_request(&agent, &to, &range) } else {
                match agent.get(&to).set("Range", &range).call() {
                    Ok(r) if r.status() == 206 => Ok(r),
                    // the usual servers all honour the range
                    Ok(r) => Err(format!("http: status {} instead of 206", r.status())),
                    Err(e) => Err(format!("http: {e}")),
                }
            };
            let _ = tx.send((usual, r));
        }).map_err(|e| format!("http: cannot start a thread: {e}"))
    };
    ask(short, false)?;
    let early = rx.recv_timeout(SHORT_WAIT);
    if let Ok((_, Ok(r))) = early { return Ok(r); }
    if early.is_ok() { shortcut::drop_it(url); }
    ask(url.to_string(), true)?;
    drop(tx);
    let mut why = "http: the request ended early".to_string();
    // ends when both have answered
    for (usual, r) in std::iter::from_fn(|| rx.recv().ok()) {
        match r {
            Ok(r) => return Ok(r),
            Err(e) if usual => why = e,
            Err(_) => shortcut::drop_it(url),
        }
    }
    Err(why)
}

/// The first `n` bytes of a file, the size of all of it, and the address that has it.
pub(super) fn first_part(agent: &ureq::Agent, url: &str, n: u64) -> Result<(String, u64, Vec<u8>), String> {
    let r = open_soonest(agent, url, &format!("bytes=0-{}", n - 1))?;
    learn_way(url, &r);
    let size = total_of(&r).filter(|_| r.status() == 206).ok_or("http: range not honoured")?;
    let (at, mut v) = (r.get_url().to_string(), Vec::new());
    r.into_reader().take(n).read_to_end(&mut v).map_err(|e| format!("http: {e}"))?;
    Ok((at, size, v))
}

/// These bytes of a file, both ends included.
pub(super) fn part(agent: &ureq::Agent, url: &str, from: u64, to: u64) -> Result<Vec<u8>, String> {
    let mut why = String::new();
    for _ in 0..2 {
        let r = first_request(agent, url, &format!("bytes={from}-{to}"))?;
        if r.status() != 206 { return Err("http: range not honoured".into()); }
        let mut v = Vec::with_capacity((to + 1 - from) as usize);
        match r.into_reader().take(to + 1 - from).read_to_end(&mut v) {
            Ok(n) if n as u64 == to + 1 - from => return Ok(v),
            Ok(n) => why = format!("http: {n} bytes instead of {}", to + 1 - from),
            Err(e) => why = format!("http: {e}"),
        }
    }
    Err(why)
}

pub struct HttpSource {
    url: String,
    len: Option<u64>,
    seekable: bool,
    /// position in the file; the reader is told positions that start after `skip`
    pos: u64,
    /// bytes left out at the start of the file
    skip: u64,
    ahead: Option<Ahead>,
}

/// An ID3v2 header that announces zero bytes of tags. Deezer's previews start with one and symphonia gives up on it
/// ("out of bounds"), so it is left out.
fn empty_id3(head: &[u8]) -> bool { head.len() == 10 && head.starts_with(b"ID3") && head[6..] == [0; 4] }

/// Content-Range: bytes 0-9/100
fn total_of(r: &ureq::Response) -> Option<u64> { r.header("Content-Range")?.rsplit('/').next()?.trim().parse().ok() }

fn learn_way(url: &str, r: &ureq::Response) {
    if soundcloud::host_of(url).is_some_and(|h| h == AUDIUS_HOST) { shortcut::learn(url, r.get_url()); }
}

impl HttpSource {
    /// The file from byte `pos` on, as if it began there: for MP3, which can be entered anywhere. `size` is what the caller
    /// takes the whole file for. When it is another one, `pos` is not the place that was meant: an error.
    pub fn open_at(agent: ureq::Agent, url: &str, pos: u64, size: u64) -> Result<Self, String> {
        let resp = open_soonest(&agent, url, &format!("bytes={pos}-"))?;
        learn_way(url, &resp);
        let total = total_of(&resp).filter(|_| resp.status() == 206).ok_or("http: range not honoured")?;
        if total.abs_diff(size) > size / 50 || pos >= total { return Err(format!("http: {total} bytes instead of {size}")); }
        let ahead = spawn_ahead(url.to_string(), Some(total), true, pos, Some(resp.into_reader()))
            .map_err(|e| format!("http: cannot start the download thread: {e}"))?;
        Ok(Self { url: url.to_string(), len: Some(total), seekable: true, pos, skip: pos, ahead: Some(ahead) })
    }

    pub fn open(agent: ureq::Agent, url: &str) -> Result<Self, String> {
        let resp = open_soonest(&agent, url, "bytes=0-")?;
        learn_way(url, &resp);
        let (len, seekable) = if resp.status() == 206 {
            let total = total_of(&resp);
            (total, total.is_some())
        } else {
            (resp.header("Content-Length").and_then(|h| h.trim().parse::<u64>().ok()), false)
        };
        let mut body = resp.into_reader();
        let mut head = Vec::with_capacity(10);
        body.by_ref().take(10).read_to_end(&mut head).map_err(|e| format!("http: {e}"))?;
        let skip = if empty_id3(&head) { head.len() as u64 } else { 0 };
        let body: Body = if skip > 0 { body } else { Box::new(io::Cursor::new(head).chain(body)) };
        let ahead = spawn_ahead(url.to_string(), len, seekable, skip, Some(body))
            .map_err(|e| format!("http: cannot start the download thread: {e}"))?;
        Ok(Self { url: url.to_string(), len, seekable, pos: skip, skip, ahead: Some(ahead) })
    }
}

impl Read for HttpSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ahead.is_none() {
            if !self.seekable && self.pos > self.skip { return Ok(0); }
            if let Some(l) = self.len { if self.pos >= l { return Ok(0); } }
            self.ahead = Some(spawn_ahead(self.url.clone(), self.len, self.seekable, self.pos, None)?);
        }
        if self.pos >= max_bytes() { return Err(io::Error::other("source is larger than AW_MAX_SOURCE_MB")); }
        let n = match self.ahead.as_mut() { Some(a) => a.read(buf)?, None => 0 };
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for HttpSource {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        if !self.seekable { return Err(io::Error::new(io::ErrorKind::Unsupported, "source is not seekable")); }
        let len = self.len.unwrap_or(0) as i64;
        let target = match to { SeekFrom::Start(p) => (p + self.skip) as i64, SeekFrom::Current(d) => self.pos as i64 + d, SeekFrom::End(d) => len + d };
        if target < self.skip as i64 { return Err(io::Error::new(io::ErrorKind::InvalidInput, "negative seek")); }
        let t = target as u64;
        if t != self.pos { self.ahead = None; self.pos = t; }   // dropping `ahead` stops its download thread
        Ok(self.pos - self.skip)
    }
}

impl MediaSource for HttpSource {
    fn is_seekable(&self) -> bool { self.seekable }
    fn byte_len(&self) -> Option<u64> { self.len.map(|l| l.saturating_sub(self.skip)) }
}

// ------------------------------------------------------------------ live radio streams
// A radio station is an endless download: no length, no seeking, and it must keep playing when the connection drops.
// Differences to `HttpSource`: no Range header, a neutral User-Agent (SHOUTcast 1 answers a browser User-Agent with
// its HTML status page), "ICY 200 OK" answers (SHOUTcast 1, not valid HTTP, ureq refuses them) and automatic
// reconnects with a growing pause.

const LIVE_UA: &str = "AnyaWave/1.0";
const LIVE_WAITS_MS: [u64; 6] = [300, 800, 1500, 3000, 6000, 10000];
const MAX_ICY_REDIRECTS: usize = 3;
/// a station sends all the time: without a byte for so long the connection is dead
const LIVE_SILENT: Duration = Duration::from_secs(8);

fn live_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(LIVE_SILENT)
        .user_agent(LIVE_UA)
        .redirects(5)
        .resolver(super::net::resolve)
        .build()
}

/// Refuse answers that are certainly not an audio stream (a web page, a playlist, a video stream).
fn check_content_type(ct: &str) -> Result<(), String> {
    let ct = ct.trim().to_ascii_lowercase();
    let ct = ct.split(';').next().unwrap_or("").trim();
    match ct {
        "text/html" | "application/xhtml+xml" => Err("the address is a web page, not an audio stream".to_string()),
        "audio/x-mpegurl" | "audio/mpegurl" | "application/x-mpegurl" | "application/vnd.apple.mpegurl" | "audio/x-scpls" | "application/pls+xml" =>
            Err("the address is a playlist (HLS or .pls/.m3u), not a direct audio stream".to_string()),
        _ if ct.starts_with("video/") => Err("the address is a video stream".to_string()),
        _ => Ok(()),
    }
}

/// "http://host:8000/stream?x=1" -> ("host:8000", "host", 8000, "/stream?x=1")
fn split_http_url(url: &str) -> Option<(String, String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = match rest.find('/') { Some(i) => (&rest[..i], rest[i..].to_string()), None => (rest, "/".to_string()) };
    if authority.is_empty() || authority.contains('@') { return None; }
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()?),
        None => (authority.to_string(), 80),
    };
    if host.is_empty() { return None; }
    Some((authority.to_string(), host, port, path))
}

/// Minimal client for servers that answer "ICY 200 OK" (or plain HTTP) over http://. Follows up to 3 redirects.
fn open_icy(url: &str) -> Result<Body, String> {
    let mut url = url.to_string();
    for _ in 0..=MAX_ICY_REDIRECTS {
        let (authority, host, port, path) = split_http_url(&url).ok_or("icy: not a plain http:// address")?;
        // same SSRF guard as every other outbound request
        let addr = super::net::resolve(&format!("{host}:{port}")).map_err(|e| format!("icy: cannot resolve {host} ({e})"))?
            .into_iter().next().ok_or_else(|| format!("icy: no address for {host}"))?;
        let mut sock = TcpStream::connect_timeout(&addr, Duration::from_secs(10)).map_err(|e| format!("icy: connect failed ({e})"))?;
        let _ = sock.set_read_timeout(Some(LIVE_SILENT));
        let _ = sock.set_write_timeout(Some(Duration::from_secs(10)));
        let req = format!("GET {path} HTTP/1.0\r\nHost: {authority}\r\nUser-Agent: {LIVE_UA}\r\nAccept: */*\r\nIcy-MetaData: 0\r\nConnection: close\r\n\r\n");
        sock.write_all(req.as_bytes()).map_err(|e| format!("icy: request failed ({e})"))?;
        let mut rd = BufReader::new(sock);
        let mut status = String::new();
        rd.read_line(&mut status).map_err(|e| format!("icy: no answer ({e})"))?;
        let code: u16 = status.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| "icy: unreadable answer".to_string())?;
        let (mut content_type, mut location) = (String::new(), None::<String>);
        let mut header_bytes = 0usize;
        loop {
            let mut line = String::new();
            let n = rd.read_line(&mut line).map_err(|e| format!("icy: broken answer ({e})"))?;
            header_bytes += n;
            if n == 0 || header_bytes > 16 * 1024 { return Err("icy: the answer has no end of headers".to_string()); }
            let l = line.trim();
            if l.is_empty() { break; }
            if let Some((k, v)) = l.split_once(':') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "content-type" => content_type = v.trim().to_string(),
                    "location" => location = Some(v.trim().to_string()),
                    _ => {}
                }
            }
        }
        if (301..=308).contains(&code) {
            url = location.filter(|l| l.starts_with("http://")).ok_or("icy: redirect to an address that is not plain http://")?;
            continue;
        }
        if code != 200 { return Err(format!("icy: HTTP {code}")); }
        check_content_type(&content_type)?;
        return Ok(Box::new(rd));
    }
    Err("icy: too many redirects".to_string())
}

/// One connection to a live stream: the body to read from.
fn open_live_body(agent: &ureq::Agent, url: &str) -> Result<Body, String> {
    match agent.get(url).call() {
        Ok(r) => {
            check_content_type(r.header("Content-Type").unwrap_or(""))?;
            Ok(r.into_reader())
        }
        Err(ureq::Error::Status(c, _)) => Err(format!("http: HTTP {c}")),
        Err(ureq::Error::Transport(t)) => {
            if t.kind() == ureq::ErrorKind::BadStatus && url.starts_with("http://") { open_icy(url) } else { Err(format!("http: {t}")) }
        }
    }
}

/// pause before the next reconnect; false = give up (too many failures in a row, or the reader was dropped)
fn wait_live(fails: &mut usize, tx: &Feed) -> bool {
    if *fails >= LIVE_WAITS_MS.len() || tx.stopped() { return false; }
    std::thread::sleep(Duration::from_millis(LIVE_WAITS_MS[*fails]));
    *fails += 1;
    true
}

fn spawn_live(agent: ureq::Agent, url: String, first: Body) -> io::Result<Ahead> {
    let (tx, ahead) = ahead_ring(ahead_size(None, 0, false));
    std::thread::Builder::new().name("aw-live".into()).stack_size(512 * 1024).spawn(move || {
        let mut rd: Option<Body> = Some(first);
        let mut fails = 0usize;      // failures in a row: reset as soon as audio arrives again
        let mut buf = [0u8; CHUNK];
        loop {
            if tx.stopped() { return; }
            if rd.is_none() {
                match open_live_body(&agent, &url) {
                    Ok(b) => rd = Some(b),
                    Err(e) => {
                        if !wait_live(&mut fails, &tx) { tx.fail(io::Error::other(e)); return; }
                        continue;
                    }
                }
            }
            let res = match rd.as_mut() { Some(r) => r.read(&mut buf), None => continue };
            match res {
                Ok(0) | Err(_) => {
                    // a station never ends: the connection broke, open it again
                    rd = None;
                    if !wait_live(&mut fails, &tx) { return; }
                }
                Ok(n) => {
                    fails = 0;
                    if !tx.send(&buf[..n]) { return; }               // reader dropped (track change)
                }
            }
        }
    })?;
    Ok(ahead)
}

/// A live radio stream (endless, not seekable, reconnects by itself).
pub struct LiveSource {
    ahead: Ahead,
}

impl LiveSource {
    pub fn open(url: &str) -> Result<Self, String> {
        let agent = live_agent();
        // first connection: 2 retries for network errors / 429 / 5xx, so a hiccup does not fail the track
        let mut fails = 0usize;
        let first = loop {
            match open_live_body(&agent, url) {
                Ok(b) => break b,
                Err(e) => {
                    let transient = e.contains("HTTP 429") || e.contains("HTTP 5") || e.starts_with("http: ") && !e.contains("HTTP 4") || e.starts_with("icy: connect") || e.starts_with("icy: cannot resolve");
                    if !transient || fails >= 2 { return Err(e); }
                    std::thread::sleep(Duration::from_millis(WAITS_MS[fails]));
                    fails += 1;
                }
            }
        };
        let ahead = spawn_live(agent, url.to_string(), first).map_err(|e| format!("http: cannot start the download thread: {e}"))?;
        Ok(LiveSource { ahead })
    }
}

impl Read for LiveSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> { self.ahead.read(buf) }
}

impl Seek for LiveSource {
    fn seek(&mut self, _to: SeekFrom) -> io::Result<u64> { Err(io::Error::new(io::ErrorKind::Unsupported, "a live stream is not seekable")) }
}

impl MediaSource for LiveSource {
    fn is_seekable(&self) -> bool { false }
    fn byte_len(&self) -> Option<u64> { None }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use std::net::TcpListener;

    /// serves each given response to one connection, in order; afterwards the port stays closed
    fn serve(responses: Vec<Vec<u8>>) -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for r in responses {
                let Ok((mut s, _)) = l.accept() else { return };
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf);
                let _ = s.write_all(&r);
                let _ = s.flush();
            }
        });
        port
    }

    #[test]
    fn a_body_that_is_cut_short_is_not_the_end_of_the_file() {
        // without ranges, and with them but closed at the same byte each time
        let once = b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n0123456789abcdef".to_vec();
        let mut again = vec![b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-999/1000\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n0123456789abcdef".to_vec()];
        again.extend(vec![b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 16-999/1000\r\nContent-Length: 984\r\nConnection: close\r\n\r\n".to_vec(); 12]);
        for r in [vec![once], again] {
            let mut s = HttpSource::open(ureq::agent(), &format!("http://127.0.0.1:{}/a.mp3", serve(r))).unwrap();
            let mut v = Vec::new();
            let e = s.read_to_end(&mut v).unwrap_err();
            assert_eq!(v, b"0123456789abcdef");
            assert_ne!(e.kind(), io::ErrorKind::UnexpectedEof, "a demuxer takes that for the end");
        }
    }

    /// ureq connects first and refuses the ICY status line, then our own client connects again
    fn serve_icy(r: Vec<u8>) -> u16 { serve(vec![r.clone(), r]) }

    fn read_n(src: &mut LiveSource, n: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        while out.len() < n {
            let k = src.read(&mut buf).unwrap();
            if k == 0 { break; }
            out.extend_from_slice(&buf[..k]);
        }
        out
    }

    #[test]
    fn a_file_is_entered_in_the_middle() {
        let file: Vec<u8> = (0..100_000u32).map(|i| (i / 7) as u8).collect();
        let answer = |from: usize| [format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", file.len() - 1, file.len(), file.len() - from).as_bytes(), &file[from..]].concat();
        let url = |p: u16| format!("http://127.0.0.1:{p}/a.mp3");
        let mut s = HttpSource::open_at(ureq::agent(), &url(serve(vec![answer(40_000)])), 40_000, 99_500).unwrap();
        let mut got = Vec::new();
        s.read_to_end(&mut got).unwrap();
        assert_eq!((got.len(), s.byte_len()), (60_000, Some(60_000)));
        assert!(got == file[40_000..]);
        // another size: the place is not the one that was meant
        assert!(HttpSource::open_at(ureq::agent(), &url(serve(vec![answer(40_000)])), 40_000, 200_000).is_err());
        let whole = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc".to_vec();
        assert!(HttpSource::open_at(ureq::agent(), &url(serve(vec![whole])), 1, 3).is_err(), "no ranges there");
    }

    #[test]
    fn an_empty_id3_tag_is_left_out() {
        let open = |file: &[u8]| {
            let answer = |from: usize| [format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", file.len() - 1, file.len(), file.len() - from).as_bytes(), &file[from..]].concat();
            let port = serve(vec![answer(0), answer(12)]);
            HttpSource::open(super::super::soundcloud::agent(), &format!("http://127.0.0.1:{port}/x.mp3")).unwrap()
        };
        let all = |s: &mut HttpSource| { let mut v = Vec::new(); s.read_to_end(&mut v).unwrap(); v };
        let mut s = open(b"ID3\x04\0\0\0\0\0\0ABCDEFGH");
        assert_eq!(s.byte_len(), Some(8));
        assert_eq!(all(&mut s), b"ABCDEFGH");
        assert_eq!(s.seek(SeekFrom::Start(2)).unwrap(), 2);
        assert_eq!(all(&mut s), b"CDEFGH");
        for file in [&b"ID3\x04\0\0\0\0\0\x01ABCDEFGH"[..], b"\xff\xfb\x92\x64ABCDEFGHIJ", b"short"] { assert_eq!(all(&mut open(&[file, b"0123456789"].concat())), [file, b"0123456789"].concat()); }
    }

    /// a server that answers every request after `wait_ms` with `status`, and how often it was asked
    fn answering(body: &'static [u8], status: &'static str, wait_ms: u64) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/x.mp3", l.local_addr().unwrap().port());
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        std::thread::spawn(move || while let Ok((mut s, _)) = l.accept() {
            count.fetch_add(1, Relaxed);
            std::thread::spawn(move || {
                let _ = s.read(&mut [0u8; 4096]);
                std::thread::sleep(Duration::from_millis(wait_ms));
                let _ = s.write_all(&[format!("HTTP/1.1 {status}\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len() - 1, body.len(), body.len()).as_bytes(), body].concat());
            });
        });
        (url, asked)
    }

    #[test]
    fn a_file_is_opened_by_the_shorter_way_and_by_the_usual_one_when_that_is_slow_or_broken() {
        const OK: &str = "206 Partial Content";
        let read = |url: &str| { let mut v = Vec::new(); HttpSource::open(soundcloud::agent(), url).unwrap().read_to_end(&mut v).unwrap(); v };
        let (usual, asked) = answering(b"usual usual", OK, 0);
        let (short, _) = answering(b"short short", OK, 0);
        shortcut::hint(&usual, &short);
        assert_eq!((read(&usual), asked.load(Relaxed)), (b"short short".to_vec(), 0));
        // slow: the usual way does not wait for it
        let ((usual, _), (short, _)) = (answering(b"usual usual", OK, 0), answering(b"short short", OK, 3000));
        shortcut::hint(&usual, &short);
        let t = std::time::Instant::now();
        assert_eq!(read(&usual), b"usual usual");
        assert!((450..1500).contains(&t.elapsed().as_millis()), "{:?}", t.elapsed());
        // broken: not tried again
        for status in ["403 Forbidden", "200 OK"] {
            let ((usual, _), (short, asked)) = (answering(b"usual usual", OK, 0), answering(b"short short", status, 0));
            shortcut::hint(&usual, &short);
            assert_eq!(read(&usual), b"usual usual");
            assert_eq!((read(&usual), asked.load(Relaxed)), (b"usual usual".to_vec(), 1), "{status}");
        }
        // both broken
        let ((usual, _), (short, _)) = (answering(b"usual usual", "404 Not Found", 0), answering(b"short short", "404 Not Found", 0));
        shortcut::hint(&usual, &short);
        assert!(HttpSource::open(soundcloud::agent(), &usual).err().unwrap().contains("404"));
    }

    /// answers with the file from where it is asked for. `n`: the how many-th request is sent only that much of it, then nothing
    /// more, and the connection stays open
    fn stalling(file: Vec<u8>, stall: impl Fn(usize) -> Option<usize> + Send + 'static) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}/x.mp3", l.local_addr().unwrap().port());
        let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = asked.clone();
        std::thread::spawn(move || {
            let mut open = Vec::new();
            while let Ok((mut s, _)) = l.accept() {
                let n = count.fetch_add(1, Relaxed);
                let mut b = [0u8; 4096];
                let k = s.read(&mut b).unwrap_or(0);
                let req = String::from_utf8_lossy(&b[..k]).to_ascii_lowercase();
                let from = req.split("bytes=").nth(1).and_then(|r| r.split('-').next()?.parse::<usize>().ok()).unwrap_or(0);
                let whole = [format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", file.len() - 1, file.len(), file.len() - from).as_bytes(), &file[from..]].concat();
                match stall(n) {
                    Some(some) => { let _ = s.write_all(&whole[..some.min(whole.len())]); open.push(s); }
                    None => { let _ = s.write_all(&whole); }
                }
            }
        });
        (url, asked)
    }

    #[test]
    fn a_connection_that_falls_silent_is_replaced_soon() {
        let file: Vec<u8> = (0..60_000u32).map(|i| (i / 11) as u8).collect();
        // in the middle of the file
        let (url, asked) = stalling(file.clone(), |n| (n == 0).then_some(30_000));
        let t = std::time::Instant::now();
        let mut got = Vec::new();
        HttpSource::open(soundcloud::patient(0), &url).unwrap().read_to_end(&mut got).unwrap();
        assert!(got == file && asked.load(Relaxed) == 2);
        assert!((4_500..9_000).contains(&t.elapsed().as_millis()), "it was 20 s: {:?}", t.elapsed());
    }

    #[test]
    fn a_server_that_does_not_answer_is_asked_again_soon() {
        let file = vec![5u8; 20_000];
        let (url, asked) = stalling(file.clone(), |n| (n == 0).then_some(0));
        let t = std::time::Instant::now();
        let mut got = Vec::new();
        HttpSource::open(soundcloud::patient(0), &url).unwrap().read_to_end(&mut got).unwrap();
        assert!(got == file && asked.load(Relaxed) == 2 && t.elapsed().as_secs() < 9, "{:?}", t.elapsed());
    }

    #[test]
    fn a_search_that_hangs_is_asked_a_second_time_beside_it() {
        let (url, asked) = stalling(b"{\"a\":1}".to_vec(), |n| (n == 0).then_some(0));
        let t = std::time::Instant::now();
        assert_eq!(soundcloud::ask(&soundcloud::agent(), &url).unwrap().unwrap(), "{\"a\":1}");
        assert!((1_400..3_500).contains(&t.elapsed().as_millis()) && asked.load(Relaxed) == 2, "{:?}", t.elapsed());
        // an answer in time: one request
        let (url, asked) = stalling(b"ok".to_vec(), |_| None);
        assert_eq!(soundcloud::ask(&soundcloud::agent(), &url).unwrap().unwrap(), "ok");
        assert_eq!(asked.load(Relaxed), 1);
        // a clear no is an answer too
        let (url, asked) = answering(b"no", "404 Not Found", 0);
        assert!(matches!(soundcloud::ask(&soundcloud::agent(), &url), Err(ureq::Error::Status(404, _))));
        assert_eq!(asked.load(Relaxed), 1);
    }

    #[test]
    fn an_icy_200_answer_is_played() {
        let port = serve_icy(b"ICY 200 OK\r\nicy-name:Test\r\nContent-Type: audio/mpeg\r\n\r\nABCDEFGH".to_vec());
        let mut s = LiveSource::open(&format!("http://127.0.0.1:{port}/live")).unwrap();
        assert_eq!(read_n(&mut s, 8), b"ABCDEFGH");
        assert!(!s.is_seekable());
        assert_eq!(s.byte_len(), None);
        assert!(s.seek(SeekFrom::Start(0)).is_err());
    }

    #[test]
    fn a_normal_http_answer_is_played() {
        let port = serve(vec![b"HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\n\r\n12345678".to_vec()]);
        let mut s = LiveSource::open(&format!("http://127.0.0.1:{port}/x.mp3")).unwrap();
        assert_eq!(read_n(&mut s, 8), b"12345678");
    }

    #[test]
    fn web_pages_playlists_and_errors_are_refused() {
        let port = serve(vec![b"HTTP/1.0 200 OK\r\nContent-Type: text/html\r\n\r\n<html>".to_vec()]);
        let e = LiveSource::open(&format!("http://127.0.0.1:{port}/")).err().unwrap();
        assert!(e.contains("web page"), "{e}");
        let port = serve_icy(b"ICY 200 OK\r\nContent-Type: audio/x-scpls\r\n\r\n[playlist]".to_vec());
        let e = LiveSource::open(&format!("http://127.0.0.1:{port}/")).err().unwrap();
        assert!(e.contains("playlist"), "{e}");
        let port = serve(vec![b"HTTP/1.0 404 Not Found\r\n\r\n".to_vec()]);
        let e = LiveSource::open(&format!("http://127.0.0.1:{port}/")).err().unwrap();
        assert!(e.contains("404"), "{e}");
    }

    #[test]
    fn an_icy_redirect_is_followed() {
        let target = serve_icy(b"ICY 200 OK\r\nContent-Type: audio/aacp\r\n\r\nZZZZ".to_vec());
        let first = serve_icy(format!("ICY 302 Found\r\nLocation: http://127.0.0.1:{target}/real\r\n\r\n").into_bytes());
        let mut s = LiveSource::open(&format!("http://127.0.0.1:{first}/go")).unwrap();
        assert_eq!(read_n(&mut s, 4), b"ZZZZ");
    }

    #[test]
    fn the_stream_reconnects_when_the_server_drops_it() {
        // first connection: 4 bytes, then the server closes. The player must reconnect and carry on.
        let port = serve(vec![
            b"HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\n\r\nAAAA".to_vec(),
            b"HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\n\r\nBBBB".to_vec(),
        ]);
        let mut s = LiveSource::open(&format!("http://127.0.0.1:{port}/live")).unwrap();
        assert_eq!(read_n(&mut s, 8), b"AAAABBBB");
    }

    #[test]
    fn urls_are_split() {
        assert_eq!(split_http_url("http://h:8000/a?b=1"), Some(("h:8000".into(), "h".into(), 8000, "/a?b=1".into())));
        assert_eq!(split_http_url("http://h"), Some(("h".into(), "h".into(), 80, "/".into())));
        assert_eq!(split_http_url("https://h/"), None);
        assert_eq!(split_http_url("http://u:p@h/"), None);
        assert_eq!(split_http_url("http:///x"), None);
    }

    #[test]
    fn content_types_are_checked() {
        assert!(check_content_type("audio/mpeg").is_ok());
        assert!(check_content_type("audio/aacp").is_ok());
        assert!(check_content_type("application/ogg").is_ok());
        assert!(check_content_type("").is_ok());
        assert!(check_content_type("text/html; charset=utf-8").is_err());
        assert!(check_content_type("Application/Vnd.Apple.Mpegurl").is_err());
        assert!(check_content_type("video/mp2t").is_err());
    }
}

#[cfg(test)]
mod ahead_tests {
    use super::*;

    #[test]
    fn the_ring_keeps_the_bytes_in_order() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7 + i / 251) as u8).collect();
        for size in [1, 3, 5, 1000, 65_536, 300_000] {
            let data = if size < 1000 { &data[..3000] } else { &data[..] };
            let (tx, mut rx) = ahead_ring(size);
            let sent = data.to_vec();
            let h = std::thread::spawn(move || { for c in sent.chunks(1777) { assert!(tx.send(c)); } });
            let (mut got, mut b, mut k) = (Vec::new(), [0u8; 4096], 0);
            loop {
                k = k % 4096 + 1;
                match rx.read(&mut b[..k]).unwrap() { 0 => break, n => got.extend_from_slice(&b[..n]) }
            }
            h.join().unwrap();
            assert!(got == data, "ring of {size}");
        }
    }

    #[test]
    fn what_was_downloaded_is_read_before_the_error() {
        let (tx, mut rx) = ahead_ring(100);
        assert!(tx.send(b"abc"));
        tx.fail(io::Error::new(io::ErrorKind::ConnectionAborted, "cut"));
        drop(tx);
        let mut b = [0u8; 10];
        assert_eq!(rx.read(&mut b).unwrap(), 3);
        assert_eq!(rx.read(&mut b).unwrap_err().kind(), io::ErrorKind::ConnectionAborted);
        assert_eq!(rx.read(&mut b).unwrap(), 0);
    }

    #[test]
    fn a_dropped_reader_ends_the_download() {
        let (tx, rx) = ahead_ring(10);
        let h = std::thread::spawn(move || tx.send(&[0; 100]));
        std::thread::sleep(Duration::from_millis(20));
        drop(rx);
        assert!(!h.join().unwrap());
    }

    #[test]
    fn the_download_stays_about_15_seconds_ahead() {
        assert_eq!(ahead_size(Some(3_840_000), 0, false), AHEAD_MIN);        // 4 min at 128 kbps
        assert_eq!(ahead_size(Some(9_600_000), 0, false), 600_000);          // 4 min at 320 kbps
        assert_eq!(ahead_size(Some(40_000_000), 0, false), AHEAD_MAX);       // FLAC
        assert_eq!(ahead_size(Some(3_840_000), 3_839_000, false), 1000);     // the end of a file
        assert_eq!(ahead_size(None, 0, false), AHEAD_MIN);
        // the max mode takes all of it, but no endless stream
        assert_eq!((ahead_size(Some(40_000_000), 0, true), ahead_size(Some(40_000_000), 30_000_000, true)), (40_000_000, 10_000_000));
        assert_eq!((ahead_size(Some(1 << 40), 0, true) as u64, ahead_size(None, 0, true)), (WHOLE_MAX, AHEAD_MIN));
    }
}
