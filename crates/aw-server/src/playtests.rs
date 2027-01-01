//! Songs played in real time through the real producer and voice sender (without Discord): what a client is told and when.
use super::*;
use aw_voice::{crypto::Transport, dave::DaveCtx, rtp::Rtp, sender::{FrameStats, VoiceSender}};
use std::{io::{Read, Write}, net::UdpSocket, sync::{atomic::AtomicBool, OnceLock}};

const PASSWORD: &str = "playtests-correct-horse-battery";
/// (path, requests so far)
static ASKED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// `http://127.0.0.1:port/<name><seconds>.wav`, a quiet noise with range requests. In front of the name may be
/// `wait<ms>/` (so long until the answer), `cut<ms>/` (it breaks off there and cannot be continued), `once/` (gone after the first time),
/// `plain/` (no ranges).
fn server() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| {
        const RATE: usize = 48_000;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        std::thread::spawn(move || for s in l.incoming().flatten() {
            std::thread::spawn(move || {
                let mut s = s;
                let mut b = [0u8; 4096];
                let k = s.read(&mut b).unwrap_or(0);
                let req = String::from_utf8_lossy(&b[..k]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                let before = { let mut a = ASKED.lock().unwrap(); a.push(path.clone()); a.iter().filter(|p| **p == path).count() - 1 };
                let from = req.to_ascii_lowercase().split("bytes=").nth(1).and_then(|r| r.split('-').next()?.parse::<usize>().ok()).unwrap_or(0);
                let number = |what: &str| path.split('/').find_map(|p| p.strip_prefix(what)?.parse::<u64>().ok());
                if let Some(ms) = number("wait") { std::thread::sleep(Duration::from_millis(ms)); }
                let cut = number("cut").map_or(usize::MAX, |ms| ms as usize * RATE / 500);
                if from >= cut || (path.contains("/once/") && before > 0) {
                    let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    return;
                }
                let secs: usize = path.rsplit('/').next().unwrap().trim_end_matches(".wav").trim_start_matches(|c: char| !c.is_ascii_digit()).parse().unwrap();
                let n = secs * RATE * 2;
                let mut f = b"RIFF".to_vec();
                f.extend((36 + n as u32).to_le_bytes());
                f.extend(b"WAVEfmt ");
                for v in [16u32, 0x0001_0001, RATE as u32, RATE as u32 * 2, 0x0010_0002] { f.extend(v.to_le_bytes()); }
                f.extend(b"data");
                f.extend((n as u32).to_le_bytes());
                f.extend((0..n / 2).flat_map(|i| ((i * 7919 % 2003) as i16 - 1001).to_le_bytes()));
                let from = from.min(f.len() - 1);
                if path.contains("/plain/") {
                    let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", f.len());
                    let _ = s.write_all(&f[..cut.min(f.len())]);
                    return;
                }
                let _ = write!(s, "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", f.len() - 1, f.len(), f.len() - from);
                let _ = s.write_all(&f[from..cut.min(f.len())]);
            });
        });
        url
    })
}

struct Rig { app: Arc<App>, s: Arc<Session>, rx: UnboundedReceiver<String>, seen: Vec<String>, last: Instant, off: Arc<AtomicBool>, _u: UdpSocket }
impl Drop for Rig {
    fn drop(&mut self) {
        self.off.store(true, Relaxed);
        for p in self.s.players.lock().unwrap_or_else(|e| e.into_inner()).values_mut() { stop_track(p, &self.s, "cleanup"); }
    }
}

fn rig() -> Rig {
    static ENV: std::sync::Once = std::sync::Once::new();
    ENV.call_once(|| { std::env::set_var("AW_PASSWORD", PASSWORD); std::env::set_var("AW_ALLOW_PRIVATE", "1"); });
    let app = Arc::new(App { auth: auth::from_env_checked().unwrap(), hifi_max: 1, hifi_slots: Arc::new(tokio::sync::Semaphore::new(1)), hifi_wanted: Arc::default(),
        hifi_links: hifilink::Links::new(), hifi_url_key: false, max_players: 0, shards: Shards { tx: vec![], next: AtomicUsize::new(0) },
        sessions: Mutex::default(), started: Instant::now() });
    let (s, rx, _) = attach_session(&app, 1, None);
    let (u, tx) = (UdpSocket::bind("127.0.0.1:0").unwrap(), UdpSocket::bind("127.0.0.1:0").unwrap());
    tx.connect(u.local_addr().unwrap()).unwrap();
    let p = new_player(&s, 7);
    let off = Arc::new(AtomicBool::new(false));
    let sender = VoiceSender::new(tx, Transport::new("aead_aes256_gcm_rtpsize", &[9; 32]).unwrap(), Rtp { seq: 1, ts: 1, ssrc: 7 },
        Arc::new(Mutex::new(DaveCtx::new(1, 2))), p.slot.clone(), p.vtx.clone(), Arc::new(FrameStats::default()), off.clone());
    let shard = aw_engine::scheduler::spawn_shard("play", off.clone());
    shard.tx.send(Box::new(sender)).ok().unwrap();
    s.players.lock().unwrap().insert("7".into(), p);
    Rig { app, s, rx, seen: Vec::new(), last: Instant::now(), off, _u: u }
}

fn enc(f: &str) -> Value { make_track(make_info(&format!("{}/{f}", server())), json!({}))["encoded"].clone() }
fn head() -> HeaderMap { let mut h = HeaderMap::new(); h.insert("authorization", PASSWORD.parse().unwrap()); h }
async fn ms(n: u64) { tokio::time::sleep(Duration::from_millis(n)).await }

impl Rig {
    async fn patch(&self, b: Value) -> Value { self.update(b, false).await }
    async fn update(&self, b: Value, no_replace: bool) -> Value {
        let q = HashMap::from([("noReplace".to_string(), no_replace.to_string())]);
        let (st, j) = update_player(State(self.app.clone()), head(), Path((self.s.id.clone(), "7".into())), Query(q), Json(b)).await;
        assert!(st.is_success(), "{st} {}", j.0);
        j.0
    }
    async fn add(&self, f: &str) {
        let r = queue::add(State(self.app.clone()), head(), Path((self.s.id.clone(), "7".into())), Json(json!({"tracks": [{"encoded": enc(f)}]}))).await;
        assert!(r.0.is_success(), "{}", r.1.0);
    }
    fn pos(&self) -> u64 { position(&self.s.players.lock().unwrap()["7"]) }
    /// wait for the next event, which has to be `want` ("TrackEndEvent a5.wav finished"). How long it took, in ms
    async fn event(&mut self, want: &str) -> u64 {
        let e = tokio::time::timeout(Duration::from_secs(15), self.rx.recv()).await;
        let Ok(Some(e)) = e else { panic!("no event, expected {want}; before: {:?}", self.seen) };
        let v: Value = serde_json::from_str(&e).unwrap();
        let got = format!("{} {} {}", v["type"].as_str().unwrap_or("?"), v["track"]["info"]["title"].as_str().unwrap_or(""), v["reason"].as_str().unwrap_or("")).trim().to_string();
        assert_eq!(got, want, "before: {:?}", self.seen);
        self.seen.push(got);
        let took = self.last.elapsed().as_millis() as u64;
        self.last = Instant::now();
        took
    }
    async fn silent_for(&mut self, n: u64) {
        if let Ok(Some(e)) = tokio::time::timeout(Duration::from_millis(n), self.rx.recv()).await { panic!("unexpected: {e}; before: {:?}", self.seen); }
    }
}
fn about(got: u64, want: u64) -> bool { got.abs_diff(want) <= 600 }

#[tokio::test(flavor = "multi_thread")]
async fn an_end_time_counts_for_the_track_it_was_sent_for() {
    let mut r = rig();
    r.add("a3.wav").await;
    r.add("b20.wav").await;
    r.event("TrackStartEvent a3.wav").await;
    r.event("TrackEndEvent a3.wav finished").await;
    r.event("TrackStartEvent b20.wav").await;
    // the last second of the old track is still being heard
    assert_eq!(r.pos(), 0);
    r.patch(json!({"endTime": 2000})).await;
    let t = r.event("TrackEndEvent b20.wav finished").await;
    assert!((2000..=3600).contains(&t), "{t} ms: up to 1 s of the old one, and 2 s of the new one");
    r.event("QueueEndEvent").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_next_track_is_ready_when_the_end_time_comes() {
    let mut r = rig();
    r.patch(json!({"track": {"encoded": enc("a20.wav")}, "endTime": 4000})).await;
    r.add("wait1500/b20.wav").await;
    r.event("TrackStartEvent a20.wav").await;
    // reported when the producer gets there, up to 1 s before it is heard
    let t = r.event("TrackEndEvent a20.wav finished").await;
    assert!((2900..=4500).contains(&t), "{t}");
    r.event("TrackStartEvent b20.wav").await;
    ms(1500).await;
    let p = r.pos();
    assert!((300..=1700).contains(&p), "{p}: the new one is heard without a gap");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_end_time_sent_with_a_track_that_fades_in_is_for_that_track() {
    let mut r = rig();
    r.patch(json!({"track": {"encoded": enc("a20.wav")}, "crossfade": {"durationMs": 1000, "mode": "fixed"}})).await;
    r.event("TrackStartEvent a20.wav").await;
    ms(1500).await;
    r.patch(json!({"track": {"encoded": enc("b20.wav")}, "endTime": 3000, "nextTrack": {"encoded": enc("c20.wav")}})).await;
    r.event("TrackEndEvent a20.wav replaced").await;
    r.event("TrackStartEvent b20.wav").await;
    let t = r.event("TrackEndEvent b20.wav finished").await;
    assert!((1500..=3600).contains(&t), "{t}");
    r.event("TrackStartEvent c20.wav").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn in_the_last_second_it_is_not_too_late() {
    let mut r = rig();
    r.patch(json!({"track": {"encoded": enc("a3.wav")}})).await;
    r.event("TrackStartEvent a3.wav").await;
    while r.pos() < 2500 { ms(20).await; }
    r.patch(json!({"position": 1000})).await;
    assert_eq!(r.pos(), 1000);
    r.silent_for(1200).await;
    while r.pos() < 2500 { ms(20).await; }
    r.patch(json!({"nextTrack": {"encoded": enc("b2.wav")}})).await;
    r.event("TrackEndEvent a3.wav finished").await;
    r.event("TrackStartEvent b2.wav").await;
    // a client that has never used the queue is not told that it ended, whatever was replaced before
    r.patch(json!({"track": {"encoded": enc("c2.wav")}})).await;
    r.event("TrackEndEvent b2.wav replaced").await;
    r.event("TrackStartEvent c2.wav").await;
    assert!(about(r.event("TrackEndEvent c2.wav finished").await, 2100));
    r.silent_for(500).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_seek_while_paused_is_where_it_goes_on() {
    let r = rig();
    r.patch(json!({"track": {"encoded": enc("a60.wav")}, "position": 5000, "paused": true})).await;
    assert_eq!(r.pos(), 5000);
    r.patch(json!({"paused": false})).await;
    ms(1000).await;
    r.patch(json!({"paused": true})).await;
    let j = r.patch(json!({"position": 20_000})).await;
    assert_eq!(j["state"]["position"], 20_000);
    ms(500).await;
    for want in [30_000, 40_000] {
        let mut ps = r.s.players.lock().unwrap();
        let p = ps.get_mut("7").unwrap();
        let to = position(p) as i64 + 10_000;
        p.ctl.as_ref().unwrap().seek_to(to);
        assert_eq!(position(p), want);
    }
    ms(500).await;
    assert_eq!(r.pos(), 40_000);
    r.patch(json!({"paused": false})).await;
    ms(700).await;
    assert!(about(r.pos(), 40_700), "{}", r.pos());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_track_plays_although_the_old_one_breaks_off_first() {
    let mut r = rig();
    r.patch(json!({"track": {"encoded": enc("cut2500/a20.wav")}, "crossfade": {"durationMs": 2000}})).await;
    r.event("TrackStartEvent a20.wav").await;
    ms(500).await;
    r.patch(json!({"track": {"encoded": enc("wait6000/b20.wav")}, "position": 7000})).await;
    r.event("TrackExceptionEvent a20.wav").await;
    r.event("TrackEndEvent a20.wav loadFailed").await;
    r.event("TrackStartEvent b20.wav").await;
    assert_eq!(r.pos(), 7000);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_track_that_is_gone_is_looked_for_a_few_times_only() {
    let mut r = rig();
    r.patch(json!({"track": {"encoded": enc("once/a5.wav")}})).await;
    let st = queue::patch(State(r.app.clone()), head(), Path((r.s.id.clone(), "7".into())), Json(json!({"repeat": "track"}))).await.0;
    assert!(st.is_success());
    for e in ["TrackStartEvent a5.wav", "TrackExceptionEvent a5.wav", "TrackEndEvent a5.wav finished", "TrackStartEvent a5.wav", "TrackExceptionEvent a5.wav", "TrackEndEvent a5.wav loadFailed", "QueueEndEvent"] { r.event(e).await; }
    let n = ASKED.lock().unwrap().iter().filter(|p| p.contains("/once/")).count();
    assert!(n <= 8, "{n} requests");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_repeated_file_without_any_sound_ends() {
    let mut r = rig();
    r.patch(json!({"track": {"encoded": enc("wait300/empty0.wav")}})).await;
    let st = queue::patch(State(r.app.clone()), head(), Path((r.s.id.clone(), "7".into())), Json(json!({"repeat": "track"}))).await.0;
    assert!(st.is_success());
    for e in ["TrackStartEvent empty0.wav", "TrackExceptionEvent empty0.wav", "TrackEndEvent empty0.wav loadFailed", "QueueEndEvent"] { r.event(e).await; }
    r.silent_for(500).await;
    let n = ASKED.lock().unwrap().iter().filter(|p| p.contains("/empty0")).count();
    assert!(n <= 4, "{n} requests");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_track_is_not_paused_because_the_one_before_was() {
    let r = rig();
    let plays = |j: &Value| j["paused"] == false;
    r.patch(json!({"track": {"encoded": enc("a20.wav")}, "crossfade": {"durationMs": 2000}})).await;
    ms(500).await;
    assert!(!plays(&r.patch(json!({"paused": true})).await));
    let j = r.patch(json!({"track": {"encoded": enc("b20.wav")}})).await;
    assert!(plays(&j) && j["track"]["info"]["title"] == "b20.wav", "at once, without a fade out of the paused one: {j}");
    ms(1500).await;
    assert!(r.pos() > 500, "{}", r.pos());
    // userData alone is no new track
    r.patch(json!({"paused": true})).await;
    assert!(!plays(&r.patch(json!({"track": {"userData": {"a": 1}}})).await));
    // after a stop, too
    assert!(plays(&r.patch(json!({"track": {"encoded": null}})).await));
    r.patch(json!({"paused": true})).await;
    { let mut ps = r.s.players.lock().unwrap(); stop_track(ps.get_mut("7").unwrap(), &r.s, "stopped"); }
    r.add("c20.wav").await;
    ms(1500).await;
    assert!(r.pos() > 500, "{}", r.pos());
    // but the request may say so
    assert!(!plays(&r.patch(json!({"track": {"encoded": enc("d20.wav")}, "paused": true})).await));
    ms(700).await;
    assert_eq!(r.pos(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_replace_leaves_the_playing_track_alone() {
    let mut r = rig();
    r.patch(json!({"track": {"encoded": enc("a20.wav")}, "position": 8000})).await;
    r.event("TrackStartEvent a20.wav").await;
    ms(700).await;
    let j = r.update(json!({"track": {"encoded": enc("b20.wav")}, "position": 0, "endTime": 3000, "paused": true, "volume": 40}), true).await;
    assert_eq!((&j["track"]["info"]["title"], &j["paused"], &j["volume"]), (&json!("a20.wav"), &json!(false), &json!(40)));
    r.update(json!({"track": {"encoded": null}}), true).await;
    r.silent_for(1000).await;
    assert!(about(r.pos(), 9700), "{}", r.pos());
    // without a track in the request they are about the one that plays
    r.update(json!({"position": 2000}), true).await;
    assert_eq!(r.pos(), 2000);
    // nothing plays: it is not in the way of a new one
    r.patch(json!({"track": {"encoded": null}})).await;
    r.event("TrackEndEvent a20.wav stopped").await;
    r.update(json!({"track": {"encoded": enc("b20.wav")}, "position": 4000}), true).await;
    r.event("TrackStartEvent b20.wav").await;
    assert_eq!(r.pos(), 4000);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_breaks_is_not_the_end_of_the_song() {
    let mut r = rig();
    r.patch(json!({"track": {"encoded": enc("cut2000/plain/a10.wav")}})).await;
    for e in ["TrackStartEvent a10.wav", "TrackExceptionEvent a10.wav", "TrackEndEvent a10.wav loadFailed"] { r.event(e).await; }
    r.patch(json!({"track": {"encoded": enc("plain/a2.wav")}})).await;
    for e in ["TrackStartEvent a2.wav", "TrackEndEvent a2.wav finished"] { r.event(e).await; }
}

/// Lavalink's protocol library (Java, Kotlin) refuses a message that lacks one of its fields, or has null where it wants a text
#[tokio::test(flavor = "multi_thread")]
async fn answers_have_every_field_that_lavalink_clients_require() {
    let mut r = rig();
    let v = r.patch(json!({"volume": 50})).await["voice"].clone();
    assert_eq!(v, json!({"token": "", "endpoint": "", "sessionId": "", "channelId": null}));
    assert_eq!(load_identifier("nonsense"), json!({"loadType": "empty", "data": null}));
    let texts = |e: &Value| ["message", "severity", "cause", "causeStackTrace"].iter().all(|k| e[*k].is_string());
    assert!(texts(&load_error("x".into())["data"]));
    let i = info(State(r.app.clone()), head()).await.1.0;
    assert_eq!(i["version"].get("preRelease"), Some(&Value::Null));
    let j = r.patch(json!({"track": {"encoded": enc("wait300/none0.wav"), "userData": null}})).await;
    assert_eq!(j["track"]["userData"], json!({}));
    r.rx.recv().await;
    let e: Value = serde_json::from_str(&r.rx.recv().await.unwrap()).unwrap();
    assert!(e["type"] == "TrackExceptionEvent" && texts(&e["exception"]), "{e}");
}

/// A track that takes long to be found or opened must not hold up anything else: its thread kept the filters locked meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volume_filters_and_skips_do_not_wait_for_a_track_that_is_being_opened() {
    let r = rig();
    r.patch(json!({"track": {"encoded": enc("wait4000/a5.wav")}})).await;
    ms(300).await;
    let t = Instant::now();
    r.patch(json!({"volume": 50})).await;
    r.patch(json!({"filters": {"equalizer": [{"band": 1, "gain": 0.2}]}})).await;
    r.patch(json!({"track": {"encoded": enc("skipped/b20.wav")}})).await;
    assert!(t.elapsed() < Duration::from_millis(1_000), "the requests took {:?}", t.elapsed());
    while r.pos() < 20 && t.elapsed() < Duration::from_secs(6) { ms(5).await; }
    assert!(t.elapsed() < Duration::from_millis(2_000), "the sound of the other track took {:?}", t.elapsed());
}
