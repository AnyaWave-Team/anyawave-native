//! AnyaWave API v.1.3, served under /v5 (docs/api-v5.md). It runs next to the Lavalink v4 API and drives the same players.
//!
//! What it adds over v4: one error shape with stable codes, unknown fields are refused, the player and its queue
//! come back in one answer, queue edits can be guarded with `If-Match`, and POSTs can be retried safely with
//! `Idempotency-Key`.
mod extras;
mod socket;
pub use extras::Sleep;

use crate::{self as v4, get_session, queue, stop_track, App, Player, Session};
use axum::{
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{atomic::Ordering::Relaxed, Arc, Mutex},
    time::{Duration, Instant},
};

const MAX_BODY: usize = 256 * 1024;
const MAX_QUERY: usize = 2048;
const MAX_KEY: usize = 128;
const MAX_KEYS: usize = 4096;
const LOOKUPS: usize = 4;
const KEY_TTL: Duration = Duration::from_secs(600);

pub fn router(app: Arc<App>) -> Router<Arc<App>> {
    const P: &str = "/v5/sessions/:sid/players/:gid";
    Router::new()
        .route("/v5", get(index))
        .route("/v5/node", get(node))
        .route("/v5/plugins", get(plugins))
        .route("/v5/tracks", get(tracks))
        .route("/v5/sessions/:sid/players", get(players))
        .route(P, get(player).patch(update).delete(destroy))
        .route(&format!("{P}/actions"), post(action))
        .route(&format!("{P}/queue"), get(queue_get).patch(queue_patch).delete(queue_clear))
        .route(&format!("{P}/queue/items"), post(queue_add))
        .route(&format!("{P}/queue/items/:index"), axum::routing::delete(queue_remove))
        .route(&format!("{P}/queue/move"), post(queue_move))
        .route(&format!("{P}/queue/shuffle"), post(queue_shuffle))
        .merge(extras::routes(P))
        .merge(socket::routes())
        .route_layer(axum::middleware::from_fn_with_state(app, crate::require_auth))
        .layer(DefaultBodyLimit::max(MAX_BODY))
}

// ------------------------------------------------------------------ errors
/// stable, machine-readable name for an error
pub fn code(status: StatusCode, message: &str) -> &'static str {
    match (status.as_u16(), message) {
        (_, "session not found") => "session_not_found",
        (_, "player not found") => "player_not_found",
        (400, _) | (422, _) | (415, _) => "invalid_request",
        (401, _) => "unauthorized",
        (404, _) => "not_found",
        (405, _) => "method_not_allowed",
        (409, _) => "conflict",
        (412, _) => "revision_mismatch",
        (413, _) => "body_too_large",
        (429, _) => "rate_limited",
        (503, _) => "unavailable",
        (s, _) if s >= 500 => "internal",
        _ => "error",
    }
}

type Reply = (StatusCode, Json<Value>);
fn fail(status: StatusCode, message: &str) -> Reply { (status, Json(json!({"error": message}))) }
fn bad(message: &str) -> Reply { fail(StatusCode::BAD_REQUEST, message) }

// ------------------------------------------------------------------ views
/// changes whenever the order or content of the queue, or the repeat mode, changes
fn revision<'a>(tracks: impl Iterator<Item = &'a Value>, repeat: &str) -> String {
    let mut h = Sha256::new();
    h.update(repeat.as_bytes());
    for t in tracks {
        let e = t["encoded"].as_str().unwrap_or("");
        h.update((e.len() as u64).to_le_bytes());
        h.update(e.as_bytes());
        // the same song queued twice is told apart by its userData
        let d = t["userData"].to_string();
        h.update((d.len() as u64).to_le_bytes());
        h.update(d.as_bytes());
    }
    h.finalize()[..8].iter().map(|b| format!("{b:02x}")).collect()
}

fn queue_view(p: &Player) -> Value {
    let mut v = queue::view(&p.queue, p.next_track.as_ref());
    let rev = revision(v["tracks"].as_array().into_iter().flatten(), v["repeat"].as_str().unwrap_or(""));
    v["revision"] = json!(rev);
    v
}

fn player_view(p: &Player) -> Value {
    let v4 = v4::player_json(p);
    let status = match (&p.track, p.paused) { (None, _) => "idle", (Some(_), true) => "paused", (Some(_), false) => "playing" };
    json!({"guildId": v4["guildId"], "status": status, "track": v4["track"], "positionMs": v4["state"]["position"],
        "paused": p.paused, "volume": p.volume, "filters": p.filters, "crossfade": v4["crossfade"],
        "voice": {"connected": v4["state"]["connected"], "pingMs": v4["state"]["ping"],
                  "endpoint": v4["voice"]["endpoint"], "channelId": v4["voice"]["channelId"]},
        "queue": queue_view(p), "sleep": extras::sleep_view(p)})
}

fn with_etag(status: StatusCode, body: Value) -> Response {
    let rev = body.get("revision").or_else(|| body["queue"].get("revision")).and_then(Value::as_str).map(str::to_string);
    let mut res = (status, Json(body)).into_response();
    if let Some(v) = rev.and_then(|r| HeaderValue::from_str(&format!("\"{r}\"")).ok()) { res.headers_mut().insert(header::ETAG, v); }
    res
}

/// read one player under the session lock
fn read(app: &App, sid: &str, gid: &str, view: fn(&Player) -> Value) -> Result<Value, Reply> {
    let sess = get_session(app, sid).ok_or_else(|| fail(StatusCode::NOT_FOUND, "session not found"))?;
    let ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
    ps.get(gid).map(view).ok_or_else(|| fail(StatusCode::NOT_FOUND, "player not found"))
}

fn answer(r: Result<Value, Reply>) -> Response {
    match r { Ok(v) => with_etag(StatusCode::OK, v), Err(e) => e.into_response() }
}

// ------------------------------------------------------------------ If-Match / Idempotency-Key
/// `If-Match: "<revision>"` (optional): the edit only happens if the queue is still the one the caller saw
fn check_revision(h: &HeaderMap, p: &Player) -> Result<(), Reply> {
    let Some(want) = h.get(header::IF_MATCH) else { return Ok(()) };
    let want = want.to_str().unwrap_or("").trim().trim_matches('"');
    if want == "*" || queue_view_disarmed(p) == want { return Ok(()); }
    Err(fail(StatusCode::PRECONDITION_FAILED, "the queue changed: read it again and retry"))
}

/// inside `with_player` the prepared track is back in `items`, so this equals the revision the caller was given
fn queue_view_disarmed(p: &Player) -> String {
    let v = queue::view(&p.queue, None);
    revision(p.queue.items.iter(), v["repeat"].as_str().unwrap_or(""))
}

enum Seen { Running, Done }
struct Stored { body_hash: [u8; 32], state: Seen, at: Instant }
static KEYS: Mutex<Option<HashMap<String, Stored>>> = Mutex::new(None);

fn keys<T>(f: impl FnOnce(&mut HashMap<String, Stored>) -> T) -> T {
    f(KEYS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new))
}

/// holds a key while its request runs; forgotten again unless the request succeeded (also when the client hangs up)
struct Claim(Option<String>);
impl Claim {
    fn done(mut self) {
        if let Some(k) = self.0.take() { keys(|m| if let Some(s) = m.get_mut(&k) { (s.state, s.at) = (Seen::Done, Instant::now()) }); }
    }
}
impl Drop for Claim {
    fn drop(&mut self) { if let Some(k) = self.0.take() { keys(|m| { m.remove(&k); }); } }
}

enum Begin { Run(Claim), Replay }
fn begin(h: &HeaderMap, scope: &str, body: &[u8]) -> Result<Begin, Reply> {
    let Some(key) = h.get("idempotency-key") else { return Ok(Begin::Run(Claim(None))) };
    let key = key.to_str().ok().filter(|k| !k.is_empty() && k.len() <= MAX_KEY)
        .ok_or_else(|| bad("Idempotency-Key must be 1 to 128 visible characters"))?;
    let id = format!("{scope}\n{key}");
    let body_hash: [u8; 32] = Sha256::digest(body).into();
    keys(|m| {
        m.retain(|_, s| matches!(s.state, Seen::Running) || s.at.elapsed() < KEY_TTL);
        if m.len() >= MAX_KEYS && !m.contains_key(&id) {
            let oldest = m.iter().filter(|(_, s)| matches!(s.state, Seen::Done)).min_by_key(|(_, s)| s.at).map(|(k, _)| k.clone());
            if let Some(k) = oldest { m.remove(&k); }
        }
        match m.get(&id) {
            Some(s) if s.body_hash != body_hash => Err(fail(StatusCode::UNPROCESSABLE_ENTITY, "this Idempotency-Key was used with a different body")),
            Some(Stored { state: Seen::Running, .. }) => Err(fail(StatusCode::CONFLICT, "a request with this Idempotency-Key is still running")),
            Some(_) => Ok(Begin::Replay),
            None if m.len() >= MAX_KEYS => Err(fail(StatusCode::SERVICE_UNAVAILABLE, "too many Idempotency-Keys in use, retry later")),
            None => {
                m.insert(id.clone(), Stored { body_hash, state: Seen::Running, at: Instant::now() });
                Ok(Begin::Run(Claim(Some(id.clone()))))
            }
        }
    })
}

fn replayed(r: Result<Value, Reply>) -> Response {
    let mut res = answer(r);
    res.headers_mut().insert("idempotent-replay", HeaderValue::from_static("true"));
    res
}

fn parse<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Reply> {
    serde_json::from_slice(body).map_err(|e| bad(&format!("invalid body: {e}")))
}

// ------------------------------------------------------------------ strict checks for the nested objects
const FILTER_EXTENSIONS: [&str; 8] = ["preamp", "parametricEq", "stereo", "echo", "reverb", "compressor", "limiter", "preset"];

fn check_filter(name: &str, v: &Value) -> Result<(), String> {
    let (ok, want) = match name {
        "volume" | "preamp" => (v.is_number(), "a number"),
        "equalizer" | "parametricEq" => (v.as_array().is_some_and(|a| a.iter().all(Value::is_object)), "a list of objects"),
        "preset" => {
            let known = |x: &Value| x.as_str().is_some_and(|n| crate::filters::presets().contains(&n));
            (known(v) || v.as_array().is_some_and(|a| a.iter().all(known)), "a known preset name or a list of them")
        }
        "karaoke" | "timescale" | "tremolo" | "vibrato" | "distortion" | "rotation" | "channelMix" | "lowPass"
        | "stereo" | "echo" | "reverb" | "compressor" | "limiter" => (v.is_object(), "an object"),
        _ => return Err(format!("unknown filter \"{name}\"")),
    };
    if ok { Ok(()) } else { Err(format!("filter \"{name}\" must be {want}")) }
}

fn check_filters(f: &Value) -> Result<(), String> {
    for (name, v) in f.as_object().ok_or("filters must be an object")? {
        if name != "pluginFilters" { check_filter(name, v)?; continue; }
        for (name, v) in v.as_object().ok_or("pluginFilters must be an object")? {
            if !FILTER_EXTENSIONS.contains(&name.as_str()) { return Err(format!("unknown plugin filter \"{name}\"")); }
            check_filter(name, v)?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Crossfade { duration_ms: Option<u64>, mode: Option<String> }

fn check_crossfade(v: &Value) -> Result<(), String> {
    let c = Crossfade::deserialize(v).map_err(|e| format!("invalid crossfade: {e}"))?;
    if c.mode.as_deref().is_some_and(|m| !["smart", "fixed", "off"].contains(&m)) { return Err("crossfade mode must be smart, fixed or off".into()); }
    if c.duration_ms.is_some_and(|d| d > 12_000) { return Err("crossfade durationMs must be 0 to 12000".into()); }
    if c.duration_ms.is_none() && c.mode.is_none() { return Err("crossfade needs durationMs or mode".into()); }
    Ok(())
}

// ------------------------------------------------------------------ node and tracks
async fn index() -> Json<Value> {
    Json(json!({"name": "AnyaWave API v.1.3", "api": "v5", "stability": "preview",
        "limits": {"bodyBytes": MAX_BODY, "queueTracks": queue::MAX_QUEUE, "queriesPerAdd": queue::MAX_ADD_IDENTIFIERS, "idempotencyKeySeconds": KEY_TTL.as_secs()},
        "features": ["queueRevision", "idempotencyKey", "relativeSeek", "events", "queueUndo", "queueJump", "queueDedupe", "sleepTimer", "presets", "fairQueue", "queueTimeline", "snapshot", "websocket", "pluginStatus"]}))
}

async fn node(State(app): State<Arc<App>>) -> Json<Value> { Json(node_json(&app)) }

async fn plugins() -> Json<Value> { Json(json!({"plugins": crate::plugins::status()})) }

fn node_json(app: &App) -> Value {
    let s = v4::stats_json(app);
    json!({"uptimeMs": s["uptime"], "players": s["players"], "playingPlayers": s["playingPlayers"],
        "maxPlayers": app.max_players, "memory": s["memory"], "cpu": s["cpu"], "frames": s["anyawave"]["frames"], "hifi": s["hifi"]})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search { query: String }

async fn tracks(q: Result<Query<Search>, axum::extract::rejection::QueryRejection>) -> Response {
    let Ok(Query(q)) = q else { return bad("send ?query=<link or search>").into_response() };
    if q.query.trim().is_empty() || q.query.len() > MAX_QUERY { return bad("query must be 1 to 2048 bytes").into_response(); }
    let r = crate::loader::load(q.query).await;
    let data = &r["data"];
    let out = match r["loadType"].as_str() {
        Some("track") => json!({"type": "track", "tracks": [data]}),
        Some("search") => json!({"type": "search", "tracks": data}),
        Some("playlist") => json!({"type": "playlist", "playlist": data["info"], "tracks": data["tracks"]}),
        Some("error") => return fail(StatusCode::BAD_GATEWAY, data["message"].as_str().unwrap_or("loading failed")).into_response(),
        _ => json!({"type": "empty", "tracks": []}),
    };
    Json(out).into_response()
}

// ------------------------------------------------------------------ players
type Ids = Path<(String, String)>;

async fn players(State(app): State<Arc<App>>, Path(sid): Path<String>) -> Response {
    let Some(sess) = get_session(&app, &sid) else { return fail(StatusCode::NOT_FOUND, "session not found").into_response() };
    let ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
    Json(json!({"players": ps.values().map(player_view).collect::<Vec<_>>()})).into_response()
}

async fn player(State(app): State<Arc<App>>, Path((sid, gid)): Ids) -> Response { answer(read(&app, &sid, &gid, player_view)) }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TrackRef { encoded: Option<String>, query: Option<String>, #[serde(rename = "userData")] user_data: Option<Value> }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Voice { token: String, endpoint: String, #[serde(rename = "sessionId")] session_id: String, #[serde(rename = "channelId")] channel_id: String }

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Update {
    voice: Option<Voice>,
    track: Option<TrackRef>,
    position_ms: Option<u64>,
    end_time_ms: Option<u64>,
    paused: Option<bool>,
    volume: Option<u64>,
    filters: Option<Value>,
    crossfade: Option<Value>,
    #[serde(default)]
    no_replace: bool,
}

/// the v4 body that does what this v5 body asks for
fn to_v4(u: Update) -> Result<Value, String> {
    let mut b = serde_json::Map::new();
    if let Some(v) = u.voice {
        if v.channel_id.parse::<u64>().map_or(true, |id| id == 0) { return Err("voice.channelId must be a Discord channel id".into()); }
        b.insert("voice".into(), json!({"token": v.token, "endpoint": v.endpoint, "sessionId": v.session_id, "channelId": v.channel_id}));
    }
    if let Some(t) = u.track {
        let mut o = serde_json::Map::new();
        match (t.encoded, t.query) {
            (Some(_), Some(_)) => return Err("track takes encoded or query, not both".into()),
            (Some(e), None) => { o.insert("encoded".into(), json!(e)); }
            (None, Some(q)) if q.len() <= MAX_QUERY && !q.trim().is_empty() => { o.insert("identifier".into(), json!(q)); }
            (None, Some(_)) => return Err("query must be 1 to 2048 bytes".into()),
            (None, None) if t.user_data.is_none() => return Err("track needs encoded, query or userData".into()),
            (None, None) => {}
        }
        if let Some(d) = t.user_data { o.insert("userData".into(), d); }
        b.insert("track".into(), Value::Object(o));
    }
    if let Some(f) = &u.filters { check_filters(f)?; }
    if let Some(c) = &u.crossfade { check_crossfade(c)?; }
    for (k, v) in [("position", u.position_ms.map(|v| json!(v))), ("endTime", u.end_time_ms.map(|v| json!(v))),
                   ("paused", u.paused.map(|v| json!(v))), ("volume", u.volume.map(|v| json!(v))),
                   ("filters", u.filters), ("crossfade", u.crossfade)] {
        if let Some(v) = v { b.insert(k.into(), v); }
    }
    Ok(Value::Object(b))
}

async fn update(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, body: axum::body::Bytes) -> Response {
    let u: Update = match parse(&body) { Ok(u) => u, Err(e) => return e.into_response() };
    if u.track.as_ref().map_or(true, |t| t.encoded.is_none() && t.query.is_none()) && (u.position_ms.is_some() || u.end_time_ms.is_some())
        && !read(&app, &sid, &gid, |p| json!(p.track.is_some())).is_ok_and(|v| v == json!(true)) {
        return fail(StatusCode::CONFLICT, "nothing is playing").into_response();
    }
    let mut q = HashMap::new();
    if u.no_replace { q.insert("noReplace".to_string(), "true".to_string()); }
    let b = match to_v4(u) { Ok(b) => b, Err(m) => return bad(&m).into_response() };
    let (status, out) = v4::update_player(State(app.clone()), h, Path((sid.clone(), gid.clone())), Query(q), Json(b)).await;
    if !status.is_success() { return (status, out).into_response(); }
    answer(read(&app, &sid, &gid, player_view))
}

async fn destroy(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids) -> Response {
    if let Err(e) = read(&app, &sid, &gid, |_| Value::Null) { return e.into_response(); }
    v4::delete_player(State(app), h, Path((sid, gid))).await.into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, tag = "type", rename_all = "lowercase")]
enum Action {
    Pause {},
    Resume {},
    Stop {},
    Skip {},
    Previous {},
    Seek { #[serde(rename = "positionMs")] position_ms: Option<u64>, #[serde(rename = "byMs")] by_ms: Option<i64> },
}

/// where a seek lands
fn seek_target(now: u64, position_ms: Option<u64>, by_ms: Option<i64>) -> Result<i64, &'static str> {
    let clamp = |v: u64| v.min(i64::MAX as u64) as i64;
    match (position_ms, by_ms) {
        (Some(p), None) => Ok(clamp(p)),
        (None, Some(d)) => Ok(clamp(now).saturating_add(d).max(0)),
        _ => Err("seek takes exactly one of positionMs and byMs"),
    }
}

fn seek(p: &mut Player, position_ms: Option<u64>, by_ms: Option<i64>) -> Result<(), Reply> {
    let (Some(c), Some(t)) = (&p.ctl, &p.track) else { return Err(fail(StatusCode::CONFLICT, "nothing is playing")) };
    if t["info"]["isStream"] == json!(true) || t["info"]["isSeekable"] == json!(false) {
        return Err(fail(StatusCode::CONFLICT, "this track cannot be seeked"));
    }
    let to = seek_target(c.played_ms.load(Relaxed), position_ms, by_ms).map_err(bad)?;
    c.seek_ms.store(to, Relaxed);
    Ok(())
}

fn set_paused(p: &mut Player, on: bool) {
    p.paused = on;
    if let Some(c) = &p.ctl { c.paused.store(on, Relaxed); }
}

async fn action(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, body: axum::body::Bytes) -> Response {
    let a: Action = match parse(&body) { Ok(a) => a, Err(e) => return e.into_response() };
    if let Err(e) = read(&app, &sid, &gid, |_| Value::Null) { return e.into_response(); }
    let claim = match begin(&h, &format!("action {sid} {gid}"), &body) {
        Ok(Begin::Run(c)) => c,
        Ok(Begin::Replay) => return replayed(read(&app, &sid, &gid, player_view)),
        Err(e) => return e.into_response(),
    };
    let (status, out) = match a {
        Action::Skip {} => queue::action(State(app.clone()), h, Path((sid.clone(), gid.clone(), "skip".into())), None).await,
        Action::Previous {} => queue::action(State(app.clone()), h, Path((sid.clone(), gid.clone(), "previous".into())), None).await,
        other => queue::with_player(&app, &h, &sid, &gid, false, |p, sess: &Arc<Session>| match other {
            Action::Pause {} => { set_paused(p, true); Ok(()) }
            Action::Resume {} => { set_paused(p, false); Ok(()) }
            Action::Stop {} => { queue::disarm(p); stop_track(p, sess, "stopped"); Ok(()) }
            Action::Seek { position_ms, by_ms } => seek(p, position_ms, by_ms),
            Action::Skip {} | Action::Previous {} => Ok(()),
        }),
    };
    if !status.is_success() { return (status, out).into_response(); }
    claim.done();
    answer(read(&app, &sid, &gid, player_view))
}

// ------------------------------------------------------------------ queue
/// run one guarded queue edit and answer with the v5 queue
fn edit(app: &Arc<App>, h: &HeaderMap, sid: &str, gid: &str, create: bool,
        f: impl FnOnce(&mut Player, &Arc<Session>) -> Result<(), Reply>) -> Response {
    let (status, out) = queue::with_player(app, h, sid, gid, create, |p, sess| { check_revision(h, p)?; extras::remember(p, |p| f(p, sess)) });
    if !status.is_success() { return (status, out).into_response(); }
    answer(read(app, sid, gid, queue_view))
}

async fn queue_get(State(app): State<Arc<App>>, Path((sid, gid)): Ids) -> Response { answer(read(&app, &sid, &gid, queue_view)) }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Repeat { repeat: String }

async fn queue_patch(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, body: axum::body::Bytes) -> Response {
    let r: Repeat = match parse(&body) { Ok(r) => r, Err(e) => return e.into_response() };
    let Some(mode) = queue::Repeat::parse(&r.repeat) else { return bad("repeat must be off, track or queue").into_response() };
    edit(&app, &h, &sid, &gid, false, |p, _| { p.queue.repeat = mode; Ok(()) })
}

async fn queue_clear(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids) -> Response {
    edit(&app, &h, &sid, &gid, false, |p, _| { p.queue.items.clear(); Ok(()) })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add { #[serde(default)] tracks: Vec<TrackRef>, position: Option<u64> }

/// the tracks one entry stands for (a search: its first hit; a playlist: all of it)
async fn resolve(t: TrackRef) -> Result<Vec<Value>, &'static str> {
    let data = t.user_data.unwrap_or_else(|| json!({}));
    match (t.encoded, t.query) {
        (Some(e), None) => Ok(vec![crate::make_track(crate::codec::decode(&e).ok_or("invalid encoded track")?, data)]),
        (None, Some(q)) if q.len() <= MAX_QUERY && !q.trim().is_empty() => {
            let r = crate::loader::load(q).await;
            let list: Vec<Value> = match r["loadType"].as_str() {
                Some("track") => vec![r["data"].clone()],
                Some("search") => r["data"].get(0).cloned().into_iter().collect(),
                Some("playlist") => r["data"]["tracks"].as_array().cloned().unwrap_or_default(),
                _ => Vec::new(),
            };
            Ok(list.into_iter().map(|mut t| { t["userData"] = data.clone(); t }).collect())
        }
        _ => Err("each track takes exactly one of encoded and query (1 to 2048 bytes)"),
    }
}

async fn queue_add(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, body: axum::body::Bytes) -> Response {
    let a: Add = match parse(&body) { Ok(a) => a, Err(e) => return e.into_response() };
    if a.tracks.is_empty() || a.tracks.len() > queue::MAX_QUEUE { return bad("tracks must hold 1 to 1000 entries").into_response(); }
    if a.tracks.iter().filter(|t| t.query.is_some()).count() > queue::MAX_ADD_IDENTIFIERS {
        return bad("at most 50 queries per request").into_response();
    }
    if get_session(&app, &sid).is_none() { return fail(StatusCode::NOT_FOUND, "session not found").into_response(); }
    let claim = match begin(&h, &format!("add {sid} {gid}"), &body) {
        Ok(Begin::Run(c)) => c,
        Ok(Begin::Replay) => return replayed(read(&app, &sid, &gid, queue_view)),
        Err(e) => return e.into_response(),
    };
    // looked up a few at a time, kept in the order given, all before the player lock
    use futures_util::StreamExt;
    let mut lookups = futures_util::stream::iter(a.tracks.into_iter().map(resolve)).buffered(LOOKUPS);
    let mut found = Vec::new();
    while let Some(r) = lookups.next().await {
        match r {
            Ok(list) if list.is_empty() => return bad(&format!("nothing playable for track {}", found.len())).into_response(),
            Ok(list) => found.extend(list),
            Err(m) => return bad(m).into_response(),
        }
        if found.len() > queue::MAX_QUEUE { return bad("queue is full (1000)").into_response(); }
    }
    let res = edit(&app, &h, &sid, &gid, true, |p, sess| queue::insert(p, sess, found, a.position));
    if res.status().is_success() { claim.done(); }
    res
}

async fn queue_remove(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid, index)): Path<(String, String, String)>) -> Response {
    let Ok(i) = index.parse::<usize>() else { return bad("index must be a number").into_response() };
    edit(&app, &h, &sid, &gid, false, |p, _| p.queue.items.remove(i).map(|_| ()).ok_or_else(|| fail(StatusCode::NOT_FOUND, "no track at that index")))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Move { from: usize, to: usize }

async fn queue_move(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, body: axum::body::Bytes) -> Response {
    let m: Move = match parse(&body) { Ok(m) => m, Err(e) => return e.into_response() };
    edit(&app, &h, &sid, &gid, false, |p, _| {
        let n = p.queue.items.len();
        if m.from >= n || m.to >= n { return Err(bad("from and to must be indexes inside the queue")); }
        if let Some(t) = p.queue.items.remove(m.from) { p.queue.items.insert(m.to, t); }
        Ok(())
    })
}

async fn queue_shuffle(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids) -> Response {
    edit(&app, &h, &sid, &gid, false, |p, _| { p.queue.shuffle(); Ok(()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_follows_order_and_repeat() {
        let t = [json!({"encoded":"a"}), json!({"encoded":"b"})];
        let r = revision(t.iter(), "off");
        assert_eq!(r, revision(t.iter(), "off"));
        assert_ne!(r, revision(t.iter().rev(), "off"));
        assert_ne!(r, revision(t.iter(), "queue"));
        assert_ne!(r, revision(t[..1].iter(), "off"));
        let same = [json!({"encoded":"a","userData":{"n":1}}), json!({"encoded":"a","userData":{"n":2}})];
        assert_ne!(revision(same.iter(), "off"), revision(same.iter().rev(), "off"));
    }

    #[test]
    fn unknown_fields_are_refused() {
        assert!(parse::<Update>(br#"{"volume":10}"#).is_ok());
        assert!(parse::<Update>(br#"{"volum":10}"#).is_err());
        assert!(parse::<Action>(br#"{"type":"pause"}"#).is_ok());
        assert!(parse::<Action>(br#"{"type":"pause","x":1}"#).is_err());
        assert!(parse::<Action>(br#"{"type":"seek","byMs":-5000}"#).is_ok());
    }

    #[test]
    fn seek_targets() {
        assert_eq!(seek_target(10_000, Some(3), None), Ok(3));
        assert_eq!(seek_target(10_000, None, Some(-30_000)), Ok(0));
        assert_eq!(seek_target(10_000, None, Some(i64::MAX)), Ok(i64::MAX));
        assert!(seek_target(0, None, None).is_err());
        assert!(seek_target(0, Some(1), Some(1)).is_err());
    }

    #[test]
    fn a_key_runs_once_and_is_freed_after_a_failure() {
        let mut h = HeaderMap::new();
        h.insert("idempotency-key", HeaderValue::from_static("k1"));
        let Ok(Begin::Run(first)) = begin(&h, "t", b"x") else { panic!("first use must run") };
        assert!(matches!(begin(&h, "t", b"x"), Err((StatusCode::CONFLICT, _))));
        drop(first); // failed
        let Ok(Begin::Run(second)) = begin(&h, "t", b"x") else { panic!("retry after a failure must run") };
        second.done();
        assert!(matches!(begin(&h, "t", b"x"), Ok(Begin::Replay)));
        assert!(matches!(begin(&h, "t", b"y"), Err((StatusCode::UNPROCESSABLE_ENTITY, _))));
    }

    #[test]
    fn nested_objects_are_strict() {
        assert!(check_filters(&json!({"volume":0.5,"timescale":{"speed":1.2},"pluginFilters":{"preset":"anya"}})).is_ok());
        assert!(check_filters(&json!({"preset":["anya","bassboost"]})).is_ok());
        for bad in [json!({"timescal":{}}), json!({"volume":"1"}), json!({"preset":"nope"}), json!({"pluginFilters":{"volume":1}}), json!({"equalizer":[1]})] {
            assert!(check_filters(&bad).is_err(), "{bad}");
        }
        assert!(check_crossfade(&json!({"durationMs":6000,"mode":"smart"})).is_ok());
        for bad in [json!({}), json!({"duration":1}), json!({"mode":"x"}), json!({"durationMs":99999})] {
            assert!(check_crossfade(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn every_advertised_filter_is_accepted() {
        let s = crate::filters::schema();
        for name in s["standard"].as_object().unwrap().keys().chain(s["extensions"].as_object().unwrap().keys()) {
            if name == "note" { continue; }
            assert!(!check_filter(name, &json!(null)).unwrap_err().starts_with("unknown"), "{name}");
        }
    }
}
