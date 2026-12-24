//! `GET /v5/websocket`: a v5 client gets its session and everything that happens in it here, without v4.
//! Commands can be sent here too: a `request` runs through the same router as REST, so both behave alike. The session is the same kind v4 uses, so attach, resume and clean-up are shared.
use super::*;
use axum::{body::Body, extract::ws::{Message, WebSocket, WebSocketUpgrade}};
use tokio::{sync::{mpsc, OwnedSemaphorePermit, Semaphore}, task::JoinHandle};
use tower::ServiceExt;

const TICK: Duration = Duration::from_millis(500);
const POSITION: Duration = Duration::from_secs(5);
const PING: Duration = Duration::from_secs(5);
const STATS: Duration = Duration::from_secs(60);
const SILENCE: Duration = Duration::from_secs(60);
/// a snapshot is the largest thing a client may send
const MAX_INCOMING: usize = 2 * 1024 * 1024 + 4096;
const MAX_IN_FLIGHT: usize = 32;
const MAX_ID: usize = 128;
/// a client that does not take a message for this long is dropped
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESUME_SECS: u64 = 3600;

pub(super) fn routes() -> Router<Arc<App>> {
    Router::new()
        .route("/v5/websocket", get(upgrade))
        .route("/v5/sessions/:sid", axum::routing::patch(patch_session))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SessionBody { resuming: Option<bool>, timeout_seconds: Option<u64> }

async fn patch_session(State(app): State<Arc<App>>, Path(sid): Path<String>, body: axum::body::Bytes) -> Response {
    let b: SessionBody = match parse(&body) { Ok(b) => b, Err(e) => return e.into_response() };
    if b.timeout_seconds.is_some_and(|t| t > MAX_RESUME_SECS) { return bad("timeoutSeconds must be 0 to 3600").into_response(); }
    let Some(sess) = get_session(&app, &sid) else { return fail(StatusCode::NOT_FOUND, "session not found").into_response() };
    let mut r = sess.resume.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(v) = b.resuming { r.0 = v; }
    if let Some(v) = b.timeout_seconds { r.1 = v; }
    Json(json!({"resuming": r.0, "timeoutSeconds": r.1})).into_response()
}

async fn upgrade(State(app): State<Arc<App>>, h: HeaderMap, up: WebSocketUpgrade) -> Response {
    let Some(uid) = h.get("user-id").and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok()) else {
        return bad("User-Id header required").into_response();
    };
    let resume = h.get("session-id").and_then(|v| v.to_str().ok()).map(str::to_string);
    let auth = h.get(header::AUTHORIZATION).cloned().unwrap_or_else(|| HeaderValue::from_static(""));
    up.max_message_size(MAX_INCOMING).on_upgrade(move |sock| run(app, uid, resume, auth, sock)).into_response()
}

/// the v5 form of a message queued for the session (they are written in Lavalink v4 form)
fn convert(raw: &str) -> Option<Value> {
    let mut v: Value = serde_json::from_str(raw).ok()?;
    if v["op"] != "event" { return None; }
    let kind = match v["type"].as_str()? {
        "TrackStartEvent" => "trackStart",
        "TrackEndEvent" => "trackEnd",
        "TrackExceptionEvent" => "trackException",
        "TrackStuckEvent" => "trackStuck",
        "WebSocketClosedEvent" => "voiceClosed",
        "QueueEndEvent" => "queueEnd",
        _ => return None,
    };
    let o = v.as_object_mut()?;
    o.remove("op");
    if let Some(e) = o.remove("exception") { o.insert("error".into(), json!({"message": e["message"], "severity": e["severity"]})); }
    o.insert("type".into(), json!(kind));
    Some(v)
}

/// the player view with the queue summed up: the tracks are read over REST when `revision` changes
fn summary(mut v: Value) -> Value {
    let q = &v["queue"];
    v["queue"] = json!({"length": q["tracks"].as_array().map_or(0, Vec::len), "repeat": q["repeat"], "revision": q["revision"]});
    v
}

// ------------------------------------------------------------------ requests
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Request {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    method: String,
    path: String,
    body: Option<Value>,
    if_match: Option<String>,
    idempotency_key: Option<String>,
}

fn response(id: Value, status: StatusCode, body: Value) -> Value {
    json!({"type": "response", "id": id, "status": status.as_u16(), "body": body})
}

fn refusal(id: Value, status: StatusCode, message: &str) -> Value {
    response(id, status, json!({"error": {"code": code(status, message), "message": message, "status": status.as_u16()}}))
}

fn read_request(text: &str) -> Result<Request, Value> {
    // the id is echoed even when the rest is wrong, so the caller can tell which request failed
    let id = serde_json::from_str::<Value>(text).ok().and_then(|v| v["id"].as_str().filter(|i| i.len() <= MAX_ID).map(str::to_string));
    let fail = |m: &str| refusal(json!(id), StatusCode::BAD_REQUEST, m);
    let r: Request = serde_json::from_str(text).map_err(|e| fail(&format!("invalid message: {e}")))?;
    if r.kind != "request" { return Err(fail("type must be request")); }
    if r.id.len() > MAX_ID { return Err(fail("id must be at most 128 bytes")); }
    Ok(r)
}

/// where a request goes: players of this session, or the parts of v5 that belong to no session
fn target(sid: &str, path: &str) -> Option<String> {
    let name = path.split('?').next().unwrap_or("");
    if name == "/players" || name.starts_with("/players/") { Some(format!("/v5/sessions/{sid}{path}")) }
    else if ["/tracks", "/presets", "/node"].contains(&name) { Some(format!("/v5{path}")) }
    else { None }
}

/// requests about one player run in the order sent; different players do not wait for each other
fn lane(path: &str) -> String {
    let mut parts = path.split(['/', '?']).skip(1);
    match (parts.next(), parts.next()) { (Some("players"), Some(gid)) => gid.to_string(), _ => String::new() }
}

async fn call(router: Router, sid: &str, auth: HeaderValue, r: Request) -> Value {
    let id = json!(r.id);
    let Some(uri) = target(sid, &r.path) else { return refusal(id, StatusCode::NOT_FOUND, "unknown path") };
    let mut b = axum::http::Request::builder().method(r.method.as_str()).uri(uri).header(header::AUTHORIZATION, auth);
    if let Some(v) = &r.if_match { b = b.header(header::IF_MATCH, v); }
    if let Some(v) = &r.idempotency_key { b = b.header("idempotency-key", v); }
    let body = r.body.map_or_else(Body::empty, |v| Body::from(v.to_string()));
    let Ok(req) = b.body(body) else { return refusal(id, StatusCode::BAD_REQUEST, "invalid method, path or header value") };
    let res = match router.oneshot(req).await { Ok(r) => r, Err(never) => match never {} };
    let status = res.status();
    // an event stream never ends: it has no place in an answer
    if res.headers().get(header::CONTENT_TYPE).is_some_and(|v| v.as_bytes().starts_with(b"text/event-stream")) {
        return refusal(id, StatusCode::BAD_REQUEST, "events already arrive on this socket");
    }
    match axum::body::to_bytes(res.into_body(), usize::MAX).await {
        Ok(b) => response(id, status, serde_json::from_slice(&b).unwrap_or(Value::Null)),
        Err(_) => refusal(id, StatusCode::INTERNAL_SERVER_ERROR, "the answer could not be read"),
    }
}

/// an answer keeps its slot until it has been sent, so a slow reader cannot pile them up
type Answer = (Value, OwnedSemaphorePermit);

/// the requests of one socket that are running
struct Calls { router: Router, sid: String, auth: HeaderValue, slots: Arc<Semaphore>, lanes: HashMap<String, JoinHandle<()>>, done: mpsc::UnboundedSender<Answer> }

impl Calls {
    /// Some(message) when the request cannot be run at all
    fn start(&mut self, text: &str) -> Option<Value> {
        let r = match read_request(text) { Ok(r) => r, Err(m) => return Some(m) };
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            return Some(refusal(json!(r.id), StatusCode::TOO_MANY_REQUESTS, "too many requests in flight"));
        };
        self.lanes.retain(|_, h| !h.is_finished());
        let key = lane(&r.path);
        let before = self.lanes.remove(&key);
        let (router, sid, auth, done) = (self.router.clone(), self.sid.clone(), self.auth.clone(), self.done.clone());
        // not aborted when the socket goes: a command that was accepted is carried out
        self.lanes.insert(key, tokio::spawn(async move {
            if let Some(h) = before { let _ = h.await; }
            let _ = done.send((call(router, &sid, auth, r).await, slot));
        }));
        None
    }
}

// ------------------------------------------------------------------ state
/// what was last sent for each player
type Sent = HashMap<String, (Value, Instant)>;

/// the messages owed for how the players look now: changed, moved on while playing, or gone
fn diff(sent: &mut Sent, now: Vec<(String, Value)>) -> Vec<Value> {
    let mut out = Vec::new();
    sent.retain(|gid, _| {
        let here = now.iter().any(|(g, _)| g == gid);
        if !here { out.push(json!({"type": "playerDestroyed", "guildId": gid})); }
        here
    });
    for (gid, view) in now {
        let steady = extras::steady(view.clone());
        match sent.get_mut(&gid) {
            Some((last, at)) if *last == steady => if view["status"] == "playing" && at.elapsed() >= POSITION {
                *at = Instant::now();
                out.push(json!({"type": "position", "guildId": view["guildId"], "positionMs": view["positionMs"], "pingMs": view["voice"]["pingMs"]}));
            },
            _ => {
                sent.insert(gid, (steady, Instant::now()));
                out.push(json!({"type": "player", "guildId": view["guildId"], "player": view}));
            }
        }
    }
    out
}

fn guild_ids(sess: &Session) -> Vec<String> { sess.players.lock().unwrap_or_else(|e| e.into_inner()).keys().cloned().collect() }

/// every player of the session; the lock is taken once per player so commands are not held up
fn views(sess: &Arc<Session>) -> Vec<(String, Value)> {
    guild_ids(sess).into_iter().filter_map(|gid| {
        let mut ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
        let p = ps.get_mut(&gid)?;
        if p.voice.is_some() { v4::check_stuck(sess, p); }
        let v = summary(player_view(p));
        drop(ps);
        Some((gid, v))
    }).collect()
}

async fn push(s: &mut WebSocket, m: Message) -> bool { matches!(tokio::time::timeout(SEND_TIMEOUT, s.send(m)).await, Ok(Ok(()))) }
async fn send(s: &mut WebSocket, v: &Value) -> bool { push(s, Message::Text(v.to_string())).await }

async fn run(app: Arc<App>, uid: u64, wanted: Option<String>, auth: HeaderValue, mut s: WebSocket) {
    let (sess, mut events, resumed) = v4::attach_session(&app, uid, wanted);
    let (resuming, timeout) = *sess.resume.lock().unwrap_or_else(|e| e.into_inner());
    let ready = json!({"type": "ready", "sessionId": sess.id, "resumed": resumed,
        "resuming": resuming, "timeoutSeconds": timeout, "players": guild_ids(&sess)});
    let mut alive = send(&mut s, &ready).await;

    let (done, mut answers) = mpsc::unbounded_channel();
    let router = super::router(app.clone()).layer(axum::middleware::from_fn(crate::api::error_format)).with_state(app.clone());
    let mut calls = Calls { router, sid: sess.id.clone(), auth, slots: Arc::new(Semaphore::new(MAX_IN_FLIGHT)), lanes: HashMap::new(), done };
    let mut sent = Sent::new();
    let mut tick = tokio::time::interval(TICK);
    let mut ping = tokio::time::interval(PING);
    let mut stats = tokio::time::interval(STATS);
    let mut heard = Instant::now();
    while alive {
        tokio::select! {
            m = s.recv() => match m {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(m)) => {
                    heard = Instant::now();
                    if let Message::Text(t) = m { if let Some(v) = calls.start(&t) { alive = send(&mut s, &v).await; } }
                }
            },
            Some((v, _slot)) = answers.recv() => {
                alive = send(&mut s, &v).await;
                tick.reset_immediately(); // show what the request changed without waiting
            }
            e = events.recv() => match e {
                Some(raw) => if let Some(v) = convert(&raw) { alive = send(&mut s, &v).await; },
                None => break,
            },
            _ = tick.tick() => for v in diff(&mut sent, views(&sess)) {
                if !send(&mut s, &v).await { alive = false; break; }
            },
            // a client that vanished without closing answers no ping
            _ = ping.tick() => if heard.elapsed() > SILENCE || !push(&mut s, Message::Ping(Vec::new())).await { break },
            _ = stats.tick() => {
                let mut v = node_json(&app);
                v["type"] = json!("stats");
                v["frameStats"] = v4::minute_frames(&sess);
                alive = send(&mut s, &v).await;
            }
        }
    }
    v4::detach_session(app, sess, events);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v4_events_become_v5_messages() {
        let v = convert(r#"{"op":"event","type":"TrackEndEvent","guildId":"1","track":{"a":1},"reason":"finished"}"#).unwrap();
        assert_eq!(v, json!({"type":"trackEnd","guildId":"1","track":{"a":1},"reason":"finished"}));
        let v = convert(r#"{"op":"event","type":"TrackExceptionEvent","guildId":"1","exception":{"message":"m","severity":"common","cause":"m"}}"#).unwrap();
        assert_eq!(v, json!({"type":"trackException","guildId":"1","error":{"message":"m","severity":"common"}}));
        assert!(convert(r#"{"op":"stats"}"#).is_none());
        assert!(convert(r#"{"op":"event","type":"Other"}"#).is_none());
    }

    #[test]
    fn a_player_is_sent_on_change_and_reported_when_gone() {
        let view = |paused: bool, position: u64| vec![("1".to_string(), json!({"guildId":"1","status":"paused","paused":paused,"positionMs":position,"voice":{}}))];
        let mut sent = Sent::new();
        assert_eq!(diff(&mut sent, view(false, 0))[0]["type"], "player");
        assert!(diff(&mut sent, view(false, 500)).is_empty());
        assert_eq!(diff(&mut sent, view(true, 500))[0]["player"]["paused"], true);
        assert_eq!(diff(&mut sent, Vec::new()), [json!({"type":"playerDestroyed","guildId":"1"})]);
        assert!(sent.is_empty());
    }

    #[test]
    fn only_the_position_is_sent_while_nothing_else_changes() {
        let view = |p: u64| vec![("1".to_string(), json!({"guildId":"1","status":"playing","positionMs":p,"voice":{"pingMs":3}}))];
        let mut sent = Sent::new();
        diff(&mut sent, view(0));
        assert!(diff(&mut sent, view(500)).is_empty());
        sent.get_mut("1").unwrap().1 -= POSITION;
        assert_eq!(diff(&mut sent, view(5000)), [json!({"type":"position","guildId":"1","positionMs":5000,"pingMs":3})]);
    }

    #[test]
    fn requests_stay_inside_their_session() {
        assert_eq!(target("s", "/players/1/queue").as_deref(), Some("/v5/sessions/s/players/1/queue"));
        assert_eq!(target("s", "/tracks?query=a/b").as_deref(), Some("/v5/tracks?query=a/b"));
        for bad in ["/sessions/x/players", "/playersx", "/websocket", "players", "/v4/stats"] { assert_eq!(target("s", bad), None, "{bad}"); }
        assert_eq!(lane("/players/1/queue/items"), "1");
        assert_eq!(lane("/players/2"), "2");
        assert_eq!(lane("/tracks?query=x"), "");
    }

    #[test]
    fn bad_requests_keep_their_id() {
        let m = read_request(r#"{"type":"request","id":"7","method":"GET","path":"/node","x":1}"#).err().unwrap();
        assert_eq!((m["id"].clone(), m["status"].clone()), (json!("7"), json!(400)));
        assert_eq!(read_request("nonsense").err().unwrap()["id"], Value::Null);
        assert!(read_request(r#"{"type":"request","id":"7","method":"GET","path":"/node"}"#).is_ok());
    }

    #[test]
    fn the_queue_is_summed_up() {
        let v = summary(json!({"queue":{"tracks":[1,2],"repeat":"off","revision":"ab","history":[]}}));
        assert_eq!(v["queue"], json!({"length":2,"repeat":"off","revision":"ab"}));
    }
}
