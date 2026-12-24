//! Server-side queue (AnyaWave extra; Lavalink leaves this to the bot).
//!
//!   GET    .../players/{gid}/queue             {tracks, history, repeat}
//!   POST   .../players/{gid}/queue             {"identifiers":[..]} or {"tracks":[{"encoded","userData"}]}, optional "position"
//!   PATCH  .../players/{gid}/queue             {"repeat":"off"|"track"|"queue"}
//!   DELETE .../players/{gid}/queue[/{index}]
//!   POST   .../players/{gid}/queue/{shuffle|move|skip|previous}      move = {"from":0,"to":3}
//!
//! The head of the queue is handed to the producer early, so tracks follow each other gapless (or crossfaded).
use crate::{authed, emit, get_session, make_track, new_player, start_track, stop_track, unauthorized, xfade, App, Player, Session};
use axum::{extract::{Path, State}, http::{HeaderMap, StatusCode}, Json};
use serde_json::{json, Value};
use std::{collections::VecDeque, sync::Arc};

pub const MAX_QUEUE: usize = 1000;
const MAX_HISTORY: usize = 50;
pub const MAX_ADD_IDENTIFIERS: usize = 50;

#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub enum Repeat { #[default] Off, Track, Queue }
impl Repeat {
    pub fn name(self) -> &'static str { match self { Repeat::Off => "off", Repeat::Track => "track", Repeat::Queue => "queue" } }
    pub fn parse(s: &str) -> Option<Self> { match s { "off" => Some(Repeat::Off), "track" => Some(Repeat::Track), "queue" => Some(Repeat::Queue), _ => None } }
}

/// where the track prepared in the producer came from
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum From_ { Items, Repeat }

#[derive(Default)]
pub struct Queue {
    pub items: VecDeque<Value>,
    pub history: VecDeque<Value>,
    pub repeat: Repeat,
    pub armed: Option<From_>,
    /// v5 undo: (the queue before an edit, fingerprint of the queue that edit left behind)
    pub undo: Vec<(VecDeque<Value>, String)>,
}

impl Queue {
    /// what should follow `current`
    pub fn take_next(&mut self, current: Option<&Value>) -> Option<(Value, From_)> {
        if self.repeat == Repeat::Track { if let Some(c) = current { return Some((c.clone(), From_::Repeat)); } }
        if let Some(t) = self.items.pop_front() { return Some((t, From_::Items)); }
        match (self.repeat, current) { (Repeat::Queue, Some(c)) => Some((c.clone(), From_::Repeat)), _ => None }
    }
    pub fn remember(&mut self, t: Value) {
        self.history.push_back(t);
        if self.history.len() > MAX_HISTORY { self.history.pop_front(); }
    }
    /// `old` finished or was skipped and `next_from` replaced it
    pub fn retire(&mut self, old: Value, next_from: Option<From_>) {
        if self.repeat == Repeat::Queue && next_from != Some(From_::Repeat) { self.items.push_back(old.clone()); }
        self.remember(old);
    }
    pub fn shuffle(&mut self) {
        let v = self.items.make_contiguous();
        for i in (1..v.len()).rev() {
            let mut b = [0u8; 8];
            if getrandom::getrandom(&mut b).is_err() { return; }
            v.swap(i, (u64::from_le_bytes(b) % (i as u64 + 1)) as usize);
        }
    }
}

/// take back the prepared track (before anything that changes what comes next)
pub fn disarm(p: &mut Player) {
    let Some(from) = p.queue.armed.take() else { return };
    if let Some(c) = &p.ctl { c.set_next(None); }
    if let Some(t) = p.next_track.take() { if from == From_::Items { p.queue.items.push_front(t); } }
}

/// prepare the following track in the producer; does nothing if the client set its own `nextTrack`
pub fn arm(p: &mut Player, sess: &Session) {
    if p.ctl.is_none() || p.next_track.is_some() || p.next_manual { return; }
    let current = p.track.clone();
    while let Some((t, from)) = p.queue.take_next(current.as_ref()) {
        xfade::queue_next(p, sess, &json!({"encoded": t["encoded"], "userData": t["userData"]}));
        if p.next_track.is_some() { p.queue.armed = Some(from); return; }
        if from == From_::Repeat { return; }   // unplayable: dropped, try the one after it
    }
}

/// Run a queue edit without disturbing the producer unless the following track really changes:
/// re-sending the same track in the middle of a crossfade would play it twice.
pub fn edit<T>(p: &mut Player, sess: &Session, f: impl FnOnce(&mut Player) -> T) -> T {
    let ctl = p.ctl.clone();
    let mut held = None;
    if let Some(from) = p.queue.armed.take() {
        if let Some(t) = p.next_track.take() {
            if from == From_::Items { p.queue.items.push_front(t.clone()); }
            held = Some((t, from, p.track.clone()));
        }
    }
    let out = f(p);
    if let Some((t, from, playing)) = held {
        let same_ctl = matches!((&ctl, &p.ctl), (Some(a), Some(b)) if Arc::ptr_eq(a, b));
        if same_ctl && p.next_track.is_none() {
            let q = &mut p.queue;
            let keep = p.track == playing && match from {
                From_::Items => q.repeat != Repeat::Track && q.items.front() == Some(&t),
                From_::Repeat => q.repeat == Repeat::Track || (q.repeat == Repeat::Queue && q.items.is_empty()),
            };
            if keep {
                if from == From_::Items { q.items.pop_front(); }
                (p.next_track, q.armed) = (Some(t), Some(from));
            } else if let Some(c) = &p.ctl { c.set_next(None); }
        }
    }
    arm(p, sess);
    out
}

fn play_now(p: &mut Player, sess: &Arc<Session>, t: Value) {
    let url = crate::plugins::play_url_of_track(&t);
    start_track(p, sess, url, t, 0);
}

/// the current track ran out without a hand-off (nothing was prepared, or it failed)
pub fn advance(p: &mut Player, sess: &Arc<Session>, old: Value, failed: bool) {
    disarm(p);
    p.next_track = None;
    // never repeat a broken track
    let next = p.queue.take_next(if failed { None } else { Some(&old) });
    if failed { p.queue.remember(old); } else { p.queue.retire(old, next.as_ref().map(|n| n.1)); }
    match next {
        Some((t, _)) => { play_now(p, sess, t); arm(p, sess); }
        None => emit(sess, json!({"op":"event","type":"QueueEndEvent","guildId":p.gid.to_string()})),
    }
}

/// leave the current track for the head of the queue
fn skip(p: &mut Player, sess: &Arc<Session>) -> Result<(), Reply> {
    let Some(cur) = p.track.clone() else { return Err(fail(StatusCode::CONFLICT, "nothing is playing")) };
    // skip leaves a repeated track behind
    let next = p.queue.items.pop_front();
    match next {
        Some(t) => {
            if xfade::try_crossfade(p, &t, 0) { p.queue.armed = Some(From_::Items); }   // bookkeeping happens at the hand-off
            else { if p.queue.repeat == Repeat::Queue { p.queue.items.push_back(cur); } play_now(p, sess, t); }
        }
        None if p.queue.repeat == Repeat::Queue => play_now(p, sess, cur),
        None => stop_track(p, sess, "stopped"),
    }
    Ok(())
}

/// play the queued track at `index` now; the ones before it are dropped (kept, at the back, with repeat=queue)
pub fn jump(p: &mut Player, sess: &Arc<Session>, index: usize) -> Result<(), Reply> {
    if index >= p.queue.items.len() { return Err(fail(StatusCode::NOT_FOUND, "no track at that index")); }
    if p.track.is_none() { return Err(fail(StatusCode::CONFLICT, "nothing is playing")); }
    pass_over(&mut p.queue, index);
    skip(p, sess)
}

fn pass_over(q: &mut Queue, n: usize) {
    let passed: Vec<Value> = q.items.drain(..n).collect();
    if q.repeat == Repeat::Queue { q.items.extend(passed); }
}

pub fn view(q: &Queue, next: Option<&Value>) -> Value {
    // the prepared track is still "queued" from the caller's point of view
    let head = next.filter(|_| q.armed == Some(From_::Items));
    let tracks: Vec<&Value> = head.into_iter().chain(q.items.iter()).collect();
    json!({"tracks": tracks, "history": q.history, "repeat": q.repeat.name()})
}

type Reply = (StatusCode, Json<Value>);
fn fail(code: StatusCode, m: &str) -> Reply { (code, Json(json!({"error": m}))) }

/// lock the player, run `f` with the queue disarmed, re-arm, answer with the queue
pub fn with_player(app: &App, h: &HeaderMap, sid: &str, gid: &str, create: bool,
               f: impl FnOnce(&mut Player, &Arc<Session>) -> Result<(), Reply>) -> Reply {
    if !authed(app, h) { return unauthorized(); }
    let Some(sess) = get_session(app, sid) else { return fail(StatusCode::NOT_FOUND, "session not found") };
    let Ok(n) = gid.parse::<u64>() else { return fail(StatusCode::BAD_REQUEST, "bad guildId") };
    let full = create && app.max_players > 0 && crate::count_players(app) >= app.max_players;
    let mut ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
    if !crate::is_open(app, sid) { return fail(StatusCode::NOT_FOUND, "session not found"); }
    if !ps.contains_key(gid) {
        if !create { return fail(StatusCode::NOT_FOUND, "player not found"); }
        if full { return fail(StatusCode::SERVICE_UNAVAILABLE, "node is full"); }
        ps.insert(gid.to_string(), new_player(&sess, n));
    }
    let Some(p) = ps.get_mut(gid) else { return fail(StatusCode::NOT_FOUND, "player not found") };
    let result = edit(p, &sess, |p| f(p, &sess));
    match result { Ok(()) => (StatusCode::OK, Json(view(&p.queue, p.next_track.as_ref()))), Err(e) => e }
}

type Ids = Path<(String, String)>;

pub async fn get(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids) -> Reply {
    if !authed(&app, &h) { return unauthorized(); }
    let Some(sess) = get_session(&app, &sid) else { return fail(StatusCode::NOT_FOUND, "session not found") };
    let ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
    match ps.get(&gid) { Some(p) => (StatusCode::OK, Json(view(&p.queue, p.next_track.as_ref()))), None => fail(StatusCode::NOT_FOUND, "player not found") }
}

pub async fn add(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, Json(body): Json<Value>) -> Reply {
    if !authed(&app, &h) { return unauthorized(); }
    // before any lookup: those can take seconds
    if get_session(&app, &sid).is_none() { return fail(StatusCode::NOT_FOUND, "session not found"); }
    let mut tracks = Vec::new();
    for t in body["tracks"].as_array().into_iter().flatten() {
        let Some(info) = t["encoded"].as_str().and_then(crate::codec::decode) else { return fail(StatusCode::BAD_REQUEST, "invalid encoded track") };
        tracks.push(make_track(info, t.get("userData").cloned().unwrap_or(json!({}))));
    }
    let ids: Vec<String> = body["identifiers"].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect();
    if ids.len() > MAX_ADD_IDENTIFIERS { return fail(StatusCode::BAD_REQUEST, "at most 50 identifiers per request"); }
    for id in ids {
        let r = crate::loader::load(id.clone()).await;
        match r["loadType"].as_str() {
            Some("track") => tracks.push(r["data"].clone()),
            Some("search") => tracks.extend(r["data"].get(0).cloned()),
            Some("playlist") => tracks.extend(r["data"]["tracks"].as_array().into_iter().flatten().cloned()),
            _ => return fail(StatusCode::BAD_REQUEST, &format!("nothing playable for \"{id}\"")),
        }
    }
    if tracks.is_empty() { return fail(StatusCode::BAD_REQUEST, "send \"tracks\" or \"identifiers\""); }
    let position = body["position"].as_u64();
    with_player(&app, &h, &sid, &gid, true, |p, sess| insert(p, sess, tracks, position))
}

/// add `tracks` at `position` (end of the queue when not given); an idle player starts right away
pub fn insert(p: &mut Player, sess: &Arc<Session>, tracks: Vec<Value>, position: Option<u64>) -> Result<(), Reply> {
    if p.queue.items.len() + tracks.len() > MAX_QUEUE { return Err(fail(StatusCode::BAD_REQUEST, "queue is full (1000)")); }
    let at = position.map_or(p.queue.items.len(), |i| (i as usize).min(p.queue.items.len()));
    for (i, t) in tracks.into_iter().enumerate() { p.queue.items.insert(at + i, t); }
    if p.track.is_none() { if let Some(t) = p.queue.items.pop_front() { play_now(p, sess, t); } }
    Ok(())
}

pub async fn patch(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids, Json(body): Json<Value>) -> Reply {
    if !authed(&app, &h) { return unauthorized(); }
    let Some(mode) = body["repeat"].as_str().and_then(Repeat::parse) else { return fail(StatusCode::BAD_REQUEST, "repeat must be off, track or queue") };
    with_player(&app, &h, &sid, &gid, false, |p, _| { p.queue.repeat = mode; Ok(()) })
}

pub async fn clear(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids) -> Reply {
    with_player(&app, &h, &sid, &gid, false, |p, _| { p.queue.items.clear(); Ok(()) })
}

pub async fn remove(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid, index)): Path<(String, String, usize)>) -> Reply {
    with_player(&app, &h, &sid, &gid, false, |p, _| p.queue.items.remove(index).map(|_| ()).ok_or_else(|| fail(StatusCode::NOT_FOUND, "no track at that index")))
}

pub async fn action(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid, what)): Path<(String, String, String)>, body: Option<Json<Value>>) -> Reply {
    let body = body.map(|b| b.0).unwrap_or(Value::Null);
    with_player(&app, &h, &sid, &gid, false, |p, sess| match what.as_str() {
        "shuffle" => { p.queue.shuffle(); Ok(()) }
        "move" => {
            let n = p.queue.items.len();
            match (body["from"].as_u64(), body["to"].as_u64()) {
                (Some(a), Some(b)) if (a as usize) < n && (b as usize) < n => {
                    if let Some(t) = p.queue.items.remove(a as usize) { p.queue.items.insert(b as usize, t); }
                    Ok(())
                }
                _ => Err(fail(StatusCode::BAD_REQUEST, "from and to must be indexes inside the queue")),
            }
        }
        "skip" => skip(p, sess),
        "previous" => {
            let Some(prev) = p.queue.history.pop_back() else { return Err(fail(StatusCode::CONFLICT, "no previous track")) };
            let current = p.track.clone();
            play_now(p, sess, prev);
            if let Some(c) = current { p.queue.history.pop_back(); p.queue.items.push_front(c); }
            Ok(())
        }
        _ => Err(fail(StatusCode::NOT_FOUND, "unknown queue action")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn q(n: &[u8], repeat: Repeat) -> Queue { Queue { items: n.iter().map(|i| json!(i)).collect(), repeat, ..Default::default() } }
    #[test]
    fn jumping_drops_or_recycles_what_is_passed_over() {
        let mut a = q(&[1, 2, 3], Repeat::Off);
        pass_over(&mut a, 2);
        assert_eq!(a.items, [json!(3)]);
        let mut b = q(&[1, 2, 3], Repeat::Queue);
        pass_over(&mut b, 2);
        assert_eq!(b.items, [json!(3), json!(1), json!(2)]);
    }
    #[test]
    fn order_and_repeat_modes() {
        let cur = json!(0);
        assert_eq!(q(&[1, 2], Repeat::Off).take_next(Some(&cur)), Some((json!(1), From_::Items)));
        assert_eq!(q(&[1], Repeat::Track).take_next(Some(&cur)), Some((cur.clone(), From_::Repeat)));
        assert_eq!(q(&[], Repeat::Queue).take_next(Some(&cur)), Some((cur.clone(), From_::Repeat)));
        assert_eq!(q(&[], Repeat::Off).take_next(Some(&cur)), None);
    }
    #[test]
    fn repeat_queue_recycles_without_duplicates() {
        let mut a = q(&[1], Repeat::Queue);
        let (_, from) = a.take_next(Some(&json!(0))).unwrap();
        a.retire(json!(0), Some(from));
        assert_eq!(a.items, [json!(0)]);
        let mut b = q(&[], Repeat::Queue);
        b.retire(json!(0), Some(From_::Repeat));
        assert!(b.items.is_empty());
    }
    #[test]
    fn history_is_bounded_and_shuffle_keeps_tracks() {
        let mut a = q(&[1, 2, 3, 4, 5], Repeat::Off);
        for i in 0..80 { a.remember(json!(i)); }
        assert_eq!(a.history.len(), MAX_HISTORY);
        a.shuffle();
        let mut v: Vec<u64> = a.items.iter().map(|x| x.as_u64().unwrap()).collect();
        v.sort();
        assert_eq!(v, [1, 2, 3, 4, 5]);
    }
}
