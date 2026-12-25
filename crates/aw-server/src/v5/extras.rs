//! v5 features that v4 has no counterpart for: live events, queue undo / jump / dedupe, sleep timer, presets.
use super::*;
use axum::response::sse::{Event, KeepAlive, Sse};
use std::{collections::HashSet, convert::Infallible, sync::atomic::AtomicU64};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MAX_UNDO: usize = 5;
const MAX_STREAMS: usize = 64;
const MIN_SLEEP_MS: u64 = 1_000;
const MAX_SLEEP_MS: u64 = 24 * 3600 * 1000;
const TICK: Duration = Duration::from_millis(500);
const MAX_SNAPSHOT: usize = 2 * 1024 * 1024;

pub(super) fn routes(p: &str) -> Router<Arc<App>> {
    Router::new()
        .route("/v5/presets", get(presets))
        .route(&format!("{p}/events"), get(events))
        .route(&format!("{p}/sleep"), get(sleep_get).put(sleep_set).delete(sleep_cancel))
        .route(&format!("{p}/queue/undo"), post(undo))
        .route(&format!("{p}/queue/jump"), post(jump))
        .route(&format!("{p}/queue/dedupe"), post(dedupe))
        .route(&format!("{p}/queue/fair"), post(fair))
        .route(&format!("{p}/queue/timeline"), get(timeline))
        .route(&format!("{p}/snapshot"), get(snapshot_get).put(snapshot_put).layer(DefaultBodyLimit::max(MAX_SNAPSHOT)))
}

async fn presets() -> Json<Value> {
    let list: Vec<Value> = crate::filters::presets().iter()
        .map(|n| crate::filters::describe(n)).collect();
    Json(json!({"presets": list}))
}

// ------------------------------------------------------------------ undo
fn fingerprint(p: &Player) -> String { revision(p.queue.items.iter(), "") }

/// run a queue edit and keep what was there before, if the edit changed anything
pub(super) fn remember(p: &mut Player, f: impl FnOnce(&mut Player) -> Result<(), Reply>) -> Result<(), Reply> {
    let before = p.queue.items.clone();
    f(p)?;
    if p.queue.items != before {
        let after = fingerprint(p);
        p.queue.undo.push((before, after));
        if p.queue.undo.len() > MAX_UNDO { p.queue.undo.remove(0); }
    }
    Ok(())
}

/// only while the queue is still what that edit left: never brings back a track that has played since
fn restore(p: &mut Player) -> Result<(), Reply> {
    let now = fingerprint(p);
    match p.queue.undo.pop() {
        Some((before, after)) if after == now => { p.queue.items = before; Ok(()) }
        Some(_) => { p.queue.undo.clear(); Err(fail(StatusCode::CONFLICT, "the queue moved on since that edit")) }
        None => Err(fail(StatusCode::CONFLICT, "nothing to undo")),
    }
}

/// like `edit`, but not itself recorded for undo
async fn undo(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids) -> Response {
    let (status, out) = queue::with_player(&app, &h, &sid, &gid, false, |p, _| { check_revision(&h, p)?; restore(p) });
    if !status.is_success() { return (status, out).into_response(); }
    answer(read(&app, &sid, &gid, queue_view))
}

// ------------------------------------------------------------------ jump / dedupe
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Jump { index: usize }

async fn jump(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, body: axum::body::Bytes) -> Response {
    let j: Jump = match parse(&body) { Ok(j) => j, Err(e) => return e.into_response() };
    let (status, out) = queue::with_player(&app, &h, &sid, &gid, false, |p, sess| { check_revision(&h, p)?; queue::jump(p, sess, j.index) });
    if !status.is_success() { return (status, out).into_response(); }
    answer(read(&app, &sid, &gid, player_view))
}

/// what makes two entries the same song: where it comes from and its id there
fn song(t: &Value) -> Option<(String, String)> {
    let i = &t["info"];
    Some((i["sourceName"].as_str()?.to_string(), i["identifier"].as_str()?.to_string()))
}

fn drop_repeats(current: Option<&Value>, items: &mut std::collections::VecDeque<Value>) {
    let mut seen: HashSet<(String, String)> = current.and_then(song).into_iter().collect();
    items.retain(|t| song(t).map_or(true, |k| seen.insert(k)));
}

async fn dedupe(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids) -> Response {
    edit(&app, &h, &sid, &gid, false, |p, _| { drop_repeats(p.track.as_ref(), &mut p.queue.items); Ok(()) })
}

// ------------------------------------------------------------------ fair order
/// one song per requester in turn, each requester's own songs staying in order; whoever is playing now goes last
fn take_turns(by: &str, current: Option<&Value>, items: &mut std::collections::VecDeque<Value>) {
    let who = |t: &Value| t["userData"][by].to_string();
    let mut groups: Vec<(String, std::collections::VecDeque<Value>)> = Vec::new();
    for t in items.drain(..) {
        let k = who(&t);
        match groups.iter_mut().find(|g| g.0 == k) { Some(g) => g.1.push_back(t), None => groups.push((k, [t].into_iter().collect())) }
    }
    if let Some(now) = current.map(who) { groups.sort_by_key(|g| g.0 == now); }
    while groups.iter().any(|g| !g.1.is_empty()) {
        items.extend(groups.iter_mut().filter_map(|g| g.1.pop_front()));
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fair { by: String }

async fn fair(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, body: axum::body::Bytes) -> Response {
    let f: Fair = match parse(&body) { Ok(f) => f, Err(e) => return e.into_response() };
    if f.by.is_empty() || f.by.len() > 64 { return bad("by must name a userData field (1 to 64 bytes)").into_response(); }
    edit(&app, &h, &sid, &gid, false, |p, _| { take_turns(&f.by, p.track.as_ref(), &mut p.queue.items); Ok(()) })
}

// ------------------------------------------------------------------ timeline
/// how long a track still has to run; None for live streams and unknown lengths
fn length(t: &Value) -> Option<u64> {
    if t["info"]["isStream"] == json!(true) { return None; }
    t["info"]["length"].as_u64().filter(|l| *l > 0)
}

/// when each queued track starts, counted from now, and when the queue ends; unknown after a stream
fn starts(mut at: Option<u64>, tracks: &[Value]) -> (Vec<Option<u64>>, Option<u64>) {
    let list = tracks.iter().map(|t| { let here = at; at = at.zip(length(t)).map(|(a, l)| a.saturating_add(l)); here }).collect();
    (list, at)
}

async fn timeline(State(app): State<Arc<App>>, Path((sid, gid)): Ids) -> Response {
    answer(read(&app, &sid, &gid, |p| {
        let played = p.ctl.as_ref().map(|c| c.played_ms.load(Relaxed)).unwrap_or(0);
        let left = match &p.track {
            None => Some(0),
            Some(_) if p.queue.repeat == queue::Repeat::Track => None,
            Some(t) => length(t).map(|l| l.saturating_sub(played)),
        };
        let v = queue_view(p);
        let (list, end) = starts(left, v["tracks"].as_array().map_or(&[][..], Vec::as_slice));
        let items: Vec<Value> = list.into_iter().enumerate().map(|(i, s)| json!({"index": i, "startsInMs": s})).collect();
        json!({"items": items, "endsInMs": end, "revision": v["revision"]})
    }))
}

// ------------------------------------------------------------------ snapshot
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Entry { encoded: String, #[serde(default)] user_data: Value }

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Snapshot {
    version: u32,
    current: Option<Entry>,
    position_ms: u64,
    queue: Vec<Entry>,
    repeat: String,
    volume: u64,
    paused: bool,
    filters: Value,
    crossfade: Value,
}

async fn snapshot_get(State(app): State<Arc<App>>, Path((sid, gid)): Ids) -> Response {
    answer(read(&app, &sid, &gid, |p| {
        let entry = |t: &Value| json!({"encoded": t["encoded"], "userData": t["userData"]});
        let v = player_view(p);
        json!({"version": 1, "current": p.track.as_ref().map(entry), "positionMs": v["positionMs"],
            // in the middle of a fade the next track has left the queue but is not the current one yet
            "queue": queue::leaving(p).into_iter().chain(v["queue"]["tracks"].as_array().into_iter().flatten()).map(entry).collect::<Vec<_>>(),
            "repeat": v["queue"]["repeat"], "volume": p.volume, "paused": p.paused, "filters": p.filters, "crossfade": v["crossfade"]})
    }))
}

fn track_of(e: Entry) -> Result<Value, &'static str> {
    let info = crate::codec::decode(&e.encoded).ok_or("invalid encoded track")?;
    Ok(crate::make_track(info, if e.user_data.is_null() { json!({}) } else { e.user_data }))
}

/// replace the whole player with a snapshot (also creates it); everything is checked before anything changes
async fn snapshot_put(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, body: axum::body::Bytes) -> Response {
    let s: Snapshot = match parse(&body) { Ok(s) => s, Err(e) => return e.into_response() };
    if s.version != 1 { return bad("unknown snapshot version").into_response(); }
    if s.queue.len() > queue::MAX_QUEUE { return bad("queue is full (1000)").into_response(); }
    if s.volume > 1000 { return bad("volume must be 0 to 1000").into_response(); }
    if let Err(m) = check_filters(&s.filters).and_then(|()| check_crossfade(&s.crossfade)) { return bad(&m).into_response(); }
    let Some(repeat) = queue::Repeat::parse(&s.repeat) else { return bad("repeat must be off, track or queue").into_response() };
    let current = match s.current.map(track_of).transpose() { Ok(c) => c, Err(m) => return bad(m).into_response() };
    let items = match s.queue.into_iter().map(track_of).collect::<Result<std::collections::VecDeque<_>, _>>() {
        Ok(i) => i,
        Err(m) => return bad(m).into_response(),
    };
    // the old queue goes first, so nothing from it can follow the restored track
    let (status, out) = queue::with_player(&app, &h, &sid, &gid, true, |p, _| { p.queue = Default::default(); Ok(()) });
    if !status.is_success() { return (status, out).into_response(); }
    let track = match &current {
        Some(t) => json!({"encoded": t["encoded"], "userData": t["userData"]}),
        None => json!({"encoded": null}),
    };
    let update = json!({"track": track, "position": s.position_ms, "paused": s.paused, "volume": s.volume,
        "filters": s.filters, "crossfade": s.crossfade});
    let (status, out) = v4::update_player(State(app.clone()), h.clone(), Path((sid.clone(), gid.clone())), Query(HashMap::new()), Json(update)).await;
    if !status.is_success() { return (status, out).into_response(); }
    let (status, out) = queue::with_player(&app, &h, &sid, &gid, false, |p, _| { (p.queue.items, p.queue.repeat) = (items, repeat); Ok(()) });
    if !status.is_success() { return (status, out).into_response(); }
    answer(read(&app, &sid, &gid, player_view))
}

// ------------------------------------------------------------------ sleep timer
#[derive(Clone, Copy)]
pub struct Sleep { id: u64, at: Instant, stop: bool }

pub(super) fn sleep_view(p: &Player) -> Value {
    match p.sleep {
        Some(s) => json!({"remainingMs": s.at.saturating_duration_since(Instant::now()).as_millis() as u64,
                          "action": if s.stop { "stop" } else { "pause" }}),
        None => Value::Null,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SleepBody { after_ms: u64, action: Option<String> }

fn check_sleep(b: &SleepBody) -> Result<bool, &'static str> {
    if !(MIN_SLEEP_MS..=MAX_SLEEP_MS).contains(&b.after_ms) { return Err("afterMs must be 1000 to 86400000"); }
    match b.action.as_deref() {
        None | Some("pause") => Ok(false),
        Some("stop") => Ok(true),
        _ => Err("action must be pause or stop"),
    }
}

async fn sleep_get(State(app): State<Arc<App>>, Path((sid, gid)): Ids) -> Response {
    answer(read(&app, &sid, &gid, |p| json!({"sleep": sleep_view(p)})))
}

async fn sleep_set(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, body: axum::body::Bytes) -> Response {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let b: SleepBody = match parse(&body) { Ok(b) => b, Err(e) => return e.into_response() };
    let stop = match check_sleep(&b) { Ok(s) => s, Err(m) => return bad(m).into_response() };
    let timer = Sleep { id: NEXT.fetch_add(1, Relaxed), at: Instant::now() + Duration::from_millis(b.after_ms), stop };
    let (status, out) = queue::with_player(&app, &h, &sid, &gid, false, |p, _| { p.sleep = Some(timer); Ok(()) });
    if !status.is_success() { return (status, out).into_response(); }
    let (app2, sid2, gid2) = (app.clone(), sid.clone(), gid.clone());
    tokio::spawn(async move {
        // woken now and then, so a replaced or cancelled timer does not linger for hours
        loop {
            tokio::time::sleep(timer.at.saturating_duration_since(Instant::now()).min(Duration::from_secs(5))).await;
            let Some(sess) = get_session(&app2, &sid2) else { return };
            let mut ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
            let Some(p) = ps.get_mut(&gid2) else { return };
            if p.sleep.map(|s| s.id) != Some(timer.id) { return; }
            if Instant::now() < timer.at { continue; }
            p.sleep = None;
            if timer.stop { queue::disarm(p); stop_track(p, &sess, "stopped"); } else { set_paused(p, true); }
            return;
        }
    });
    answer(read(&app, &sid, &gid, |p| json!({"sleep": sleep_view(p)})))
}

async fn sleep_cancel(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids) -> Response {
    let (status, out) = queue::with_player(&app, &h, &sid, &gid, false, |p, _| { p.sleep = None; Ok(()) });
    if !status.is_success() { return (status, out).into_response(); }
    StatusCode::NO_CONTENT.into_response()
}

// ------------------------------------------------------------------ events (server-sent)
/// the view without the values that change all the time, to tell whether anything happened
pub(super) fn steady(mut v: Value) -> Value {
    v["positionMs"] = Value::Null;
    v["voice"]["pingMs"] = Value::Null;
    if let Some(s) = v["sleep"].as_object_mut() { s.remove("remainingMs"); }
    v
}

struct Watch { app: Arc<App>, sid: String, gid: String, last: Value, sent: Instant, _slot: OwnedSemaphorePermit }

async fn events(State(app): State<Arc<App>>, Path((sid, gid)): Ids) -> Response {
    static SLOTS: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
    if let Err(e) = read(&app, &sid, &gid, |_| Value::Null) { return e.into_response(); }
    let Ok(slot) = SLOTS.get_or_init(|| Arc::new(Semaphore::new(MAX_STREAMS))).clone().try_acquire_owned() else {
        return fail(StatusCode::TOO_MANY_REQUESTS, "too many event streams").into_response();
    };
    let watch = Watch { app, sid, gid, last: Value::Null, sent: Instant::now(), _slot: slot };
    let stream = futures_util::stream::unfold(watch, |mut w| async move {
        loop {
            if !w.last.is_null() { tokio::time::sleep(TICK).await; }
            // the player is gone: end the stream
            let view = read(&w.app, &w.sid, &w.gid, player_view).ok()?;
            let now = steady(view.clone());
            // on every change, and every 10 s while playing so the position stays fresh
            if now != w.last || (view["status"] == "playing" && w.sent.elapsed() >= Duration::from_secs(10)) {
                (w.last, w.sent) = (now, Instant::now());
                let ev = Event::default().event("player").data(view.to_string());
                return Some((Ok::<_, Infallible>(ev), w));
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeats_of_a_song_are_dropped() {
        let t = |id: &str| json!({"info": {"sourceName": "youtube", "identifier": id}});
        let mut q = [t("a"), t("b"), t("a"), t("b"), t("c")].into_iter().collect();
        drop_repeats(Some(&t("c")), &mut q);
        assert_eq!(q, [t("a"), t("b")]);
    }

    #[test]
    fn requesters_take_turns() {
        let t = |u: &str, n: u8| json!({"userData": {"by": u}, "n": n});
        let mut q = [t("a", 1), t("a", 2), t("a", 3), t("b", 4), t("c", 5)].into_iter().collect();
        take_turns("by", Some(&t("a", 0)), &mut q);
        assert_eq!(q, [t("b", 4), t("c", 5), t("a", 1), t("a", 2), t("a", 3)]);
    }

    #[test]
    fn start_times_stop_being_known_after_a_stream() {
        let t = |l: u64, live: bool| json!({"info": {"length": l, "isStream": live}});
        let (list, end) = starts(Some(5), &[t(10, false), t(0, true), t(10, false)]);
        assert_eq!(list, [Some(5), Some(15), None]);
        assert_eq!(end, None);
        assert_eq!(starts(Some(0), &[t(7, false)]).1, Some(7));
    }

    #[test]
    fn sleep_bodies_are_checked() {
        let b = |s: &str| parse::<SleepBody>(s.as_bytes()).ok().and_then(|b| check_sleep(&b).ok());
        assert_eq!(b(r#"{"afterMs":60000}"#), Some(false));
        assert_eq!(b(r#"{"afterMs":60000,"action":"stop"}"#), Some(true));
        assert_eq!(b(r#"{"afterMs":5}"#), None);
        assert_eq!(b(r#"{"afterMs":60000,"action":"x"}"#), None);
        assert_eq!(b(r#"{"after":60000}"#), None);
    }

    #[test]
    fn a_position_change_alone_is_not_an_event() {
        let a = json!({"positionMs": 1, "voice": {"pingMs": 2}, "sleep": null});
        let b = json!({"positionMs": 9, "voice": {"pingMs": 7}, "sleep": null});
        assert_eq!(steady(a), steady(b));
    }
}
