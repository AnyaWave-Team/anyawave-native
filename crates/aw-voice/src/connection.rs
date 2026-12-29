//! Voice gateway v8 connection (async, one tokio task per voice connection) + DAVE handshake.
//! Audio itself is NOT sent from here: after SESSION_DESCRIPTION a `VoiceSender` is handed to a scheduler shard.
//!
//! Logging: connection milestones are `info`. With AW_LOG_VERBOSE every gateway message in both directions is logged
//! (`debug`: opcode and name; `trace`: the JSON payload), plus handshake timings, UDP discovery, heartbeat round trips and
//! every DAVE step with sizes. The voice token, the session id and the secret key are NEVER written to the log.
use aw_engine::say;
use crate::dave::DaveCtx;
use crate::gateway::*;
use crate::{crypto::Transport, rtp::Rtp, sender::*, udp};
use aw_engine::scheduler::Tickable;
use futures_util::{stream::{SplitSink, SplitStream}, SinkExt, StreamExt};
use serde_json::{json, Value};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use std::sync::{mpsc::Sender, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpStream;
use tokio::sync::{mpsc::UnboundedSender, Notify};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

type Tx = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type Fail = (u16, String);

/// name of a voice gateway opcode, for the log
fn op_name(op: u64) -> &'static str {
    match op {
        0 => "IDENTIFY", 1 => "SELECT_PROTOCOL", 2 => "READY", 3 => "HEARTBEAT", 4 => "SESSION_DESCRIPTION", 5 => "SPEAKING", 6 => "HEARTBEAT_ACK",
        7 => "RESUME", 8 => "HELLO", 9 => "RESUMED", 11 => "CLIENTS_CONNECT", 13 => "CLIENT_DISCONNECT",
        21 => "DAVE_PREPARE_TRANSITION", 22 => "DAVE_EXECUTE_TRANSITION", 23 => "DAVE_TRANSITION_READY", 24 => "DAVE_PREPARE_EPOCH",
        25 => "MLS_EXTERNAL_SENDER", 26 => "MLS_KEY_PACKAGE", 27 => "MLS_PROPOSALS", 28 => "MLS_COMMIT_WELCOME", 29 => "MLS_ANNOUNCE_COMMIT",
        30 => "MLS_WELCOME", 31 => "MLS_INVALID_COMMIT",
        _ => "unknown",
    }
}

/// what a close code of the voice gateway usually means
fn close_hint(code: u16) -> &'static str {
    match code {
        1000 | 1001 => "normal close",
        1005 => "closed without a code",
        1006 => "connection dropped (network, or Discord closed it abruptly)",
        1011 => "internal error on our side",
        4001 => "unknown opcode sent",
        4002 => "payload could not be decoded",
        4003 => "sent something before identifying",
        4004 => "authentication failed (voice token wrong or expired)",
        4005 => "identified twice",
        4006 => "session is no longer valid (new voice server or session id)",
        4009 => "session timed out",
        4011 => "voice server not found",
        4012 => "unknown protocol",
        4014 => "disconnected: kicked, channel deleted, or the voice server moved",
        4015 => "voice server crashed",
        4016 => "unknown encryption mode",
        4017 => "DAVE end-to-end encryption is required",
        4020 => "bad request",
        4021 => "rate limited",
        4022 => "call terminated",
        _ => "",
    }
}

/// copy of a gateway payload that is safe to log: credentials are replaced
fn scrub(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, x)| {
            let secret = matches!(k.as_str(), "token" | "secret_key" | "session_id");
            (k.clone(), if secret { Value::String("<hidden>".into()) } else { scrub(x) })
        }).collect()),
        Value::Array(a) => Value::Array(a.iter().map(scrub).collect()),
        other => other.clone(),
    }
}

#[derive(Clone)]
pub struct VoiceParams {
    pub guild_id: u64,
    pub user_id: u64,
    pub channel_id: u64,
    pub session_id: String,
    pub token: String,
    pub endpoint: String,
}

#[derive(Clone)]
pub struct VoiceHandle {
    pub connected: Arc<AtomicBool>,
    pub ping_ms: Arc<AtomicI64>,
    pub stats: Arc<FrameStats>,
    closed: Arc<AtomicBool>,
    notify: Arc<Notify>,
}
impl VoiceHandle {
    /// true once this connection is finished for good (a new one is needed)
    pub fn is_closed(&self) -> bool { self.closed.load(Relaxed) }
    pub fn close(&self) {
        self.closed.store(true, Relaxed);
        self.notify.notify_one();
    }
}

/// Must be called from inside a tokio runtime.
pub fn connect(p: VoiceParams, shard: Sender<Box<dyn Tickable>>, slot: Arc<PlayerSlot>, events: UnboundedSender<VoiceEvent>) -> VoiceHandle {
    let h = VoiceHandle {
        connected: Arc::new(AtomicBool::new(false)),
        ping_ms: Arc::new(AtomicI64::new(-1)),
        stats: Arc::new(FrameStats::default()),
        closed: Arc::new(AtomicBool::new(false)),
        notify: Arc::new(Notify::new()),
    };
    let hh = h.clone();
    let gid = p.guild_id;
    tracing::debug!("voice[{gid}] connecting: channel {}, endpoint {}", p.channel_id, p.endpoint);
    tokio::spawn(async move {
        let r = run(p, shard, slot, events.clone(), hh.clone()).await;
        hh.closed.store(true, Relaxed);
        hh.connected.store(false, Relaxed);
        if r.is_ok() { tracing::debug!("voice[{gid}] connection closed by the player"); }
        if let Err((code, reason)) = r {
            let hint = close_hint(code);
            tracing::warn!(icon = "👋", easy = %say!(en: "{room}: {why}", th: "{room}: {why}", es: "{room}: {why}", room = say::room(gid), why = say::voice_closed(say::lang(), code)), "voice[{gid}] closed: code={code}{} reason={reason}", if hint.is_empty() { String::new() } else { format!(" ({hint})") });
            let _ = events.send(VoiceEvent::Closed { code, reason });
        }
    });
    h
}

fn conn_closed(h: &VoiceHandle) -> bool { h.closed.load(Relaxed) }

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// time from websocket open until audio can be sent (or until a resume is confirmed)
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// heartbeats in a row without an answer before the connection is treated as dead
const MAX_MISSED_ACKS: u8 = 2;
const MAX_RESUMES: u32 = 5;

/// 1006 = the network connection broke, 4015 = the voice server crashed. Everything else is final.
fn resumable(code: u16) -> bool { matches!(code, 1006 | 4015) }

type Rx = SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>;

/// Candidate websocket URLs for the `endpoint` of VOICE_SERVER_UPDATE, best first.
/// The endpoint is "host", "host:port" or (newer) "host:port/<path>": host, port AND path must all
/// reach the voice server, otherwise it answers 404 (or 4006). Alternatives are only tried when
/// the previous one is refused.
fn voice_ws_urls(endpoint: &str) -> Result<Vec<String>, Fail> {
    let bad = || (1006u16, format!("invalid voice endpoint: {endpoint:?}"));
    let raw = endpoint.trim();
    let mut rest = raw;
    for scheme in ["wss://", "ws://", "https://", "http://"] {
        if raw.len() >= scheme.len() && raw.is_char_boundary(scheme.len()) && raw[..scheme.len()].eq_ignore_ascii_case(scheme) {
            rest = &raw[scheme.len()..];
            break;
        }
    }
    // a query string / fragment / trailing text is ours to add, not the endpoint's
    let rest = rest.split(|c: char| matches!(c, '?' | '#') || c.is_whitespace()).next().unwrap_or("");
    let (hostport, path) = match rest.find('/') { Some(i) => (&rest[..i], rest[i..].trim_end_matches('/')), None => (rest, "") };
    let hostport = hostport.to_ascii_lowercase();
    let (host, port) = match hostport.rfind(':') {
        Some(i) if !hostport[i..].contains(']') => match hostport[i + 1..].parse::<u16>() {
            Ok(p) if p != 0 => (hostport[..i].to_string(), Some(p)),
            _ => return Err(bad()),
        },
        _ => (hostport.clone(), None),
    };
    let host = host.trim_end_matches('.');
    let host_ok = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '[' | ']' | ':'));
    let path_ok = path.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '-' | '~' | '%'));
    if !host_ok || !path_ok { return Err(bad()); }

    let with_port = match port { Some(p) => format!("{host}:{p}"), None => host.to_string() };
    let mut urls = vec![format!("wss://{with_port}{path}/?v=8")];
    if !path.is_empty() { urls.push(format!("wss://{with_port}{path}?v=8")); }
    if port.is_some_and(|p| p != 443) { urls.push(format!("wss://{host}{path}/?v=8")); }   // standard port as a last resort
    Ok(urls)
}

/// Try the candidates in order; the first that connects wins. Returns it together with its URL (used again for resume).
async fn open_voice_ws(urls: &[String], guild: u64) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, String), String> {
    let mut last = String::new();
    for u in urls {
        match open_ws(u).await {
            Ok(ws) => return Ok((ws, u.clone())),
            Err(e) => { tracing::warn!(easy = %say!(en: "{room}: cannot reach the Discord voice server: {why}", th: "{room}: ต่อเซิร์ฟเวอร์เสียงของ Discord ไม่ได้: {why}", es: "{room}: no se puede conectar con el servidor de voz de Discord: {why}", room = say::room(guild), why = say::why(&e)), "voice[{guild}] websocket failed: {e}"); last = e; }
        }
    }
    Err(last)
}

/// Connect, and when the server answers with an HTTP error say who answered and what.
async fn open_ws(url: &str) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, String> {
    use tokio_tungstenite::tungstenite::Error as E;
    match tokio::time::timeout(CONNECT_TIMEOUT, connect_async(url)).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(E::Http(r))) => {
            let body = r.body().as_deref().map(|b| String::from_utf8_lossy(&b[..b.len().min(120)]).into_owned()).unwrap_or_default();
            let server = r.headers().get("server").and_then(|v| v.to_str().ok()).unwrap_or("?");
            Err(format!("HTTP {} from {url} (server: {server}, body: {body:?})", r.status()))
        }
        Ok(Err(e)) => Err(format!("{e} ({url})")),
        Err(_) => Err(format!("timed out after {CONNECT_TIMEOUT:?} ({url})")),
    }
}

struct Conn {
    tx: Tx,
    p: VoiceParams,
    shard: Sender<Box<dyn Tickable>>,
    slot: Arc<PlayerSlot>,
    events: UnboundedSender<VoiceEvent>,
    h: VoiceHandle,
    seq: i64,
    ssrc: u32,
    sock: Option<UdpSocket>,
    hb_sent: Option<Instant>,
    hb_ms: Option<u64>,
    missed_acks: u8,
    /// false while a handshake or a resume is still waiting for its answer
    ready: bool,
    resumes: u32,
    dave: Arc<Mutex<DaveCtx>>,
    t0: Instant,   // when the websocket was opened (log timings)
}

enum Ev { Stop, Timeout, Beat, Msg(Option<Result<Message, tokio_tungstenite::tungstenite::Error>>) }

async fn run(p: VoiceParams, shard: Sender<Box<dyn Tickable>>, slot: Arc<PlayerSlot>, events: UnboundedSender<VoiceEvent>, h: VoiceHandle) -> Result<(), Fail> {
    // Reuse the exact same normalized URL for the initial connection and Resume.
    let urls = voice_ws_urls(&p.endpoint)?;
    tracing::debug!("voice[{}] endpoint {:?} gives {} websocket address(es): {}", p.guild_id, p.endpoint, urls.len(), urls.join(", "));
    let t_ws = Instant::now();
    let (ws, ws_url) = open_voice_ws(&urls, p.guild_id).await.map_err(|e| (1006u16, format!("connect: {e}")))?;
    tracing::info!(easy = "", "voice[{}] websocket connected", p.guild_id);
    tracing::debug!("voice[{}] websocket to {ws_url} opened in {} ms", p.guild_id, t_ws.elapsed().as_millis());
    let (tx, mut rx) = ws.split();
    let dave = Arc::new(Mutex::new(DaveCtx::new(p.user_id, p.channel_id)));
    let mut conn = Conn { tx, p: p.clone(), shard, slot, events, h, seq: -1, ssrc: 0, sock: None, hb_sent: None, hb_ms: None,
                          missed_acks: 0, ready: false, resumes: 0, dave, t0: Instant::now() };
    conn.send_json(identify(p.guild_id, p.user_id, &p.session_id, &p.token)).await?;

    loop {
        let Err((mut code, mut reason)) = conn.drive(&mut rx).await else { return Ok(()) };
        // resume: only once audio is set up; the sender keeps running meanwhile
        loop {
            if conn_closed(&conn.h) { return Ok(()); }
            if !resumable(code) || !conn.h.connected.load(Relaxed) || conn.resumes >= MAX_RESUMES { return Err((code, reason)); }
            conn.resumes += 1;
            let wait = Duration::from_millis(500 * (1u64 << (conn.resumes - 1).min(4)));
            tracing::warn!(easy = %say!(en: "{room}: lost the voice connection, joining again ({n} of {MAX_RESUMES})", th: "{room}: เสียงหลุด กำลังต่อใหม่ (ครั้งที่ {n} จาก {MAX_RESUMES})", es: "{room}: se perdió la conexión de voz, reconectando ({n} de {MAX_RESUMES})", room = say::room(p.guild_id), n = conn.resumes), "voice[{}] connection lost ({code} {reason}; {}), resume {}/{MAX_RESUMES} in {wait:?}", p.guild_id, close_hint(code), conn.resumes);
            tokio::select! { _ = tokio::time::sleep(wait) => {}, _ = conn.h.notify.notified() => return Ok(()) }
            let t_re = Instant::now();
            match open_ws(&ws_url).await {
                Ok(ws) => {
                    tracing::debug!("voice[{}] websocket re-opened in {} ms, sending RESUME (seq_ack {})", p.guild_id, t_re.elapsed().as_millis(), conn.seq);
                    let (tx, new_rx) = ws.split();
                    conn.tx = tx;
                    rx = new_rx;
                    conn.hb_sent = None;
                    conn.hb_ms = None;
                    conn.missed_acks = 0;
                    conn.ready = false;
                    match conn.send_json(resume(p.guild_id, &p.session_id, &p.token, conn.seq)).await {
                        Ok(()) => break,
                        Err(e) => { code = e.0; reason = e.1; }
                    }
                }
                Err(e) => { code = 1006; reason = format!("reconnect: {e}"); }
            }
        }
    }
}

impl Conn {
    /// Read one websocket until it fails (Err) or the player closes the connection (Ok).
    async fn drive(&mut self, rx: &mut Rx) -> Result<(), Fail> {
        let notify = self.h.notify.clone();
        let mut hb: Option<tokio::time::Interval> = None;
        let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
        loop {
            if self.h.closed.load(Relaxed) { return Ok(()); }
            let ev = tokio::select! {
                _ = notify.notified() => Ev::Stop,
                _ = tokio::time::sleep_until(deadline), if !self.ready => Ev::Timeout,
                _ = async { match hb.as_mut() { Some(i) => { i.tick().await; } None => std::future::pending::<()>().await } } => Ev::Beat,
                m = rx.next() => Ev::Msg(m),
            };
            match ev {
                Ev::Stop => {
                    if self.ssrc != 0 { let _ = self.send_json(silent(self.ssrc)).await; }
                    return Ok(());
                }
                Ev::Timeout => {
                    let stage = if self.hb_ms.is_none() && self.ssrc == 0 { "no HELLO/READY received" } else if self.ssrc == 0 { "waiting for READY" } else { "waiting for SESSION_DESCRIPTION" };
                    tracing::warn!(easy = %say!(en: "{room}: Discord does not answer, the bot could not join the voice channel", th: "{room}: Discord ไม่ตอบ บอทเข้าห้องเสียงไม่สำเร็จ", es: "{room}: Discord no responde, el bot no pudo entrar al canal de voz", room = say::room(self.p.guild_id)), "voice[{}] handshake timed out after {} ms: {stage}", self.p.guild_id, self.t0.elapsed().as_millis());
                    return Err((1006, "voice handshake timed out".into()));
                }
                Ev::Beat => {
                    if self.hb_sent.is_some() {
                        self.missed_acks += 1;
                        tracing::warn!(easy = %say!(en: "{room}: Discord answers slowly", th: "{room}: Discord ตอบช้า", es: "{room}: Discord responde lento", room = say::room(self.p.guild_id)), "voice[{}] heartbeat not acknowledged ({} of {MAX_MISSED_ACKS} missed)", self.p.guild_id, self.missed_acks);
                        if self.missed_acks >= MAX_MISSED_ACKS { return Err((1006, "heartbeat not answered".into())); }
                    }
                    self.heartbeat().await?;
                }
                Ev::Msg(None) => return Err((1006, "websocket stream ended".into())),
                Ev::Msg(Some(Err(e))) => return Err((1006, e.to_string())),
                Ev::Msg(Some(Ok(m))) => match m {
                    Message::Text(t) => self.on_text(&t).await?,
                    Message::Binary(b) => self.on_binary(&b).await?,
                    Message::Close(cf) => {
                        let (c, r) = cf.map(|c| (u16::from(c.code), c.reason.to_string())).unwrap_or((1005, String::new()));
                        tracing::debug!("voice[{}] gateway sent a close frame after {} ms: code {c} ({}), reason {r:?}", self.p.guild_id, self.t0.elapsed().as_millis(), close_hint(c));
                        return Err((c, r));
                    }
                    _ => {}
                },
            }
            if let Some(ms) = self.hb_ms.take() {
                let mut i = tokio::time::interval(Duration::from_millis(ms.max(1000)));
                i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                hb = Some(i);
            }
        }
    }
    async fn send_json(&mut self, v: Value) -> Result<(), Fail> {
        let op = v["op"].as_u64().unwrap_or(999);
        if op == 3 { tracing::trace!("voice[{}] -> HEARTBEAT {}", self.p.guild_id, scrub(&v)); }
        else {
            tracing::debug!("voice[{}] -> op {op} {} (+{} ms)", self.p.guild_id, op_name(op), self.t0.elapsed().as_millis());
            tracing::trace!("voice[{}] -> payload {}", self.p.guild_id, scrub(&v));
        }
        self.tx.send(Message::Text(v.to_string())).await.map_err(|e| { tracing::debug!("voice[{}] send of op {op} failed: {e}", self.p.guild_id); (1006u16, e.to_string()) })
    }
    async fn send_bin(&mut self, op: u8, payload: &[u8]) -> Result<(), Fail> {
        tracing::debug!("voice[{}] -> binary op {op} {} ({} bytes, +{} ms)", self.p.guild_id, op_name(op as u64), payload.len(), self.t0.elapsed().as_millis());
        let mut m = Vec::with_capacity(1 + payload.len());
        m.push(op);
        m.extend_from_slice(payload);
        self.tx.send(Message::Binary(m)).await.map_err(|e| (1006u16, e.to_string()))
    }
    async fn heartbeat(&mut self) -> Result<(), Fail> {
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        self.hb_sent = Some(Instant::now());
        self.send_json(json!({"op":3,"d":{"t":t,"seq_ack":self.seq}})).await
    }

    /// Prepare transition `id` -> `ver` (after a commit/welcome, or op 21).
    /// id 0 = execute immediately and send no ready; otherwise tell the gateway we are ready (op 23)
    /// and wait for op 22 to actually switch keys.
    /// `via` only says what triggered it, for the log
    async fn begin_transition(&mut self, id: u16, ver: u16, via: &str) -> Result<(), Fail> {
        let r = { let mut d = self.dave.lock().unwrap_or_else(|e| e.into_inner()); d.prepare_transition(id, ver) };
        if let Err(e) = r {
            tracing::warn!(easy = %say!(en: "{room}: trouble with the encryption of the sound, trying again", th: "{room}: การเข้ารหัสเสียงมีปัญหา กำลังลองใหม่", es: "{room}: problema con el cifrado del audio, reintentando", room = say::room(self.p.guild_id)), "voice[{}] dave: prepare_transition({id}, v{ver}) failed [via {via}]: {e}", self.p.guild_id);
            return self.recover(Some(id)).await;
        }
        if id == 0 {
            let r = { let mut d = self.dave.lock().unwrap_or_else(|e| e.into_inner()); d.execute_transition(0) };
            match r {
                Ok(_) => tracing::info!(easy = "", "voice[{}] dave: initial transition executed (v{ver}) [via {via}]", self.p.guild_id),
                Err(e) => tracing::debug!("voice[{}] dave: execute_transition(0) [via {via}]: {e}", self.p.guild_id),
            }
        } else {
            tracing::debug!("voice[{}] dave: transition {id} (v{ver}) prepared [via {via}], telling the gateway we are ready", self.p.guild_id);
            self.send_json(transition_ready(id)).await?;
        }
        Ok(())
    }

    /// unprocessable commit/welcome: tell the gateway, reset local group, send a fresh key package
    async fn recover(&mut self, id: Option<u16>) -> Result<(), Fail> {
        if let Some(id) = id { self.send_json(invalid_commit(id)).await?; }
        let kp = { let mut d = self.dave.lock().unwrap_or_else(|e| e.into_inner()); let v = d.version.max(1); d.init(v) };
        if let Some(kp) = kp.map_err(|e| (1011u16, e))? { self.send_bin(OP_MLS_KEY_PACKAGE, &kp).await?; }
        Ok(())
    }

    async fn on_text(&mut self, t: &str) -> Result<(), Fail> {
        let v: Value = serde_json::from_str(t).map_err(|e| (1007u16, e.to_string()))?;
        if let Some(s) = v["seq"].as_i64() { self.seq = s; }
        let d = &v["d"];
        let op_raw = v["op"].as_u64().unwrap_or(999);
        if op_raw == 6 { tracing::trace!("voice[{}] <- HEARTBEAT_ACK", self.p.guild_id); }
        else {
            tracing::debug!("voice[{}] <- op {op_raw} {} (seq {}, +{} ms)", self.p.guild_id, op_name(op_raw), self.seq, self.t0.elapsed().as_millis());
            tracing::trace!("voice[{}] <- payload {}", self.p.guild_id, scrub(&v));
        }
        match op_raw as u8 {
            OP_HELLO => {
                self.hb_ms = d["heartbeat_interval"].as_f64().map(|x| x as u64);
                tracing::debug!("voice[{}] hello: heartbeat every {:?} ms", self.p.guild_id, self.hb_ms);
            }
            OP_HEARTBEAT_ACK => {
                self.missed_acks = 0;
                if let Some(t0) = self.hb_sent.take() {
                    let ms = t0.elapsed().as_millis() as i64;
                    self.h.ping_ms.store(ms, Relaxed);
                    tracing::trace!("voice[{}] heartbeat round trip {ms} ms", self.p.guild_id);
                }
            }
            OP_READY => {
                self.ssrc = d["ssrc"].as_u64().unwrap_or(0) as u32;
                let ip = d["ip"].as_str().unwrap_or("").to_string();
                let port = d["port"].as_u64().unwrap_or(0) as u16;
                let modes: Vec<String> = d["modes"].as_array()
                    .map(|a| a.iter().filter_map(|m| m.as_str().map(String::from)).collect()).unwrap_or_default();
                let mode = if modes.iter().any(|m| m == "aead_aes256_gcm_rtpsize") { "aead_aes256_gcm_rtpsize" } else { "aead_xchacha20_poly1305_rtpsize" };
                let addr: SocketAddr = format!("{ip}:{port}").parse().map_err(|e| (1011u16, format!("addr: {e}")))?;
                let ssrc = self.ssrc;
                tracing::debug!("voice[{}] ready: media server {addr}, ssrc {ssrc}, server offers {modes:?}, chosen {mode}", self.p.guild_id);
                let t_udp = Instant::now();
                let (sock, my_ip, my_port) = tokio::task::spawn_blocking(move || -> std::io::Result<(UdpSocket, String, u16)> {
                    let s = udp::bind()?;
                    s.set_read_timeout(Some(Duration::from_secs(2)))?;
                    let (ip, port) = udp::discover(&s, addr, ssrc)?;
                    s.connect(addr)?;
                    s.set_nonblocking(true)?;
                    udp::stop_listening(&s);
                    Ok((s, ip, port))
                }).await.map_err(|e| (1011u16, e.to_string()))?.map_err(|e| (1011u16, format!("udp: {e}")))?;
                tracing::info!(easy = "", "voice[{}] ready: ssrc={} mode={mode} external={my_ip}:{my_port}", self.p.guild_id, self.ssrc);
                tracing::debug!("voice[{}] UDP bound and IP discovery answered in {} ms (local {:?})", self.p.guild_id, t_udp.elapsed().as_millis(), sock.local_addr().ok());
                self.sock = Some(sock);
                self.send_json(select_protocol(&my_ip, my_port, mode)).await?;
            }
            OP_SESSION_DESC => {
                let key: Vec<u8> = d["secret_key"].as_array()
                    .map(|a| a.iter().map(|x| x.as_u64().unwrap_or(0) as u8).collect()).unwrap_or_default();
                let key: [u8; 32] = key.try_into().map_err(|_| (1002u16, "bad secret_key".to_string()))?;
                let mode = d["mode"].as_str().unwrap_or("aead_xchacha20_poly1305_rtpsize").to_string();
                let transport = Transport::new(&mode, &key).ok_or_else(|| (1002u16, format!("unsupported mode {mode}")))?;
                let ver = d["dave_protocol_version"].as_u64().unwrap_or(0) as u16;

                tracing::info!(easy = "", "voice[{}] session description: mode={mode} dave_protocol_version={ver}", self.p.guild_id);
                self.send_json(speaking(self.ssrc)).await?;
                let kp = { let mut g = self.dave.lock().unwrap_or_else(|e| e.into_inner()); g.init(ver) };
                if let Some(kp) = kp.map_err(|e| (1011u16, e))? { self.send_bin(OP_MLS_KEY_PACKAGE, &kp).await?; }

                let sock = self.sock.take().ok_or_else(|| (1011u16, "udp not ready".to_string()))?;
                let seed = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(1);
                let rtp = Rtp { seq: (seed & 0xffff) as u16, ts: seed, ssrc: self.ssrc };
                let mut sender = VoiceSender::new(sock, transport, rtp, self.dave.clone(), self.slot.clone(),
                                                  self.events.clone(), self.h.stats.clone(), self.h.closed.clone());
                sender.set_label(self.p.guild_id.to_string());
                self.shard.send(Box::new(sender)).map_err(|_| (1011u16, "scheduler down".to_string()))?;
                tracing::debug!("voice[{}] audio path ready {} ms after the websocket opened (sender handed to the scheduler, rtp ssrc {})", self.p.guild_id, self.t0.elapsed().as_millis(), self.ssrc);
                self.ready = true;
                self.h.connected.store(true, Relaxed);
                let _ = self.events.send(VoiceEvent::Connected);
            }
            OP_RESUMED => {
                self.ready = true;
                self.resumes = 0;
                tracing::info!(icon = "✅", easy = %say!(en: "{room}: the voice connection is back", th: "{room}: เสียงกลับมาแล้ว", es: "{room}: la conexión de voz ha vuelto", room = say::room(self.p.guild_id)), "voice[{}] session resumed", self.p.guild_id);
                tracing::debug!("voice[{}] resume answered {} ms after the websocket was first opened", self.p.guild_id, self.t0.elapsed().as_millis());
            }
            OP_CLIENTS_CONNECT => {
                let ids: Vec<u64> = d["user_ids"].as_array()
                    .map(|a| a.iter().filter_map(|x| x.as_str().and_then(|s| s.parse().ok())).collect()).unwrap_or_default();
                tracing::debug!("voice[{}] {} user(s) joined the call: {ids:?}", self.p.guild_id, ids.len());
                if let Ok(mut g) = self.dave.lock() { g.add_users(&ids); }
            }
            OP_CLIENT_DISCONNECT => {
                if let Some(u) = d["user_id"].as_str().and_then(|s| s.parse::<u64>().ok()) {
                    tracing::debug!("voice[{}] user {u} left the call", self.p.guild_id);
                    if let Ok(mut g) = self.dave.lock() { g.remove_user(u); }
                }
            }
            OP_DAVE_PREPARE_TRANSITION => {
                let id = d["transition_id"].as_u64().unwrap_or(0) as u16;
                let ver = d["protocol_version"].as_u64().unwrap_or(0) as u16;
                self.begin_transition(id, ver, "op21 prepare_transition from the gateway").await?;
            }
            OP_DAVE_EXECUTE_TRANSITION => {
                let id = d["transition_id"].as_u64().unwrap_or(0) as u16;
                let r = { let mut g = self.dave.lock().unwrap_or_else(|e| e.into_inner()); g.execute_transition(id) };
                match r {
                    Ok(true) => tracing::info!(easy = "", "voice[{}] dave: transition {id} executed", self.p.guild_id),
                    Ok(false) => tracing::debug!("voice[{}] dave: execute {id}: nothing pending", self.p.guild_id),
                    Err(e) => tracing::warn!(easy = %say!(en: "{room}: trouble with the encryption of the sound, trying again", th: "{room}: การเข้ารหัสเสียงมีปัญหา กำลังลองใหม่", es: "{room}: problema con el cifrado del audio, reintentando", room = say::room(self.p.guild_id)), "voice[{}] dave: execute_transition({id}) failed: {e}", self.p.guild_id),
                }
            }
            OP_DAVE_PREPARE_EPOCH => {
                // epoch == 1 => the MLS group is (re)created from scratch: new key package.
                // Other epochs are informational; the commit/welcome that follows carries the transition id.
                let ver = d["protocol_version"].as_u64().unwrap_or(0) as u16;
                let epoch = d["epoch"].as_u64().unwrap_or(0);
                tracing::debug!("voice[{}] dave: prepare_epoch {epoch} (v{ver}){}", self.p.guild_id, if epoch == 1 && ver > 0 { ": new group, sending a fresh key package" } else { "" });
                if epoch == 1 && ver > 0 {
                    let kp = { let mut g = self.dave.lock().unwrap_or_else(|e| e.into_inner()); g.init(ver) };
                    if let Some(kp) = kp.map_err(|e| (1011u16, e))? { self.send_bin(OP_MLS_KEY_PACKAGE, &kp).await?; }
                }
            }
            other => tracing::debug!("voice[{}] ignoring gateway op {other}", self.p.guild_id),
        }
        Ok(())
    }

    async fn on_binary(&mut self, b: &[u8]) -> Result<(), Fail> {
        if b.len() < 3 { return Ok(()); }
        self.seq = u16::from_be_bytes([b[0], b[1]]) as i64;
        let op = b[2];
        let pl = &b[3..];
        tracing::debug!("voice[{}] <- binary op {op} {} ({} bytes, seq {}, +{} ms)", self.p.guild_id, op_name(op as u64), pl.len(), self.seq, self.t0.elapsed().as_millis());
        match op {
            OP_MLS_EXTERNAL_SENDER => {
                let r = { let mut d = self.dave.lock().unwrap_or_else(|e| e.into_inner()); d.set_external_sender(pl) };
                match r {
                    Ok(_) => tracing::debug!("voice[{}] dave: external sender accepted ({} bytes)", self.p.guild_id, pl.len()),
                    Err(e) => tracing::warn!(easy = %say!(en: "{room}: trouble with the encryption of the sound ({e})", th: "{room}: การเข้ารหัสเสียงมีปัญหา ({e})", es: "{room}: problema con el cifrado del audio ({e})", room = say::room(self.p.guild_id)), "voice[{}] dave external sender: {e}", self.p.guild_id),
                }
            }
            OP_MLS_PROPOSALS => {
                if pl.is_empty() { return Ok(()); }
                tracing::debug!("voice[{}] dave: proposals, operation type {}, {} bytes", self.p.guild_id, pl[0], pl.len() - 1);
                let r = { let mut d = self.dave.lock().unwrap_or_else(|e| e.into_inner()); d.process_proposals(pl[0], &pl[1..]) };
                match r {
                    Ok(Some(cw)) => {
                        tracing::info!(easy = "", "voice[{}] dave: sending commit{}", self.p.guild_id, if cw.welcome.is_some() { "+welcome" } else { "" });
                        tracing::debug!("voice[{}] dave: commit {} bytes, welcome {} bytes", self.p.guild_id, cw.commit.len(), cw.welcome.as_ref().map(|w| w.len()).unwrap_or(0));
                        let mut out = cw.commit;
                        if let Some(w) = cw.welcome { out.extend_from_slice(&w); }
                        self.send_bin(OP_MLS_COMMIT_WELCOME, &out).await?;
                    }
                    Ok(None) => tracing::debug!("voice[{}] dave: proposals processed, nothing to commit", self.p.guild_id),
                    Err(e) => { tracing::warn!(easy = %say!(en: "{room}: trouble with the encryption of the sound ({e})", th: "{room}: การเข้ารหัสเสียงมีปัญหา ({e})", es: "{room}: problema con el cifrado del audio ({e})", room = say::room(self.p.guild_id)), "voice[{}] dave proposals: {e}", self.p.guild_id); self.recover(None).await?; }
                }
            }
            OP_MLS_ANNOUNCE_COMMIT | OP_MLS_WELCOME => {
                if pl.len() < 2 { return Ok(()); }
                let id = u16::from_be_bytes([pl[0], pl[1]]);
                let (r, ver) = {
                    let mut d = self.dave.lock().unwrap_or_else(|e| e.into_inner());
                    let r = if op == OP_MLS_ANNOUNCE_COMMIT { d.process_commit(&pl[2..]) } else { d.process_welcome(&pl[2..]).map(|_| true) };
                    (r, d.version)
                };
                match r {
                    Ok(true) => {
                        tracing::info!(easy = "", "voice[{}] dave: op{op} processed, preparing transition {id} (v{ver})", self.p.guild_id);
                        let via = if op == OP_MLS_ANNOUNCE_COMMIT { "op29 announced commit" } else { "op30 welcome" };
                        self.begin_transition(id, ver, via).await?;
                    }
                    Ok(false) => tracing::debug!("voice[{}] dave: commit for transition {id} ignored", self.p.guild_id),
                    Err(e) => { tracing::warn!(easy = %say!(en: "{room}: trouble with the encryption of the sound, trying again", th: "{room}: การเข้ารหัสเสียงมีปัญหา กำลังลองใหม่", es: "{room}: problema con el cifrado del audio, reintentando", room = say::room(self.p.guild_id)), "voice[{}] dave commit/welcome (op{op}, transition {id}): {e}", self.p.guild_id); self.recover(Some(id)).await?; }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{close_hint, op_name, resumable, scrub, voice_ws_urls};
    use serde_json::json;

    #[test]
    fn endpoint_variants_keep_host_port_and_path() {
        let u = |e: &str| voice_ws_urls(e).unwrap();
        assert_eq!(u("weu.discord.media"), ["wss://weu.discord.media/?v=8"]);
        assert_eq!(u("sweetwater-1.discord.media:443"), ["wss://sweetwater-1.discord.media:443/?v=8"]);
        assert_eq!(u("enam.discord.media:443/1234"), ["wss://enam.discord.media:443/1234/?v=8", "wss://enam.discord.media:443/1234?v=8"]);
        assert_eq!(u(" WSS://C-X.Discord.Media.:2096/55/?v=8\n"), [
            "wss://c-x.discord.media:2096/55/?v=8", "wss://c-x.discord.media:2096/55?v=8", "wss://c-x.discord.media/55/?v=8"]);
        assert_eq!(u("[2001:db8::1]:443"), ["wss://[2001:db8::1]:443/?v=8"]);
    }

    #[test]
    fn endpoint_garbage_is_rejected_with_the_value() {
        for e in ["", "   ", "/55", ":443", "host:0", "host:99999", "ho$st.com", "host.com/a$b", "https://"] {
            let err = voice_ws_urls(e).unwrap_err();
            assert!(err.1.contains("invalid voice endpoint"), "{e:?}");
        }
    }

    #[test]
    fn credentials_never_reach_the_log() {
        let v = json!({"op":0,"d":{"server_id":"1","user_id":"2","session_id":"SESSION","token":"TOKEN","nested":[{"secret_key":[1,2,3]}]}});
        let shown = scrub(&v).to_string();
        for secret in ["SESSION", "TOKEN", "[1,2,3]"] { assert!(!shown.contains(secret), "{shown}"); }
        assert!(shown.contains("server_id") && shown.contains("<hidden>"));
        let sd = json!({"op":4,"d":{"mode":"aead_aes256_gcm_rtpsize","secret_key":[9,9,9],"dave_protocol_version":1}});
        let shown = scrub(&sd).to_string();
        assert!(!shown.contains("[9,9,9]") && shown.contains("dave_protocol_version"));
    }

    #[test]
    fn opcodes_and_close_codes_have_names() {
        assert_eq!(op_name(29), "MLS_ANNOUNCE_COMMIT");
        assert_eq!(op_name(21), "DAVE_PREPARE_TRANSITION");
        assert_eq!(op_name(77), "unknown");
        assert!(close_hint(4004).contains("authentication"));
        assert!(close_hint(4014).contains("kicked"));
        assert_eq!(close_hint(4242), "");
    }

    #[test]
    fn only_network_and_server_crashes_are_resumed() {
        assert!(resumable(1006) && resumable(4015));
        for c in [1000, 4004, 4006, 4009, 4014] { assert!(!resumable(c), "{c}"); }
    }
}
