//! Rooms that play the same song: it is fetched and encoded once (songs.rs), and every room still gets all of it.
mod common;
use aw_engine::{dsp::FilterChain, producer::*, songs, sources};
use std::io::{Read, Write};
use std::collections::BTreeMap;
use std::sync::{atomic::Ordering::SeqCst, Arc, Mutex, Once};
use std::time::{Duration, Instant};

/// how often each address was opened at its start
static OPENED: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());
fn opened(url: &str) -> usize { OPENED.lock().unwrap().get(&url[url.rfind('/').unwrap()..]).copied().unwrap_or(0) }

/// a web server with one song of 60 s: a tone that rises by 100 Hz every 5 s. Returns its address.
fn server() -> String {
    static ONCE: Once = Once::new();
    static ADDR: Mutex<String> = Mutex::new(String::new());
    ONCE.call_once(|| {
        std::env::set_var("AW_SONG_CACHE_MB", "20");
        std::env::set_var("AW_ALLOW_PRIVATE", "1");   // the server is on this machine
        sources::set_song_key(|asked, _| asked.contains("/share/").then(|| asked.to_string()));
        let file = std::env::temp_dir().join(format!("aw-songs-{}.wav", std::process::id()));
        common::write_sine_wav(&file, 44100, 60.0, 440.0, 0.5);
        let mut wav = std::fs::read(&file).unwrap();
        let _ = std::fs::remove_file(&file);
        let head = wav.len() - 60 * 44100 * 4;
        for (i, f) in wav[head..].as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let hz = 400.0 + 100.0 * (i / (5 * 44100)) as f64;
            let v = ((i as f64 / 44100.0 * hz * std::f64::consts::TAU).sin() * 16000.0) as i16;
            f[..2].copy_from_slice(&v.to_le_bytes());
            f[2..].copy_from_slice(&v.to_le_bytes());
        }
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        *ADDR.lock().unwrap() = format!("http://{}", l.local_addr().unwrap());
        let wav = Arc::new(wav);
        std::thread::spawn(move || for c in l.incoming() {
            let (mut c, wav) = (c.unwrap(), wav.clone());
            std::thread::spawn(move || {
                let (mut req, mut b) = (Vec::new(), [0u8; 1024]);
                while !req.windows(4).any(|w| w == b"\r\n\r\n") { match c.read(&mut b) { Ok(n) if n > 0 => req.extend_from_slice(&b[..n]), _ => return } }
                let req = String::from_utf8_lossy(&req).to_ascii_lowercase();
                let from = req.split("range: bytes=").nth(1).and_then(|r| r.split('-').next()?.parse::<usize>().ok());
                let path = req.split(' ').nth(1).unwrap();
                if from.unwrap_or(0) == 0 { *OPENED.lock().unwrap().entry(path[path.rfind('/').unwrap()..].to_string()).or_default() += 1; }
                let a = from.unwrap_or(0).min(wav.len());
                let status = if from.is_some() { format!("206 Partial Content\r\nContent-Range: bytes {a}-{}/{}", wav.len() - 1, wav.len()) } else { "200 OK".into() };
                let _ = write!(c, "HTTP/1.1 {status}\r\nContent-Type: audio/wav\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", wav.len() - a);
                let _ = c.write_all(&wav[a..]);
            });
        });
    });
    ADDR.lock().unwrap().clone()
}

struct Room { ctl: Arc<Control>, rx: rtrb::Consumer<Packet>, chain: Arc<Mutex<FilterChain>> }

impl Room {
    fn new(url: &str, volume: f64) -> Room {
        let (ctl, chain, (tx, rx)) = (Control::new(), Arc::new(Mutex::new(FilterChain::new(48000))), packet_ring());
        chain.lock().unwrap().set("gain.volume", volume);
        chain.lock().unwrap().commit();
        spawn(Input::Url(url.into()), chain.clone(), tx, ctl.clone(), 0);
        Room { ctl, rx, chain }
    }
    /// the next `n` packets of what is played now, fewer at the end of the song
    fn take(&mut self, n: usize) -> Vec<Packet> {
        let (mut v, t) = (Vec::new(), Instant::now());
        while v.len() < n {
            match self.rx.pop() {
                Ok(p) => if p.epoch == self.ctl.epoch.load(SeqCst) { v.push(p) },
                Err(_) if self.ctl.finished.load(SeqCst) && self.rx.is_empty() => break,
                Err(_) => { assert!(t.elapsed() < Duration::from_secs(20), "only {} of {n} packets", v.len()); std::thread::sleep(Duration::from_millis(2)); }
            }
        }
        assert_eq!(*self.ctl.error.lock().unwrap(), None);
        v
    }
    fn seek(&mut self, ms: i64) {
        let e = self.ctl.epoch.load(SeqCst);
        self.ctl.seek_ms.store(ms, SeqCst);
        let t = Instant::now();
        while self.ctl.epoch.load(SeqCst) == e { let _ = self.rx.pop(); assert!(t.elapsed() < Duration::from_secs(20)); std::thread::sleep(Duration::from_millis(2)); }
    }
}
impl Drop for Room { fn drop(&mut self) { self.ctl.stop.store(true, SeqCst); } }

/// (pitch in Hz, peak) of the packets after the first 5
fn heard(p: &[Packet]) -> (f64, f32) {
    let mut e = 0;
    let d = unsafe { audiopus_sys::opus_decoder_create(48000, 2, &mut e) };
    let mut pcm = Vec::new();
    for (i, p) in p.iter().enumerate() {
        let mut b = vec![0f32; 5760 * 2];
        let n = unsafe { audiopus_sys::opus_decode_float(d, p.data.as_ptr(), p.len as i32, b.as_mut_ptr(), 5760, 0) };
        assert_eq!(n, 960);
        if i >= 5 { pcm.extend(b[..1920].as_chunks::<2>().0.iter().map(|f| f[0])); }
    }
    unsafe { audiopus_sys::opus_decoder_destroy(d) };
    let ups = pcm.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
    (ups as f64 / (pcm.len() as f64 / 48000.0), pcm.iter().fold(0.0, |a, b| a.max(b.abs())))
}
fn same(a: &[Packet], b: &[Packet]) -> bool { a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.data == b.data) }

#[test]
fn rooms_with_the_same_song_share_it() {
    let url = format!("{}/share/one.wav", server());
    let (mut a, mut b) = (Room::new(&url, 1.0), Room::new(&url, 1.0));
    let (pa, pb) = std::thread::scope(|s| { let h = s.spawn(|| a.take(100_000)); (h.join().unwrap(), b.take(100_000)) });
    assert!(pa.len().abs_diff(3000) <= 2, "all of the song: {} packets", pa.len());
    assert!(same(&pa, &pb) && pa.iter().all(|p| p.passthrough));
    assert_eq!((pa[0].pos_ms, pa[2999].pos_ms), (0, 59_980));
    // both may have opened it at the same moment, but only one went on
    assert!((1..=2).contains(&opened(&url)));
    let (hz, peak) = heard(&pa[500..600]);
    assert!((hz - 600.0).abs() < 12.0 && (0.45..0.55).contains(&peak), "10 s into the song: {hz} Hz, {peak}");
    // later: nothing is fetched any more, and any place is there at once
    let before = opened(&url);
    let mut c = Room::new(&url, 1.0);
    assert!(same(&c.take(200), &pa[..200]));
    c.seek(50_000);
    let p = c.take(50);
    assert!(same(&p, &pa[2500..2550]) && p[0].pos_ms == 50_000);
    assert_eq!(opened(&url), before);
    assert!(songs::holds().0 >= 1);
}

#[test]
fn a_room_that_jumps_ahead_goes_on_alone() {
    let url = format!("{}/share/jump.wav", server());
    let (mut a, mut b) = (Room::new(&url, 1.0), Room::new(&url, 1.0));
    let start = a.take(50);
    assert!(same(&start, &b.take(50)));
    // the writer is a few seconds ahead, not 40
    b.seek(41_000);
    let p = b.take(60);
    assert!(!p[0].passthrough && p[0].pos_ms.abs_diff(41_000) <= 60, "at {} ms", p[0].pos_ms);
    let hz = heard(&p).0;
    assert!((hz - 1200.0).abs() < 25.0, "{hz} Hz");
    // the other one hears nothing of it
    let p = a.take(250);
    assert!(p.iter().all(|p| p.passthrough) && p[0].pos_ms == 1000);
}

#[test]
fn the_volume_is_right_and_can_change() {
    let url = format!("{}/share/volume.wav", server());
    let (mut a, mut b, mut loud) = (Room::new(&url, 0.5), Room::new(&url, 0.5), Room::new(&url, 1.0));
    let p = a.take(100);
    assert!(same(&p, &b.take(100)) && p.iter().all(|p| p.passthrough), "same volume: shared");
    let peak = |p: &[Packet]| heard(p).1;
    assert!((0.22..0.28).contains(&peak(&p)) && (0.45..0.55).contains(&peak(&loud.take(100))));
    // one of them gets louder: only that one
    { let mut c = b.chain.lock().unwrap(); c.reset_params(); c.set("gain.volume", 0.8); c.commit(); }
    b.take(100);
    let p = b.take(100);
    assert!((0.36..0.44).contains(&peak(&p)) && p.iter().all(|p| !p.passthrough), "{}", peak(&p));
    let p = a.take(200);
    assert!((0.22..0.28).contains(&peak(&p[100..])) && p.iter().all(|p| p.passthrough));
}

#[test]
fn an_address_that_may_deliver_something_else_is_not_shared() {
    let url = format!("{}/any.wav", server());
    let (mut a, mut b) = (Room::new(&url, 1.0), Room::new(&url, 1.0));
    assert!(a.take(20).iter().chain(&b.take(20)).all(|p| !p.passthrough));
}
