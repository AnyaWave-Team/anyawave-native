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

pub(super) fn routes(p: &str) -> Router<Arc<App>> {
    Router::new()
        .route("/v5/presets", get(presets))
        .route(&format!("{p}/events"), get(events))
        .route(&format!("{p}/sleep"), get(sleep_get).put(sleep_set).delete(sleep_cancel))
        .route(&format!("{p}/queue/undo"), post(undo))
        .route(&format!("{p}/queue/jump"), post(jump))
        .route(&format!("{p}/queue/dedupe"), post(dedupe))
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
fn steady(mut v: Value) -> Value {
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
