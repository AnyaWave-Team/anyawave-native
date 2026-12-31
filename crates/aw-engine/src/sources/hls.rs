//! Minimal HLS (VOD) reader: downloads the segments one after another and presents them as one byte stream.
//! Works for MP3 / ADTS-AAC segments, and for fMP4 AAC (`#EXT-X-MAP`): the fragments are converted to ADTS
//! (see `fmp4.rs`) so symphonia can read them. Encrypted playlists (`#EXT-X-KEY`) are refused.
//!
//! Robustness: a background thread downloads the next segments (3 ahead) while the current one is being decoded,
//! so waiting for the network never starves the audio buffer (who only compares an upload gets several at once). Every request is retried up to 3 times with a
//! growing pause, and a segment whose download breaks half-way is downloaded again.
use super::{fmp4, soundcloud};
use crate::cpushare;
use std::collections::VecDeque;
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
/// Segments fetched at the same time for who compares an upload with a song: it may have to hear all of it, faster than it
/// is played. A few at first, more after the part that is usually enough.
const AT_ONCE: usize = 2;
const AT_ONCE_LATER: usize = 4;
const LATER: usize = 7;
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

fn download(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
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
        Some(asc) => fmp4::segment_to_adts(&bytes, asc).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        None => Ok(bytes),
    }
}

/// The same on a thread of its own. None: there is none to be had.
fn fetch_beside(agent: &ureq::Agent, url: &str, asc: Option<[u8; 2]>) -> Option<mpsc::Receiver<io::Result<Vec<u8>>>> {
    let ((tx, rx), agent, url) = (mpsc::channel(), agent.clone(), url.to_string());
    std::thread::Builder::new().name("aw-hls".into()).stack_size(512 * 1024).spawn(move || drop(tx.send(fetch_segment(&agent, &url, asc)))).ok()?;
    Some(rx)
}

/// The length of all segments together (`#EXTINF:9.98,`). None: it goes on, or some segment does not say.
fn length_of(text: &str, segments: usize) -> Option<u64> {
    if !text.contains("#EXT-X-ENDLIST") { return None; }
    let each: Vec<f64> = text.lines().filter_map(|l| l.trim().strip_prefix("#EXTINF:")?.split(',').next()?.trim().parse().ok()).filter(|s| (0.0..36_000.0).contains(s)).collect();
    let ms = (each.iter().sum::<f64>() * 1000.0) as u64;
    (each.len() == segments && ms > 0).then_some(ms)
}

impl HlsReader {
    pub fn open(agent: ureq::Agent, playlist_url: &str) -> Result<Self, String> {
        let mut url = playlist_url.to_string();
        let mut text = call_with_retry(&agent, &url).map_err(|_| format!("hls: playlist request failed ({})", short(&url)))?.into_string().map_err(|e| e.to_string())?;
        // master playlist -> follow the first variant
        if text.contains("#EXT-X-STREAM-INF") {
            let lines: Vec<&str> = text.lines().collect();
            let mut variant = None;
            for (i, l) in lines.iter().enumerate() {
                if l.starts_with("#EXT-X-STREAM-INF") { variant = lines.get(i + 1).map(|s| s.trim().to_string()); break; }
            }
            let v = variant.ok_or("hls: empty master playlist")?;
            url = join(&url, &v);
            text = call_with_retry(&agent, &url).map_err(|_| format!("hls: variant playlist request failed ({})", short(&url)))?.into_string().map_err(|e| e.to_string())?;
        }
        // encrypted segments (AES-128, SAMPLE-AES, DRM) are not played
        for l in text.lines() {
            if l.starts_with("#EXT-X-KEY") && !l.contains("METHOD=NONE") {
                return Err("hls: encrypted stream (not supported)".into());
            }
        }
        let mut asc = None;
        if let Some(map_line) = text.lines().find(|l| l.starts_with("#EXT-X-MAP")) {
            let rel = uri_attr(map_line).ok_or("hls: #EXT-X-MAP without URI")?;
            let init = download(&agent, &join(&url, &rel))?;
            asc = Some(fmp4::asc_from_init(&init)?);
        }
        let segs: Vec<String> = text.lines().map(|l| l.trim()).filter(|l| !l.is_empty() && !l.starts_with('#')).map(|l| join(&url, l)).collect();
        if segs.is_empty() { return Err("hls: no segments".into()); }
        let len_ms = length_of(&text, segs.len());

        // download thread: stays up to AHEAD_SEGMENTS segments in front of the decoder
        let (tx, rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(if cpushare::max() && !cpushare::is_background() { AHEAD_SEGMENTS_MAX } else { AHEAD_SEGMENTS });
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let hurry = cpushare::is_background() && !cpushare::thrifty();
        std::thread::Builder::new().name("aw-hls".into()).stack_size(512 * 1024).spawn(move || {
            let mut coming = VecDeque::new();
            for (i, seg) in segs.iter().enumerate() {
                if stop2.load(Relaxed) { return; }
                for n in i + coming.len()..segs.len().min(i + if !hurry { 0 } else if i < LATER { AT_ONCE } else { AT_ONCE_LATER }) { coming.push_back(fetch_beside(&agent, &segs[n], asc)); }
                let item = match coming.pop_front().flatten() {
                    Some(rx) => rx.recv().unwrap_or_else(|_| Err(io::Error::other("hls: a download ended early"))),
                    None => fetch_segment(&agent, seg, asc),
                };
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
mod tests {
    use super::*;

    #[test]
    fn segments_fetched_together_come_in_order() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let (now, most) = (Arc::new(std::sync::atomic::AtomicUsize::new(0)), Arc::new(std::sync::atomic::AtomicUsize::new(0)));
        let (n, m) = (now.clone(), most.clone());
        std::thread::spawn(move || for s in l.incoming() {
            let (mut s, now, most) = (s.unwrap(), n.clone(), m.clone());
            std::thread::spawn(move || {
                let mut head = [0; 2048];
                let got = s.read(&mut head).unwrap();
                let path = String::from_utf8_lossy(&head[..got]).split(' ').nth(1).unwrap_or("").to_string();
                let body = match path.strip_prefix('/').and_then(|p| p.parse::<u64>().ok()) {
                    Some(i) => {
                        most.fetch_max(now.fetch_add(1, Relaxed) + 1, Relaxed);
                        // the first of each few takes longest
                        std::thread::sleep(Duration::from_millis(40 - i % 4 * 10));
                        now.fetch_sub(1, Relaxed);
                        format!("<{i}>")
                    }
                    None => (0..20).map(|i| format!("#EXTINF:1,\n{i}\n")).collect::<String>() + "#EXT-X-ENDLIST\n",
                };
                let _ = std::io::Write::write_all(&mut s, format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes());
            });
        });
        let all: String = (0..20).map(|i| format!("<{i}>")).collect();
        for hurry in [false, true] {
            most.store(0, Relaxed);
            let text = std::thread::spawn(move || {
                if hurry { cpushare::set_background(); }
                let mut text = String::new();
                HlsReader::open(soundcloud::agent(), &format!("http://127.0.0.1:{port}/list")).unwrap().read_to_string(&mut text).unwrap();
                text
            }).join().unwrap();
            assert_eq!(text, all);
            let most = most.load(Relaxed);
            assert!(if hurry { (2..=AT_ONCE_LATER).contains(&most) } else { most == 1 }, "{hurry}: {most} at once");
        }
    }

    #[test]
    fn the_playlist_says_how_long_it_is() {
        let t = "#EXTM3U\n#EXT-X-TARGETDURATION:10\n#EXTINF:9.9845,\na.m4s\n#EXTINF:9.9845,title\nb.m4s\n#EXTINF:9.0155,\nc.m4s\n#EXT-X-ENDLIST\n";
        assert_eq!(length_of(t, 3), Some(28_984));
        assert_eq!(length_of(t, 4), None, "a segment without its length");
        assert_eq!(length_of(&t.replace("#EXT-X-ENDLIST\n", ""), 3), None, "it goes on");
        assert_eq!(length_of("#EXTM3U\n#EXT-X-ENDLIST\n", 0), None);
    }
}
