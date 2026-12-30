//! Crossfade glue for the Lavalink-style API (all custom, optional fields - normal Lavalink clients are unaffected).
//!
//!   PATCH /v4/sessions/{sid}/players/{gid}
//!     "crossfade": {"durationMs": 6000, "mode": "smart" | "fixed" | "off"}   per player, stays until changed
//!     "nextTrack": {"encoded": "<track>"}  |  null                          queue / clear the track that follows
//!   and: a normal "track" replace while something is playing becomes a quick crossfade (<= 2.5 s in smart
//!   mode) when crossfade is on and the player is not paused.
//!
//! Events (TrackEndEvent / TrackStartEvent) are sent when the producer hands over to the next track.
//! The producer runs ~1 s ahead of what is audible (ring buffer), so the events can be early by about that much.
use super::{emit, make_track, queue::{self, From_, Next}, Player, Session};
use aw_engine::producer::{Handoff, HandoffCb, Input, NextTrack};
use serde_json::{json, Value};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;

/// default for new players: env AW_CROSSFADE_MS (0 = off)
pub fn default_ms() -> u32 {
    std::env::var("AW_CROSSFADE_MS").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0).min(12_000)
}

pub fn default_smart() -> bool {
    std::env::var("AW_CROSSFADE_MODE").map(|v| v != "fixed").unwrap_or(true)
}

/// body["crossfade"] -> (milliseconds, smart)
pub fn parse(v: &Value) -> Option<(u32, bool)> {
    if !v.is_object() { return None; }
    let mode = v["mode"].as_str().unwrap_or("smart");
    let ms = if mode == "off" { 0 } else { v["durationMs"].as_u64().unwrap_or(6000).min(12_000) as u32 };
    Some((ms, mode != "fixed"))
}

pub fn mode_name(p: &Player) -> &'static str {
    if p.xfade_ms == 0 { "off" } else if p.xfade_smart { "smart" } else { "fixed" }
}

/// push the player's crossfade settings into the running producer
pub fn apply(p: &Player) {
    if let Some(c) = &p.ctl { c.set_crossfade(p.xfade_ms, p.xfade_smart); }
}

fn len_of(track: &Value) -> Option<u64> { track["info"]["length"].as_u64().filter(|&l| l > 0) }

fn next_of(track: &Value, start_ms: i64) -> Option<NextTrack> {
    // plugin tracks hide their real (playable) URL inside `encoded`
    let url = crate::plugins::play_url_of_track(track);
    if url.is_empty() { return None; }
    Some(NextTrack { input: Input::Url(url), start_ms: start_ms.max(0), len_ms: len_of(track) })
}

/// called by start_track: wire the producer's hand-off notifications to Lavalink events
/// (call BEFORE the producer thread is spawned: it reads the length hint when it starts)
pub fn attach(p: &Player, sess: &Arc<Session>, ctl: &Arc<aw_engine::producer::Control>, track: &Value) {
    ctl.set_crossfade(p.xfade_ms, p.xfade_smart);
    ctl.set_on_handoff(Some(make_cb(sess, ctl, p.gid.to_string())));
    if let Some(l) = len_of(track) { ctl.len_hint_ms.store(l, Relaxed); }
}

/// Hand `n` to the producer as what follows (a `manual` one: right now). false = it has no address to play.
pub fn prepare(p: &mut Player, sess: &Session, n: Next) -> bool {
    let Some(nt) = next_of(&n.track, n.start_ms) else {
        emit(sess, json!({"op":"event","type":"TrackExceptionEvent","guildId":p.gid.to_string(),"track":n.track,
            "exception":{"message":"nextTrack has no uri","severity":"common","cause":"nextTrack has no uri"}}));
        return false;
    };
    if let Some(c) = &p.ctl {
        c.set_next(Some(nt));
        if n.manual { c.request_skip(); }
    }
    p.next = Some(n);
    true
}

/// A "replace track" request while music plays. true = handled as a crossfade, false = caller should hard-replace.
pub fn try_crossfade(p: &mut Player, sess: &Session, track: &Value, start_ms: i64, from: Option<From_>) -> bool {
    if p.xfade_ms == 0 || p.paused || p.track.is_none() { return false; }
    // less than a second is left of the old track: there is nothing to fade out of
    if p.ctl.as_ref().is_none_or(|c| c.finished.load(Relaxed) || c.is_draining()) || next_of(track, start_ms).is_none() { return false; }
    queue::detach(p);
    p.then = None;
    prepare(p, sess, Next { manual: true, start_ms, ..Next::new(track.clone(), from) })
}

/// body["nextTrack"]: {"encoded": ...} queues, null / anything else clears
pub fn queue_next(p: &mut Player, sess: &Session, v: &Value) {
    let next = v.get("encoded").and_then(|e| e.as_str()).and_then(crate::codec::decode)
        .map(|info| Next::new(make_track(info, v.get("userData").cloned().unwrap_or(json!({}))), None));
    // a skip is in flight; do not disturb it: this is about what comes after it
    if p.next.as_ref().is_some_and(|n| n.manual) && p.ctl.as_ref().is_some_and(|c| c.has_next()) { p.then = next; return; }
    queue::detach(p);
    p.then = None;
    match next {
        Some(n) => { prepare(p, sess, n); }
        None => if let Some(c) = &p.ctl { c.set_next(None); },
    }
}

/// the end of the current track (Lavalink `endTime`), None = play all of it
pub fn set_end(p: &mut Player, ms: Option<u64>) {
    p.end_time = ms;
    if let Some(c) = &p.ctl { c.set_end(p.track_no, ms); }
}

fn make_cb(sess: &Arc<Session>, ctl: &Arc<aw_engine::producer::Control>, gid: String) -> HandoffCb {
    let (weak, ctl) = (Arc::downgrade(sess), Arc::downgrade(ctl));
    Arc::new(move |h: Handoff| {
        let (Some(sess), Some(ctl)) = (weak.upgrade(), ctl.upgrade()) else { return };
        let mut ps = match sess.players.lock() { Ok(g) => g, Err(e) => e.into_inner() };
        let Some(p) = ps.get_mut(&gid) else { return };
        // a request replaced this producer while it was reporting
        if !p.ctl.as_ref().is_some_and(|c| Arc::ptr_eq(c, &ctl)) { return; }
        // which track this is about: the claimed one, even if something else was queued after it
        let next = p.incoming.take().or_else(|| p.next.take());
        match &h {
            Handoff::Natural | Handoff::Manual => {
                let reason = if matches!(&h, Handoff::Manual) { "replaced" } else { "finished" };
                let old = p.track.take();
                let from = next.as_ref().and_then(|n| n.from);
                p.track_no = ctl.track_seq.load(Relaxed);
                p.queue.gone = false;
                set_end(p, next.as_ref().and_then(|n| n.end_ms));
                p.track = next.map(|n| n.track);
                if let Some(t) = old {
                    p.queue.retire(t.clone(), from);
                    emit(&sess, json!({"op":"event","type":"TrackEndEvent","guildId":gid,"track":t,"reason":reason}));
                }
                if let Some(t) = p.track.clone() {
                    emit(&sess, json!({"op":"event","type":"TrackStartEvent","guildId":gid,"track":t}));
                }
            }
            Handoff::Failed(msg) => {
                if let Some(n) = next {
                    // the current track itself cannot be opened again: trying at once would only fail over and over
                    if n.from == Some(From_::Repeat) { p.queue.gone = true; }
                    emit(&sess, json!({"op":"event","type":"TrackExceptionEvent","guildId":gid,"track":n.track,
                        "exception":{"message":msg,"severity":"common","cause":msg}}));
                    if n.manual {
                        // the client asked for this track, so tell it the load failed; the old track keeps playing
                        emit(&sess, json!({"op":"event","type":"TrackEndEvent","guildId":gid,"track":n.track,"reason":"loadFailed"}));
                    }
                }
                // the broken item is gone; prepare the one after it
            }
            Handoff::Dropped => if let Some(n) = next { queue::dropped(p, &sess, n); },
        }
        queue::follow(p, &sess);
    })
}
