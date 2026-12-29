//! Audius: audio stream + metadata, from Audius' public API (no key, no login).
//! Unlike Spotify / Deezer / Apple Music, Audius tracks are played FROM Audius: the hidden play URL of a track is
//! its own `/v1/tracks/{id}/stream` URL (full length, MP3), so nothing is matched on SoundCloud.
//! Links: track, playlist, album and artist (profile) links of audius.co. The links are read with Audius' own
//! `/v1/resolve` endpoint. Search: `ausearch:` (also `audiussearch:`).
//! Tracks that are gated, hidden, deleted or not streamable are skipped (they could not be played anyway).
//! Optional: AW_AUDIUS_HOST=https://... picks another Audius API host (default: https://api.audius.co).
//! Audius asks apps to send an app name, AnyaWave sends `AnyaWave`.
use super::util::{get_json, path_segments, short_url};
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};
use std::sync::OnceLock;

pub struct Audius;

const SRC: &str = "audius";
const APP: &str = "AnyaWave";
const DEFAULT_HOST: &str = "https://api.audius.co";
const SEARCH_PREFIXES: [&str; 2] = ["ausearch:", "audiussearch:"];

/// API host without a trailing slash. Only https URLs are accepted from AW_AUDIUS_HOST.
fn host() -> &'static str {
    static H: OnceLock<String> = OnceLock::new();
    H.get_or_init(|| match std::env::var("AW_AUDIUS_HOST") {
        Ok(v) if v.trim().starts_with("https://") && !v.contains(char::is_whitespace) => v.trim().trim_end_matches('/').to_string(),
        _ => DEFAULT_HOST.to_string(),
    })
}

fn host_without_port(id: &str) -> String {
    sc::host_of(id).unwrap_or_default().split(':').next().unwrap_or("").to_string()
}

fn is_audius(id: &str) -> bool {
    let h = host_without_port(id);
    h == "audius.co" || h.ends_with(".audius.co")
}

fn search_query(id: &str) -> Option<&str> {
    SEARCH_PREFIXES.iter().find_map(|p| id.strip_prefix(p))
}

/// Audius ids are short letters + digits (for example "D7KyD"). Anything else is never put into a request.
fn safe_id(s: &str) -> bool { !s.is_empty() && s.len() <= 40 && s.chars().all(|c| c.is_ascii_alphanumeric()) }

/// "https://audius.co/artist/song?x=1" -> "https://audius.co/artist/song" (https, no query, no fragment)
fn canonical(url: &str) -> String {
    let u = url.trim();
    let u = u.strip_prefix("http://").or_else(|| u.strip_prefix("https://")).unwrap_or(u);
    format!("https://{}", short_url(u).trim_end_matches('/'))
}

/// "https://audius.co/artist/song" -> "/artist/song". None: it is not the link of a track (playlists have three parts).
fn track_path(url: &str) -> Option<String> {
    match path_segments(url).as_slice() { [artist, song] if artist != "tracks" => Some(format!("/{artist}/{song}")), _ => None }
}

fn non_empty(s: Option<&str>) -> Option<&str> { s.filter(|x| !x.is_empty()) }

/// seconds (integer or decimal) -> milliseconds
fn secs_to_ms(v: &Value) -> u64 {
    v.as_f64().filter(|x| *x > 0.0 && x.is_finite()).map(|x| (x * 1000.0).round() as u64).unwrap_or(0)
}

/// the biggest cover that is offered: {"1000x1000": url, "480x480": url, "150x150": url} or a plain string
fn artwork_of(a: &Value) -> Option<String> {
    if let Some(s) = a.as_str() { return non_empty(Some(s)).map(|s| s.to_string()); }
    ["1000x1000", "480x480", "150x150"].iter().find_map(|k| non_empty(a[*k].as_str())).map(|s| s.to_string())
}

/// Lavalink track from an Audius track object. None when it cannot be played.
fn build_track(t: &Value) -> Option<Value> {
    let id = t["id"].as_str().filter(|i| safe_id(i))?;
    let title = t["title"].as_str()?.trim();
    if title.is_empty() { return None; }
    if t["is_streamable"] == false || t["is_stream_gated"] == true || t["access"]["stream"] == false { return None; }
    if t["is_delete"] == true || t["is_unlisted"] == true { return None; }
    let author = non_empty(t["user"]["name"].as_str()).or(non_empty(t["user"]["handle"].as_str())).unwrap_or("Unknown");
    let uri = match non_empty(t["permalink"].as_str()) {
        Some(p) if p.starts_with('/') => format!("https://audius.co{p}"),
        _ => format!("https://audius.co/tracks/{id}"),
    };
    let play = format!("{}/v1/tracks/{id}/stream?app_name={APP}", host());
    let info = json!({
        "identifier": id, "isSeekable": true, "author": author, "length": secs_to_ms(&t["duration"]),
        "isStream": false, "position": 0, "title": title, "uri": uri,
        "artworkUrl": artwork_of(&t["artwork"]), "isrc": non_empty(t["isrc"].as_str()), "sourceName": SRC,
        "aw": {"src": SRC, "play": play, "via": "audius"}
    });
    Some(crate::make_track(info, json!({})))
}

fn tracks_of(list: &Value) -> Vec<Value> {
    list.as_array().map(|a| a.iter().filter_map(build_track).collect()).unwrap_or_default()
}

/// Audius wraps every answer in {"data": ...}
fn api(a: &ureq::Agent, path_and_query: &str) -> Result<Value, String> {
    let sep = if path_and_query.contains('?') { '&' } else { '?' };
    let url = format!("{}/v1{path_and_query}{sep}app_name={APP}", host());
    let v = get_json(a, &url).map_err(|e| {
        if e.contains("HTTP 404") { "audius: not found (or not available)".to_string() } else { format!("audius: {e}") }
    })?;
    if v.get("data").is_none() { return Err("audius: unexpected answer from the API".to_string()); }
    Ok(v["data"].clone())
}

fn search(a: &ureq::Agent, q: &str) -> Result<Loaded, String> {
    if q.is_empty() { return Ok(Loaded::Empty); }
    let q: String = q.chars().take(200).collect();
    let d = api(a, &format!("/tracks/search?query={}&limit=15", sc::enc(&q)))?;
    Ok(Loaded::Search(tracks_of(&d)))
}

fn playlist_tracks(a: &ureq::Agent, pl: &Value) -> Result<Loaded, String> {
    let id = pl["id"].as_str().filter(|i| safe_id(i)).ok_or("audius: playlist without an id")?;
    let name = non_empty(pl["playlist_name"].as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| if pl["is_album"] == true { "Audius album".to_string() } else { "Audius playlist".to_string() });
    let mut tracks = api(a, &format!("/playlists/{id}/tracks?limit=100")).map(|d| tracks_of(&d)).unwrap_or_default();
    if tracks.is_empty() { tracks = tracks_of(&pl["tracks"]); }
    if tracks.is_empty() { return Err("audius: the playlist has no playable tracks".to_string()); }
    Ok(Loaded::Playlist { name, tracks })
}

fn user_tracks(a: &ureq::Agent, user: &Value) -> Result<Loaded, String> {
    let id = user["id"].as_str().filter(|i| safe_id(i)).ok_or("audius: artist without an id")?;
    let who = non_empty(user["name"].as_str()).or(non_empty(user["handle"].as_str())).unwrap_or("Audius artist");
    let tracks = tracks_of(&api(a, &format!("/users/{id}/tracks?limit=50"))?);
    if tracks.is_empty() { return Err("audius: the artist has no playable tracks".to_string()); }
    Ok(Loaded::Playlist { name: format!("{who} - tracks"), tracks })
}

/// What a `/v1/resolve` answer holds: a track, a playlist / album (object or one-item array) or an artist.
fn from_resolved(a: &ureq::Agent, d: &Value) -> Result<Loaded, String> {
    let item = if d.is_array() { d.get(0).unwrap_or(&Value::Null) } else { d };
    if item.is_null() { return Err("audius: not found (or not available)".to_string()); }
    if item.get("playlist_name").is_some() || item.get("is_album").is_some() { return playlist_tracks(a, item); }
    if item.get("title").is_some() && item.get("duration").is_some() {
        return build_track(item).map(Loaded::Track).ok_or_else(|| "audius: this track is gated, hidden or not streamable".to_string());
    }
    if item.get("handle").is_some() { return user_tracks(a, item); }
    Err("audius: unsupported link (tracks, playlists, albums and artists only)".to_string())
}

impl Plugin for Audius {
    fn name(&self) -> &'static str { SRC }
    fn describes(&self) -> &'static str { "audio stream + metadata (tracks, playlists, albums, artists, ausearch:), plays full tracks from Audius" }
    fn source_name(&self) -> &'static str { SRC }
    fn handles(&self, id: &str) -> bool { search_query(id).is_some() || is_audius(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        let a = sc::agent();
        if let Some(q) = search_query(id) { return search(&a, q.trim()); }
        let url = canonical(id);
        // the link of a track is asked for by its path: `resolve` only leads to a second request
        if let Some(path) = track_path(&url) {
            match api(&a, &format!("/tracks?permalink={}", sc::enc(&path))) {
                Ok(d) if d[0].is_object() => return from_resolved(&a, &d),
                // too many requests, or out of order: asking for more would not help
                Err(e) if !e.contains("not found") => return Err(e),
                _ => {}
            }
        }
        let d = api(&a, &format!("/resolve?url={}", sc::enc(&url)))?;
        from_resolved(&a, &d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info_of(track: &Value) -> Value {
        let raw = track["encoded"].as_str().unwrap();
        crate::codec::decode(raw).unwrap()
    }

    fn sample() -> Value {
        json!({"id": "D7KyD", "title": "Unlucky (Work in Progress)", "duration": 201, "permalink": "/deadmau5/unlucky-wip-333797",
               "isrc": "CA6D21700001",
               "artwork": {"150x150": "https://cdn.example/150.jpg", "1000x1000": "https://cdn.example/1000.jpg"},
               "user": {"name": "deadmau5", "handle": "deadmau5"}, "is_streamable": true})
    }

    #[test]
    fn only_audius_hosts_are_handled() {
        let p = Audius;
        assert!(p.handles("https://audius.co/deadmau5/unlucky-wip-333797"));
        assert!(p.handles("audius.co/deadmau5"));
        assert!(p.handles("https://www.audius.co/a/b"));
        assert!(p.handles("ausearch:deadmau5"));
        assert!(p.handles("audiussearch:deadmau5"));
        assert!(!p.handles("https://audius.co@evil.example/a/b"));
        assert!(!p.handles("https://notaudius.co/a/b"));
        assert!(!p.handles("https://example.com/audius.co"));
    }

    #[test]
    fn only_the_link_of_a_track_is_asked_for_by_its_path() {
        assert_eq!(track_path("https://audius.co/deadmau5/unlucky-wip-333797").as_deref(), Some("/deadmau5/unlucky-wip-333797"));
        for u in ["https://audius.co/deadmau5", "https://audius.co/a/playlist/b-1", "https://audius.co/a/album/b-1", "https://audius.co/tracks/D7KyD"] { assert_eq!(track_path(u), None, "{u}"); }
    }

    #[test]
    fn links_are_cleaned_before_resolving() {
        assert_eq!(canonical("http://audius.co/a/b?utm=1#x"), "https://audius.co/a/b");
        assert_eq!(canonical("audius.co/a/b/"), "https://audius.co/a/b");
    }

    #[test]
    fn a_track_plays_from_audius_itself() {
        let t = build_track(&sample()).unwrap();
        assert_eq!(t["info"]["title"], "Unlucky (Work in Progress)");
        assert_eq!(t["info"]["author"], "deadmau5");
        assert_eq!(t["info"]["length"], 201_000);
        assert_eq!(t["info"]["uri"], "https://audius.co/deadmau5/unlucky-wip-333797");
        assert_eq!(t["info"]["artworkUrl"], "https://cdn.example/1000.jpg");
        assert_eq!(t["info"]["isrc"], "CA6D21700001");
        assert_eq!(t["info"]["sourceName"], "audius");
        assert!(t["info"].get("aw").is_none(), "the hidden part must not be shown to clients");
        let info = info_of(&t);
        assert_eq!(info["aw"]["play"], format!("{DEFAULT_HOST}/v1/tracks/D7KyD/stream?app_name=AnyaWave"));
        assert_eq!(info["aw"]["via"], "audius");
        assert_eq!(super::super::play_url(&info), info["aw"]["play"].as_str().unwrap());
    }

    #[test]
    fn unplayable_tracks_are_skipped() {
        for (k, v) in [("is_streamable", json!(false)), ("is_stream_gated", json!(true)), ("is_delete", json!(true)), ("is_unlisted", json!(true))] {
            let mut t = sample();
            t[k] = v;
            assert!(build_track(&t).is_none(), "{k}");
        }
        let mut gated = sample();
        gated["access"] = json!({"stream": false});
        assert!(build_track(&gated).is_none());
        assert!(build_track(&json!({"id": "x y", "title": "t"})).is_none(), "unsafe ids are refused");
        assert!(build_track(&json!({"id": "abc", "title": " "})).is_none());
        assert!(build_track(&json!({"title": "t"})).is_none());
    }

    #[test]
    fn decimal_durations_and_missing_artwork_are_fine() {
        let mut t = sample();
        t["duration"] = json!(200.6);
        t["artwork"] = Value::Null;
        t["permalink"] = Value::Null;
        let b = build_track(&t).unwrap();
        assert_eq!(b["info"]["length"], 200_600);
        assert!(b["info"]["artworkUrl"].is_null());
        assert_eq!(b["info"]["uri"], "https://audius.co/tracks/D7KyD");
    }

    #[test]
    fn empty_search_is_empty() {
        let a = sc::agent();
        assert!(matches!(search(&a, ""), Ok(Loaded::Empty)));
    }

    #[test]
    fn resolve_answers_are_told_apart() {
        let a = sc::agent();
        // a single track
        assert!(matches!(from_resolved(&a, &sample()), Ok(Loaded::Track(_))));
        // a gated track gives a clear message
        let mut gated = sample();
        gated["is_stream_gated"] = json!(true);
        assert!(from_resolved(&a, &gated).err().unwrap().contains("gated"));
        // nothing / unknown shapes
        assert!(from_resolved(&a, &json!([])).is_err());
        assert!(from_resolved(&a, &json!({"foo": 1})).err().unwrap().contains("unsupported"));
    }
}
