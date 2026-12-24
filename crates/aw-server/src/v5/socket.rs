//! `GET /v5/websocket`: a v5 client gets its session and everything that happens in it here, without v4.
//! Commands stay on REST. The session is the same kind v4 uses, so attach, resume and clean-up are shared.
use super::*;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};

const TICK: Duration = Duration::from_millis(500);
const REFRESH: Duration = Duration::from_secs(10);
const PING: Duration = Duration::from_secs(5);
const STATS: Duration = Duration::from_secs(60);
const SILENCE: Duration = Duration::from_secs(60);
/// the client has nothing to say here
const MAX_INCOMING: usize = 4096;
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
    up.max_message_size(MAX_INCOMING).on_upgrade(move |sock| run(app, uid, resume, sock)).into_response()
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

/// what was last sent for each player
type Sent = HashMap<String, (Value, Instant)>;

/// the messages owed for how the players look now: changed, still playing after a while, or gone
fn diff(sent: &mut Sent, now: Vec<(String, Value)>) -> Vec<Value> {
    let mut out = Vec::new();
    sent.retain(|gid, _| {
        let here = now.iter().any(|(g, _)| g == gid);
        if !here { out.push(json!({"type": "playerDestroyed", "guildId": gid})); }
        here
    });
    for (gid, view) in now {
        let steady = extras::steady(view.clone());
        let due = sent.get(&gid).map_or(true, |(last, at)| *last != steady || (view["status"] == "playing" && at.elapsed() >= REFRESH));
        if due {
            sent.insert(gid, (steady, Instant::now()));
            out.push(json!({"type": "player", "guildId": view["guildId"], "player": view}));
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

async fn send(s: &mut WebSocket, v: &Value) -> bool { s.send(Message::Text(v.to_string())).await.is_ok() }

async fn run(app: Arc<App>, uid: u64, wanted: Option<String>, mut s: WebSocket) {
    let (sess, mut events, resumed) = v4::attach_session(&app, uid, wanted);
    let (resuming, timeout) = *sess.resume.lock().unwrap_or_else(|e| e.into_inner());
    let ready = json!({"type": "ready", "sessionId": sess.id, "resumed": resumed,
        "resuming": resuming, "timeoutSeconds": timeout, "players": guild_ids(&sess)});
    let mut alive = send(&mut s, &ready).await;

    let mut sent = Sent::new();
    let mut tick = tokio::time::interval(TICK);
    let mut ping = tokio::time::interval(PING);
    let mut stats = tokio::time::interval(STATS);
    let mut heard = Instant::now();
    while alive {
        tokio::select! {
            m = s.recv() => match m { Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break, _ => heard = Instant::now() },
            e = events.recv() => match e {
                Some(raw) => if let Some(v) = convert(&raw) { alive = send(&mut s, &v).await; },
                None => break,
            },
            _ = tick.tick() => for v in diff(&mut sent, views(&sess)) {
                if !send(&mut s, &v).await { alive = false; break; }
            },
            // a client that vanished without closing answers no ping
            _ = ping.tick() => if heard.elapsed() > SILENCE || s.send(Message::Ping(Vec::new())).await.is_err() { break },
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
    fn the_queue_is_summed_up() {
        let v = summary(json!({"queue":{"tracks":[1,2],"repeat":"off","revision":"ab","history":[]}}));
        assert_eq!(v["queue"], json!({"length":2,"repeat":"off","revision":"ab"}));
    }
}
