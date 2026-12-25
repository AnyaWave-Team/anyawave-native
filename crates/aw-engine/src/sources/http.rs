//! HTTP source with real seeking: every seek re-opens the stream with a `Range:` request.
//! Servers that ignore Range are still playable, just not seekable.
//!
//! Robustness: a background thread reads the body ahead of the decoder (about 1 MiB), so a short network hiccup
//! no longer drains the audio buffer (= stutter). If the connection breaks or the server cuts the body short, the
//! thread reconnects with `Range: bytes=<position>-` (up to 4 tries with a growing pause) and carries on.
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use symphonia::core::io::MediaSource;

const CHUNK: usize = 32 * 1024;
const AHEAD_CHUNKS: usize = 32;                 // ~1 MiB downloaded in front of the decoder
const WAITS_MS: [u64; 4] = [150, 400, 1000, 2000];

type Body = Box<dyn Read + Send + Sync>;

/// most bytes one finite source may deliver (AW_MAX_SOURCE_MB, default 1024). Live radio is not limited.
fn max_bytes() -> u64 { std::env::var("AW_MAX_SOURCE_MB").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(1024).saturating_mul(1 << 20) }

/// pause before the next try; false = out of tries (or the reader was dropped)
fn wait_retry(fails: &mut usize, stop: &AtomicBool) -> bool {
    if *fails >= WAITS_MS.len() || stop.load(Relaxed) { return false; }
    std::thread::sleep(Duration::from_millis(WAITS_MS[*fails]));
    *fails += 1;
    true
}

fn fetch(agent: &ureq::Agent, url: &str, pos: u64) -> io::Result<Body> {
    let r = agent.get(url).set("Range", &format!("bytes={pos}-")).call()
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
    if pos > 0 && r.status() != 206 { return Err(io::Error::new(io::ErrorKind::Other, "range not honoured")); }
    Ok(r.into_reader())
}

/// Receiving end of the background download. (The Receiver sits in a Mutex only because symphonia needs `Sync`.)
struct Ahead {
    rx: Mutex<mpsc::Receiver<io::Result<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
    cur: Vec<u8>,
    off: usize,
    done: bool,
}

impl Drop for Ahead {
    fn drop(&mut self) { self.stop.store(true, Relaxed); }
}

impl Ahead {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.off < self.cur.len() {
                let n = (self.cur.len() - self.off).min(out.len());
                out[..n].copy_from_slice(&self.cur[self.off..self.off + n]);
                self.off += n;
                return Ok(n);
            }
            if self.done || out.is_empty() { return Ok(0); }
            let rx = match self.rx.get_mut() { Ok(r) => r, Err(p) => p.into_inner() };
            match rx.recv() {
                Ok(Ok(chunk)) => { self.cur = chunk; self.off = 0; }
                Ok(Err(e)) => { self.done = true; return Err(e); }
                Err(_) => { self.done = true; return Ok(0); }   // worker finished: end of the stream
            }
        }
    }
}

/// Start the download thread at byte `pos`. `first` = an already open response body for that position.
fn spawn_ahead(agent: ureq::Agent, url: String, len: Option<u64>, seekable: bool, mut pos: u64, first: Option<Body>) -> io::Result<Ahead> {
    let (tx, rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(AHEAD_CHUNKS);
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    std::thread::Builder::new().name("aw-http".into()).stack_size(512 * 1024).spawn(move || {
        let mut rd: Option<Body> = first;
        let mut fails = 0usize;
        loop {
            if stop2.load(Relaxed) { return; }
            if len.map(|l| pos >= l).unwrap_or(false) { return; }      // every byte delivered
            if rd.is_none() {
                match fetch(&agent, &url, pos) {
                    Ok(r) => rd = Some(r),
                    Err(e) => {
                        if !wait_retry(&mut fails, &stop2) { let _ = tx.send(Err(e)); return; }
                        continue;
                    }
                }
            }
            let mut buf = vec![0u8; CHUNK];
            let res = match rd.as_mut() { Some(r) => r.read(&mut buf), None => continue };
            match res {
                Ok(0) => match len {
                    // the server closed early although we know the total size: reconnect where we stopped
                    Some(l) if pos < l && seekable => {
                        rd = None;
                        if !wait_retry(&mut fails, &stop2) {
                            let _ = tx.send(Err(io::Error::new(io::ErrorKind::ConnectionAborted, "the server kept cutting the stream short")));
                            return;
                        }
                    }
                    _ => return,
                },
                Ok(n) => {
                    fails = 0;
                    pos += n as u64;
                    buf.truncate(n);
                    if tx.send(Ok(buf)).is_err() { return; }           // reader dropped (seek / track change)
                }
                Err(e) => {
                    rd = None;
                    // cannot resume a non-seekable stream; otherwise reconnect
                    if !seekable || !wait_retry(&mut fails, &stop2) { let _ = tx.send(Err(e)); return; }
                }
            }
        }
    })?;
    Ok(Ahead { rx: Mutex::new(rx), stop, cur: Vec::new(), off: 0, done: false })
}

/// first request, with up to 2 retries for network errors, HTTP 429 and 5xx
fn first_request(agent: &ureq::Agent, url: &str) -> Result<ureq::Response, String> {
    let mut fails = 0usize;
    loop {
        match agent.get(url).set("Range", "bytes=0-").call() {
            Ok(r) => return Ok(r),
            Err(e) => {
                let retry = match &e {
                    ureq::Error::Status(c, _) => *c == 429 || *c >= 500,
                    ureq::Error::Transport(_) => true,
                };
                if !retry || fails >= 2 { return Err(format!("http: {e}")); }
                std::thread::sleep(Duration::from_millis(WAITS_MS[fails]));
                fails += 1;
            }
        }
    }
}

pub struct HttpSource {
    agent: ureq::Agent,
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

impl HttpSource {
    pub fn open(agent: ureq::Agent, url: &str) -> Result<Self, String> {
        let resp = first_request(&agent, url)?;
        let (len, seekable) = if resp.status() == 206 {
            // Content-Range: bytes 0-9/100
            let total = resp.header("Content-Range").and_then(|h| h.rsplit('/').next()).and_then(|t| t.trim().parse::<u64>().ok());
            (total, total.is_some())
        } else {
            (resp.header("Content-Length").and_then(|h| h.trim().parse::<u64>().ok()), false)
        };
        let mut body = resp.into_reader();
        let mut head = Vec::with_capacity(10);
        body.by_ref().take(10).read_to_end(&mut head).map_err(|e| format!("http: {e}"))?;
        let skip = if empty_id3(&head) { head.len() as u64 } else { 0 };
        let body: Body = if skip > 0 { body } else { Box::new(io::Cursor::new(head).chain(body)) };
        let ahead = spawn_ahead(agent.clone(), url.to_string(), len, seekable, skip, Some(body))
            .map_err(|e| format!("http: cannot start the download thread: {e}"))?;
        Ok(Self { agent, url: url.to_string(), len, seekable, pos: skip, skip, ahead: Some(ahead) })
    }
}

impl Read for HttpSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.ahead.is_none() {
            if !self.seekable && self.pos > self.skip { return Ok(0); }
            if let Some(l) = self.len { if self.pos >= l { return Ok(0); } }
            self.ahead = Some(spawn_ahead(self.agent.clone(), self.url.clone(), self.len, self.seekable, self.pos, None)?);
        }
        if self.pos >= max_bytes() { return Err(io::Error::new(io::ErrorKind::Other, "source is larger than AW_MAX_SOURCE_MB")); }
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

fn live_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(20))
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
        let _ = sock.set_read_timeout(Some(Duration::from_secs(20)));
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
fn wait_live(fails: &mut usize, stop: &AtomicBool) -> bool {
    if *fails >= LIVE_WAITS_MS.len() || stop.load(Relaxed) { return false; }
    std::thread::sleep(Duration::from_millis(LIVE_WAITS_MS[*fails]));
    *fails += 1;
    true
}

fn spawn_live(agent: ureq::Agent, url: String, first: Body) -> io::Result<Ahead> {
    let (tx, rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(AHEAD_CHUNKS);
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    std::thread::Builder::new().name("aw-live".into()).stack_size(512 * 1024).spawn(move || {
        let mut rd: Option<Body> = Some(first);
        let mut fails = 0usize;      // failures in a row: reset as soon as audio arrives again
        loop {
            if stop2.load(Relaxed) { return; }
            if rd.is_none() {
                match open_live_body(&agent, &url) {
                    Ok(b) => rd = Some(b),
                    Err(e) => {
                        if !wait_live(&mut fails, &stop2) { let _ = tx.send(Err(io::Error::new(io::ErrorKind::Other, e))); return; }
                        continue;
                    }
                }
            }
            let mut buf = vec![0u8; CHUNK];
            let res = match rd.as_mut() { Some(r) => r.read(&mut buf), None => continue };
            match res {
                Ok(0) | Err(_) => {
                    // a station never ends: the connection broke, open it again
                    rd = None;
                    if !wait_live(&mut fails, &stop2) { return; }
                }
                Ok(n) => {
                    fails = 0;
                    buf.truncate(n);
                    if tx.send(Ok(buf)).is_err() { return; }               // reader dropped (track change)
                }
            }
        }
    })?;
    Ok(Ahead { rx: Mutex::new(rx), stop, cur: Vec::new(), off: 0, done: false })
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
