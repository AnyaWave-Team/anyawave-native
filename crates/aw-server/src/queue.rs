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
    /// The track before `current`, and whether `current` goes back to the head of the queue.
    /// While something repeats, the track that is gone back to may have been queued again when it ended: that copy goes.
    fn go_back(&mut self, current: Option<&Value>) -> Option<(Value, bool)> {
        let prev = self.history.pop_back()?;
        let again = if self.repeat == Repeat::Queue { self.items.iter().rposition(|t| *t == prev) } else { None };
        if let Some(i) = again { self.items.remove(i); }
        // the same track over and over is one entry, not two
        let looped = self.repeat != Repeat::Off && again.is_none() && current == Some(&prev);
        Some((prev, current.is_some() && !looped))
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

/// A track the producer has claimed (it is fading in) after which something else was queued: the producer's next
/// hand-off is about this one, not about `next_track`.
pub struct Incoming { pub track: Value, pub from: Option<From_>, pub manual: bool }

/// Free the "next" place. The track in it goes back to the queue, or becomes `incoming` when it cannot be taken back.
pub fn detach(p: &mut Player) {
    let (from, manual) = (p.queue.armed.take(), std::mem::take(&mut p.next_manual));
    let Some(track) = p.next_track.take() else { return };
    if p.ctl.as_ref().map_or(true, |c| c.take_back()) {
        if from == Some(From_::Items) { p.queue.items.push_front(track); }
    } else {
        p.incoming = Some(Incoming { track, from, manual });
    }
}

/// take back the prepared track (before anything that changes what comes next)
pub fn disarm(p: &mut Player) { if p.queue.armed.is_some() { detach(p); } }

/// the producer is gone: what it had not made the current track yet goes back to the queue
pub fn release(p: &mut Player) {
    let next = p.next_track.take().map(|t| (t, p.queue.armed.take()));
    let incoming = p.incoming.take().map(|i| (i.track, i.from));
    (p.queue.armed, p.next_manual) = (None, false);
    for (t, from) in next.into_iter().chain(incoming) { if from == Some(From_::Items) { p.queue.items.push_front(t); } }
}

/// the prepared track while it can still be taken back: it counts as queued
pub fn waiting(p: &Player) -> Option<&Value> {
    p.next_track.as_ref().filter(|_| p.ctl.as_ref().map_or(true, |c| c.has_next()))
}

/// the track that is fading in but is not the current one yet
pub fn leaving(p: &Player) -> Option<&Value> {
    p.incoming.as_ref().map(|i| &i.track).or_else(|| if waiting(p).is_none() { p.next_track.as_ref() } else { None })
}

/// prepare the following track in the producer; does nothing if the client set its own `nextTrack`, or while another
/// track is still fading in (what follows that one is decided when it has become the current track)
pub fn arm(p: &mut Player, sess: &Session) {
    if p.ctl.is_none() || p.next_track.is_some() || p.next_manual || p.incoming.is_some() { return; }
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
    if p.queue.armed.is_some() && ctl.as_ref().is_some_and(|c| c.hold_next()) {
        if let (Some(from), Some(t)) = (p.queue.armed.take(), p.next_track.take()) {
            if from == From_::Items { p.queue.items.push_front(t.clone()); }
            held = Some((t, from, std::mem::take(&mut p.next_manual), p.track.clone()));
        }
    } else {
        disarm(p);   // claimed already: the edit is about what comes after it
    }
    let out = f(p);
    if let Some((t, from, manual, playing)) = held {
        let same_ctl = matches!((&ctl, &p.ctl), (Some(a), Some(b)) if Arc::ptr_eq(a, b));
        if same_ctl && p.next_track.is_none() {
            let q = &mut p.queue;
            let keep = p.track == playing && match from {
                From_::Items => q.repeat != Repeat::Track && q.items.front() == Some(&t),
                From_::Repeat => q.repeat == Repeat::Track || (q.repeat == Repeat::Queue && q.items.is_empty()),
            };
            if keep {
                if from == From_::Items { q.items.pop_front(); }
                (p.next_track, q.armed, p.next_manual) = (Some(t), Some(from), manual);
            } else if let Some(c) = &ctl { c.take_back(); }
        }
        if let Some(c) = &ctl { c.release_next(); }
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
    release(p);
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
    match result { Ok(()) => (StatusCode::OK, Json(view(&p.queue, waiting(p)))), Err(e) => e }
}

type Ids = Path<(String, String)>;

pub async fn get(State(app): State<Arc<App>>, h: HeaderMap, Path((sid, gid)): Ids) -> Reply {
    if !authed(&app, &h) { return unauthorized(); }
    let Some(sess) = get_session(&app, &sid) else { return fail(StatusCode::NOT_FOUND, "session not found") };
    let ps = sess.players.lock().unwrap_or_else(|e| e.into_inner());
    match ps.get(&gid) { Some(p) => (StatusCode::OK, Json(view(&p.queue, waiting(p)))), None => fail(StatusCode::NOT_FOUND, "player not found") }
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
        // fading into the next track already: that is what a skip asks for
        "skip" if p.incoming.is_some() => Ok(()),
        "skip" => skip(p, sess),
        "previous" => {
            let current = p.track.clone();
            let Some((prev, keep)) = p.queue.go_back(current.as_ref()) else { return Err(fail(StatusCode::CONFLICT, "no previous track")) };
            play_now(p, sess, prev);
            if let Some(c) = current {
                p.queue.history.pop_back();   // it was not played to its end
                if keep { p.queue.items.push_front(c); }
            }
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
    fn going_back_keeps_one_copy_of_each_track() {
        // skip and previous as the player does them: (now, queue)
        let run = |repeat: Repeat, steps: &[&str]| {
            let (mut a, mut now) = (q(&[1, 2, 3], repeat), json!(0));
            for s in steps {
                if *s == "skip" {
                    let next = a.items.pop_front().unwrap();
                    a.retire(std::mem::replace(&mut now, next), Some(From_::Items));
                } else {
                    let (prev, keep) = a.go_back(Some(&now)).unwrap();
                    let c = std::mem::replace(&mut now, prev);
                    if keep { a.items.push_front(c); }
                }
            }
            (now, a.items)
        };
        let back = ["skip", "previous", "skip", "skip", "previous", "previous"];
        for repeat in [Repeat::Off, Repeat::Queue] { assert_eq!(run(repeat, &back), (json!(0), q(&[1, 2, 3], repeat).items), "{repeat:?}"); }
        assert_eq!(run(Repeat::Queue, &["skip", "skip", "previous"]), (json!(1), [2, 3, 0].map(|i| json!(i)).into()));
        // one track in a circle stays one
        for repeat in [Repeat::Queue, Repeat::Track] {
            let mut a = q(&[], repeat);
            a.retire(json!(0), Some(From_::Repeat));
            assert_eq!(a.go_back(Some(&json!(0))), Some((json!(0), false)));
        }
        // the same song queued twice on purpose
        let mut a = q(&[], Repeat::Off);
        a.remember(json!(0));
        assert_eq!(a.go_back(Some(&json!(0))), Some((json!(0), true)));
        assert_eq!(a.go_back(None), None);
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

/// the player, its producer's hand-off reports and the end-of-track event must agree on which track is meant
#[cfg(test)]
mod handoff_tests {
    use super::*;
    use aw_engine::producer::{Control, Handoff};
    use aw_voice::sender::VoiceEvent;
    use std::{collections::HashMap, sync::{atomic::{AtomicUsize, Ordering::SeqCst}, Mutex}, time::Duration};
    use tokio::sync::mpsc::unbounded_channel;

    fn t(name: &str) -> Value { make_track(crate::make_info(&format!("http://127.0.0.1:1/{name}")), json!({})) }
    fn name(t: Option<&Value>) -> &str { t.and_then(|t| t["info"]["title"].as_str()).unwrap_or("-") }
    fn names(p: &Player) -> Vec<&str> { p.queue.items.iter().map(|t| name(Some(t))).collect() }
    fn play(p: &mut Player, s: &Arc<Session>, n: &str) { start_track(p, s, format!("http://127.0.0.1:1/{n}"), t(n), 0); }

    /// a player on track A with `queued` behind it
    fn setup(queued: &[&str]) -> Arc<Session> {
        let (events, _) = unbounded_channel();
        let s = Arc::new(Session { id: "s".into(), user_id: 1, events, inbox: Mutex::new(None), resume: Mutex::new((false, 60)),
            generation: AtomicUsize::new(0), frames: Mutex::new(HashMap::new()), players: Mutex::new(HashMap::new()) });
        let mut p = new_player(&s, 7);
        play(&mut p, &s, "A");
        // the test plays the producer's part: the real one gives up at once (nothing listens on that port)
        let ctl = Control::new();
        xfade::attach(&p, &s, &ctl, &t("A"));
        p.ctl = Some(ctl);
        p.queue.items.extend(queued.iter().map(|n| t(n)));
        arm(&mut p, &s);
        s.players.lock().unwrap().insert("7".into(), p);
        s
    }
    fn with<T>(s: &Arc<Session>, f: impl FnOnce(&mut Player) -> T) -> T { f(s.players.lock().unwrap().get_mut("7").unwrap()) }
    /// the producer starts fading into the queued track
    fn claim(s: &Arc<Session>) { with(s, |p| { let c = p.ctl.as_ref().unwrap(); c.claim_next(c.next_id.load(SeqCst)).expect("something to claim"); }) }
    fn report(s: &Arc<Session>, h: Handoff) {
        let cb = with(s, |p| p.ctl.as_ref().unwrap().on_handoff.lock().unwrap().clone().unwrap());
        cb(h);
    }

    #[tokio::test]
    async fn an_old_end_or_hand_off_does_not_touch_the_new_track() {
        let s = setup(&[]);
        let (old, vtx) = with(&s, |p| (p.ctl.clone().unwrap(), p.vtx.clone()));
        let cb = old.on_handoff.lock().unwrap().clone().unwrap();
        with(&s, |p| play(p, &s, "B"));
        let _ = vtx.send(VoiceEvent::TrackEnded { ctl: old, error: None });
        cb(Handoff::Natural);
        tokio::time::sleep(Duration::from_millis(100)).await;
        with(&s, |p| assert!(name(p.track.as_ref()) == "B" && p.ctl.is_some()));
        let _ = with(&s, |p| vtx.send(VoiceEvent::TrackEnded { ctl: p.ctl.clone().unwrap(), error: None }));
        tokio::time::sleep(Duration::from_millis(100)).await;
        with(&s, |p| assert!(p.track.is_none() && p.ctl.is_none(), "its own end still counts"));
    }

    #[tokio::test]
    async fn clearing_the_queue_during_a_fade_keeps_the_track_that_is_fading_in() {
        let s = setup(&["X", "Y"]);
        with(&s, |p| assert_eq!(view(&p.queue, waiting(p))["tracks"].as_array().unwrap().len(), 2));
        claim(&s);
        with(&s, |p| {
            assert_eq!(view(&p.queue, waiting(p))["tracks"].as_array().unwrap().len(), 1, "X has left the queue");
            edit(p, &s, |p| p.queue.items.clear());
            assert!(p.queue.items.is_empty() && p.next_track.is_none());
            assert_eq!(name(leaving(p)), "X");
        });
        report(&s, Handoff::Natural);
        with(&s, |p| { assert_eq!(name(p.track.as_ref()), "X"); assert!(p.queue.items.is_empty() && p.incoming.is_none()); });
    }

    #[tokio::test]
    async fn moving_tracks_during_a_fade_plays_each_of_them_once() {
        let s = setup(&["X", "Y", "Z"]);
        claim(&s);
        with(&s, |p| edit(p, &s, |p| p.queue.items.swap(0, 1)));
        report(&s, Handoff::Natural);
        with(&s, |p| assert_eq!((name(p.track.as_ref()), name(p.next_track.as_ref()), names(p)), ("X", "Z", vec!["Y"])));
        claim(&s);
        report(&s, Handoff::Natural);
        with(&s, |p| assert_eq!((name(p.track.as_ref()), name(p.next_track.as_ref()), names(p)), ("Z", "Y", vec![])));
    }

    #[tokio::test]
    async fn stopping_or_seeking_during_a_fade_loses_no_track() {
        let s = setup(&["X", "Y"]);
        claim(&s);
        with(&s, |p| { edit(p, &s, |_| ()); stop_track(p, &s, "stopped"); assert_eq!(names(p), ["X", "Y"]); });
        let s = setup(&["X", "Y"]);
        claim(&s);
        with(&s, |p| edit(p, &s, |_| ()));
        report(&s, Handoff::Dropped);
        with(&s, |p| assert_eq!((name(p.track.as_ref()), name(p.next_track.as_ref()), names(p)), ("A", "X", vec!["Y"])));
    }

    #[tokio::test]
    async fn repeat_queue_keeps_one_copy_of_each_track_through_a_fade() {
        let s = setup(&["X"]);
        with(&s, |p| edit(p, &s, |p| p.queue.repeat = Repeat::Queue));
        claim(&s);
        with(&s, |p| edit(p, &s, |p| p.queue.shuffle()));
        report(&s, Handoff::Natural);
        with(&s, |p| assert_eq!((name(p.track.as_ref()), name(p.next_track.as_ref()), names(p)), ("X", "A", vec![])));
    }

    #[tokio::test]
    async fn a_failed_track_is_the_one_that_was_claimed() {
        let s = setup(&["X", "Y"]);
        claim(&s);
        with(&s, |p| edit(p, &s, |_| ()));
        report(&s, Handoff::Failed("gone".into()));
        with(&s, |p| assert_eq!((name(p.track.as_ref()), name(p.next_track.as_ref()), names(p)), ("A", "Y", vec![])));
    }

    #[tokio::test]
    async fn an_edit_that_keeps_the_next_track_leaves_the_producer_alone() {
        let s = setup(&["X", "Y"]);
        let id = with(&s, |p| p.ctl.as_ref().unwrap().next_id.load(SeqCst));
        with(&s, |p| edit(p, &s, |p| p.queue.items.push_back(t("Z"))));
        with(&s, |p| assert_eq!(p.ctl.as_ref().unwrap().next_id.load(SeqCst), id));
        claim(&s);
        with(&s, |p| assert_eq!((name(p.next_track.as_ref()), names(p)), ("X", vec!["Y", "Z"])));
    }
}
