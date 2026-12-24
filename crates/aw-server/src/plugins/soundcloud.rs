//! SoundCloud: stream + metadata. Uses the engine's SoundCloud client (aw_engine::sources::soundcloud).
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};

pub struct SoundCloud;

fn sc_track(t: &sc::ScTrack) -> Value {
    let title = if t.preview_only { format!("{} (30 s preview)", t.title) } else { t.title.clone() };
    let info = json!({"identifier": t.id.to_string(), "isSeekable": true, "author": t.author, "length": t.duration_ms,
        "isStream": false, "position": 0, "title": title,
        "uri": t.permalink, "artworkUrl": t.artwork, "isrc": null, "sourceName": "soundcloud"});
    crate::make_track(info, json!({}))
}

impl Plugin for SoundCloud {
    fn name(&self) -> &'static str { "soundcloud" }
    fn describes(&self) -> &'static str { "audio stream + metadata (tracks, playlists, profiles, scsearch:)" }
    fn source_name(&self) -> &'static str { "soundcloud" }
    fn handles(&self, id: &str) -> bool { id.starts_with("scsearch:") || sc::is_soundcloud(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        if let Some(q) = id.strip_prefix("scsearch:") {
            // ask for extra results: DRM-only tracks are dropped, so ~15 playable ones are likely to remain
            let mut v = sc::search_streamable(q.trim(), 25)?;
            v.truncate(15);
            return Ok(Loaded::Search(v.iter().map(sc_track).collect()));
        }
        match sc::resolve(id)? {
            sc::Resolved::Track(t) => Ok(Loaded::Track(sc_track(&t))),
            sc::Resolved::Playlist { name, tracks } => Ok(Loaded::Playlist { name, tracks: tracks.iter().map(sc_track).collect() }),
        }
    }
}
