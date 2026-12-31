//! Minimal HLS (VOD) reader: downloads the segments one after another and presents them as one byte stream.
//! Works for MP3 / ADTS-AAC segments, and for fMP4 AAC (`#EXT-X-MAP`): the fragments are converted to ADTS
//! (see `fmp4.rs`) so symphonia can read them. Encrypted playlists (`#EXT-X-KEY`) are refused.
//!
//! Robustness: a background thread downloads the next segments (3 ahead) while the current one is being decoded,
//! so waiting for the network never starves the audio buffer. Every request is retried up to 3 times with a
//! growing pause, and a segment whose download breaks half-way is downloaded again.
use super::{fmp4, soundcloud};
use crate::cpushare;
use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

/// one segment must stay small (a few seconds of audio); this only stops a broken server from filling memory
const MAX_SEGMENT: u64 = 16 * 1024 * 1024;
/// how many finished segments may wait in front of the decoder
const AHEAD_SEGMENTS: usize = 3;
/// the same in the max mode: all of a song, or a quarter of an hour of a mix (about 20 MB)
const AHEAD_SEGMENTS_MAX: usize = 90;
/// pauses before retry 1, 2, 3 of a request
const WAITS_MS: [u64; 3] = [250, 600, 1500];
/// how often the body of one segment is downloaded again when the connection breaks while reading it
const BODY_TRIES: usize = 3;

pub struct HlsReader {
    /// segments in playback order, already converted to ADTS when the stream is fMP4 AAC.
    /// (In a Mutex only because symphonia needs `Sync`.)
    rx: Mutex<mpsc::Receiver<io::Result<Vec<u8>>>>,
    cur: io::Cursor<Vec<u8>>,
    done: bool,
    stop: Arc<AtomicBool>,
    /// how long the stream is, as its playlist says
    pub len_ms: Option<u64>,
}

impl Drop for HlsReader {
    fn drop(&mut self) { self.stop.store(true, Relaxed); }
}

/// RFC 3986 join: handles "..", "/absolute", "//host" and full URLs
fn join(base: &str, rel: &str) -> String {
    url::Url::parse(base).and_then(|b| b.join(rel)).map(|u| u.to_string()).unwrap_or_else(|_| rel.to_string())
}

/// value of `URI="..."` in a tag line such as `#EXT-X-MAP:URI="init.mp4"`
fn uri_attr(line: &str) -> Option<String> {
    let i = line.find("URI=\"")? + 5;
    let rest = line.get(i..)?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

/// the segment/URL without its query string, for error messages (query strings can hold tokens)
fn short(u: &str) -> &str { u.split('?').next().unwrap_or(u) }

/// GET with up to 3 retries for network errors, HTTP 429 and 5xx (a single hiccup must not end the track)
#[allow(clippy::result_large_err)]   // the error of ureq is that large
fn call_with_retry(agent: &ureq::Agent, url: &str) -> Result<ureq::Response, ureq::Error> {
    let mut attempt = 0usize;
    let mut agent = agent.clone();
    loop {
        match agent.get(url).call() {
            Ok(r) => return Ok(r),
            Err(e) => {
                let retry = match &e {
                    ureq::Error::Status(c, _) => *c == 429 || *c >= 500,
                    ureq::Error::Transport(_) => true,
                };
                if !retry || attempt >= WAITS_MS.len() { return Err(e); }
                std::thread::sleep(Duration::from_millis(WAITS_MS[attempt]));
                attempt += 1;
                agent = soundcloud::patient(attempt);
            }
        }
    }
}

pub(super) fn download(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let mut last = String::new();
    for attempt in 0..BODY_TRIES {
        if attempt > 0 { std::thread::sleep(Duration::from_millis(300)); }
        let r = match call_with_retry(agent, url) {
            Ok(r) => r,
            Err(ureq::Error::Status(c, _)) => return Err(format!("hls: HTTP {c} from {}", short(url))),
            Err(ureq::Error::Transport(t)) => return Err(format!("hls: {} ({})", t.kind(), short(url))),
        };
        let mut v = Vec::new();
        match r.into_reader().take(MAX_SEGMENT).read_to_end(&mut v) {
            Ok(_) => { v.shrink_to_fit(); return Ok(v) }   // up to half of it is spare room
            Err(e) => last = format!("hls: read failed: {e}"),   // connection broke half-way: download it again
        }
    }
    Err(last)
}

/// one segment, ready for the decoder
fn fetch_segment(agent: &ureq::Agent, url: &str, asc: Option<[u8; 2]>) -> io::Result<Vec<u8>> {
    let bytes = download(agent, url).map_err(io::Error::other)?;
    match asc {
        Some(asc) => fmp4::segment_to_adts(&bytes, asc, true).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        None => Ok(bytes),
    }
}

/// When each segment begins and the last one ends (seconds). Empty: the playlist does not say it of all, or more will come.
fn begins_of(text: &str, segments: usize) -> Vec<f64> {
    if !text.contains("#EXT-X-ENDLIST") { return Vec::new(); }
    let mut out = vec![0.0];
    for s in text.lines().filter_map(|l| l.trim().strip_prefix("#EXTINF:")?.split(',').next()?.trim().parse::<f64>().ok()).filter(|s| (0.0..36_000.0).contains(s)) { out.push(out[out.len() - 1] + s); }
    if out.len() == segments + 1 && out[segments] >= 0.001 { out } else { Vec::new() }
}

/// what the playlist of a finished stream says
pub(super) struct List {
    pub segs: Vec<String>,
    /// what comes before fMP4 segments: the format of the audio
    pub init: Option<String>,
    /// when each segment begins, in seconds, and at last when the stream ends. Empty: it does not say.
    pub begins: Vec<f64>,
}

pub(super) fn read_list(agent: &ureq::Agent, playlist_url: &str) -> Result<List, String> {
    let mut url = playlist_url.to_string();
    let mut text = call_with_retry(agent, &url).map_err(|_| format!("hls: playlist request failed ({})", short(&url)))?.into_string().map_err(|e| e.to_string())?;
    // master playlist -> follow the first variant
    if text.contains("#EXT-X-STREAM-INF") {
        let lines: Vec<&str> = text.lines().collect();
        let mut variant = None;
        for (i, l) in lines.iter().enumerate() {
            if l.starts_with("#EXT-X-STREAM-INF") { variant = lines.get(i + 1).map(|s| s.trim().to_string()); break; }
        }
        let v = variant.ok_or("hls: empty master playlist")?;
        url = join(&url, &v);
        text = call_with_retry(agent, &url).map_err(|_| format!("hls: variant playlist request failed ({})", short(&url)))?.into_string().map_err(|e| e.to_string())?;
    }
    // encrypted segments (AES-128, SAMPLE-AES, DRM) are not played
    for l in text.lines() {
        if l.starts_with("#EXT-X-KEY") && !l.contains("METHOD=NONE") {
            return Err("hls: encrypted stream (not supported)".into());
        }
    }
    let init = match text.lines().find(|l| l.starts_with("#EXT-X-MAP")) {
        Some(l) => Some(join(&url, &uri_attr(l).ok_or("hls: #EXT-X-MAP without URI")?)),
        None => None,
    };
    let segs: Vec<String> = text.lines().map(|l| l.trim()).filter(|l| !l.is_empty() && !l.starts_with('#')).map(|l| join(&url, l)).collect();
    if segs.is_empty() { return Err("hls: no segments".into()); }
    let begins = begins_of(&text, segs.len());
    Ok(List { segs, init, begins })
}

impl HlsReader {
    pub fn open(agent: ureq::Agent, playlist_url: &str) -> Result<Self, String> {
        let List { segs, init, begins } = read_list(&agent, playlist_url)?;
        let asc = match init { Some(u) => Some(fmp4::asc_from_init(&download(&agent, &u)?)?), None => None };
        let len_ms = begins.last().map(|s| (s * 1000.0) as u64);

        // download thread: stays up to AHEAD_SEGMENTS segments in front of the decoder
        let (tx, rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(if cpushare::max() && !cpushare::is_background() { AHEAD_SEGMENTS_MAX } else { AHEAD_SEGMENTS });
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        std::thread::Builder::new().name("aw-hls".into()).stack_size(512 * 1024).spawn(move || {
            for seg in &segs {
                if stop2.load(Relaxed) { return; }
                let item = fetch_segment(&agent, seg, asc);
                let failed = item.is_err();
                if tx.send(item).is_err() || failed { return; }   // reader dropped, or this segment is lost for good
            }
            // tx dropped here => the reader sees the end of the stream
        }).map_err(|e| format!("hls: cannot start the download thread: {e}"))?;

        Ok(Self { rx: Mutex::new(rx), cur: io::Cursor::new(Vec::new()), done: false, stop, len_ms })
    }
}

impl Read for HlsReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let n = self.cur.read(buf)?;
            if n > 0 || buf.is_empty() || self.done { return Ok(n); }
            let rx = match self.rx.get_mut() { Ok(r) => r, Err(p) => p.into_inner() };
            match rx.recv() {
                Ok(Ok(bytes)) => self.cur = io::Cursor::new(bytes),
                Ok(Err(e)) => { self.done = true; return Err(e); }
                Err(_) => { self.done = true; return Ok(0); }      // all segments delivered
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Twenty segments of a second each, "<0>" to "<19>", and how many were asked for: (all in all, at the same time).
    pub fn server() -> (String, Arc<Mutex<Vec<u64>>>, Arc<std::sync::atomic::AtomicUsize>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (asked, most): (Arc<Mutex<Vec<u64>>>, Arc<std::sync::atomic::AtomicUsize>) = Default::default();
        let (n, m, now) = (asked.clone(), most.clone(), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        std::thread::spawn(move || for s in l.incoming() {
            let (mut s, asked, now, most) = (s.unwrap(), n.clone(), now.clone(), m.clone());
            std::thread::spawn(move || {
                let mut head = [0; 2048];
                let got = s.read(&mut head).unwrap();
                let path = String::from_utf8_lossy(&head[..got]).split(' ').nth(1).unwrap_or("").to_string();
                let (status, body) = match path.strip_prefix('/').and_then(|p| p.parse::<u64>().ok()) {
                    Some(13) => ("404 Not Found", String::new()),
                    Some(i) => {
                        asked.lock().unwrap().push(i);
                        most.fetch_max(now.fetch_add(1, Relaxed) + 1, Relaxed);
                        // the first of each few takes longest
                        std::thread::sleep(Duration::from_millis(40 - i % 4 * 10));
                        now.fetch_sub(1, Relaxed);
                        ("200 OK", format!("<{i}>"))
                    }
                    None => ("200 OK", (0..20).map(|i| format!("#EXTINF:1,\n{i}\n")).collect::<String>() + if path == "/list" { "#EXT-X-ENDLIST\n" } else { "" }),
                };
                let _ = std::io::Write::write_all(&mut s, format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
            });
        });
        (format!("http://127.0.0.1:{port}/list"), asked, most)
    }

    #[test]
    fn a_player_gets_one_segment_after_the_other() {
        let (url, asked, most) = server();
        let mut r = HlsReader::open(soundcloud::agent(), &url).unwrap();
        assert_eq!(r.len_ms, Some(20_000));
        let mut t = [0; 38];
        r.read_exact(&mut t).unwrap();
        assert_eq!(&t[..], b"<0><1><2><3><4><5><6><7><8><9><10><11>");
        assert!(asked.lock().unwrap().is_sorted() && most.load(Relaxed) == 1);
    }

    #[test]
    fn the_playlist_says_how_long_it_is() {
        let t = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:9.5,\na.m4s\n#EXTINF:9.5,title\nb.m4s\n#EXTINF:9.25,\nc.m4s\n#EXT-X-ENDLIST\n";
        assert_eq!(begins_of(t, 3), [0.0, 9.5, 19.0, 28.25]);
        assert!(begins_of(t, 4).is_empty(), "a segment without its length");
        assert!(begins_of(&t.replace("#EXT-X-ENDLIST\n", ""), 3).is_empty(), "it goes on");
        assert!(begins_of("#EXTM3U\n#EXT-X-ENDLIST\n", 0).is_empty());
    }
}
