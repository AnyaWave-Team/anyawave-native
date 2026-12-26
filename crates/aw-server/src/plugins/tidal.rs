//! TIDAL: metadata (title, artists, length, cover, ISRC) from TIDAL's official Open API (https://openapi.tidal.com/v2).
//! Needs a free developer app (https://developer.tidal.com): set AW_TIDAL_CLIENT_ID and AW_TIDAL_CLIENT_SECRET
//! (and AW_TIDAL_COUNTRY, a two-letter country code, default US). Without them every TIDAL link answers with a
//! short how-to message and nothing else changes.
//! Audio: TIDAL plays only through its own apps / SDK for a signed-in listener, so this plugin does not stream from
//! TIDAL. Like Spotify, Apple Music and Deezer, each track keeps its TIDAL title, artist and cover, and the audio is
//! matched when it is played (SoundCloud first, then Audius, see resolve.rs).
//! Links: tidal.com / listen.tidal.com (with or without /browse) track, album, playlist and artist links; `tidalsearch:`.
//! Limits: a playlist, album, artist or search shows the first page TIDAL returns (about 20-50 tracks).
//! The answers are read defensively (JSON:API); any step that fails gives an error that names the step.
use super::util::{get, path_segments};
use super::{resolve, Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

pub struct Tidal;

const API: &str = "https://openapi.tidal.com/v2";
const TOKEN_URL: &str = "https://auth.tidal.com/v1/oauth2/token";
const SRC: &str = "tidal";

static TOKEN: Mutex<Option<(String, Instant)>> = Mutex::new(None);

/// GET with extra headers, answer parsed as JSON (retries and redacted error messages come from `get`)
fn get_json_with(a: &ureq::Agent, url: &str, headers: &[(&str, &str)]) -> Result<Value, String> {
    let text = get(a, url, headers)?;
    serde_json::from_str(&text).map_err(|e| format!("json: {e}"))
}

fn env_trim(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// a two-letter country code, uppercase; anything else becomes "US"
fn country() -> String {
    let c = env_trim("AW_TIDAL_COUNTRY").unwrap_or_default();
    if c.len() == 2 && c.chars().all(|x| x.is_ascii_alphabetic()) { c.to_ascii_uppercase() } else { "US".to_string() }
}

/// Some(text) when the credentials are missing (printed at start-up and answered to the bot)
pub fn config_problem() -> Option<String> {
    if env_trim("AW_TIDAL_CLIENT_ID").is_none() || env_trim("AW_TIDAL_CLIENT_SECRET").is_none() {
        Some("AW_TIDAL_CLIENT_ID and AW_TIDAL_CLIENT_SECRET are not set: TIDAL links will answer with a how-to message (free app at developer.tidal.com)".to_string())
    } else {
        None
    }
}

// ------------------------------------------------------------------ links
fn is_tidal(id: &str) -> bool {
    let h = sc::host_of(id).unwrap_or_default();
    let h = h.split(':').next().unwrap_or("");
    h == "tidal.com" || h.ends_with(".tidal.com")
}

/// valid TIDAL ids: digits (tracks, albums, artists) or a UUID (playlists)
fn valid_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 40 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// ("track" | "album" | "playlist" | "artist", id) from links like https://tidal.com/browse/track/75413016/u
fn parse_ref(url: &str) -> Option<(String, String)> {
    let segs = path_segments(url);
    let i = segs.iter().position(|s| matches!(s.as_str(), "track" | "album" | "playlist" | "artist"))?;
    let id = segs.get(i + 1)?;
    if !valid_id(id) { return None; }
    Some((segs[i].clone(), id.clone()))
}

// ------------------------------------------------------------------ access token (client credentials)
fn fetch_token(a: &ureq::Agent) -> Result<(String, Duration), String> {
    let id = env_trim("AW_TIDAL_CLIENT_ID").ok_or("tidal: AW_TIDAL_CLIENT_ID is not set")?;
    let secret = env_trim("AW_TIDAL_CLIENT_SECRET").ok_or("tidal: AW_TIDAL_CLIENT_SECRET is not set")?;
    let basic = STANDARD.encode(format!("{id}:{secret}"));
    let res = a.post(TOKEN_URL)
        .set("Authorization", &format!("Basic {basic}"))
        .set("Content-Type", "application/x-www-form-urlencoded")
        .send_string("grant_type=client_credentials");
    let text = match res {
        Ok(r) => r.into_string().map_err(|e| format!("tidal: unreadable login answer ({e})"))?,
        Err(ureq::Error::Status(c, _)) if c == 400 || c == 401 || c == 403 => {
            return Err("tidal: the client ID / secret were rejected (check AW_TIDAL_CLIENT_ID and AW_TIDAL_CLIENT_SECRET)".to_string());
        }
        Err(ureq::Error::Status(c, _)) => return Err(format!("tidal: login answered HTTP {c}")),
        Err(ureq::Error::Transport(t)) => return Err(format!("tidal: login failed ({})", t.kind())),
    };
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("tidal: login answer is not JSON ({e})"))?;
    let token = v["access_token"].as_str().ok_or("tidal: the login answer has no access_token")?.to_string();
    let secs = v["expires_in"].as_u64().unwrap_or(3600);
    Ok((token, Duration::from_secs(secs.saturating_sub(120).max(60))))
}

fn token(a: &ureq::Agent, force: bool) -> Result<String, String> {
    if !force {
        if let Ok(g) = TOKEN.lock() {
            if let Some((t, until)) = g.as_ref() {
                if Instant::now() < *until { return Ok(t.clone()); }
            }
        }
    }
    let (t, life) = fetch_token(a)?;
    if let Ok(mut g) = TOKEN.lock() { *g = Some((t.clone(), Instant::now() + life)); }
    Ok(t)
}

/// GET {API}{path} with the bearer token; a 401 gets one new token and one more try
fn api(a: &ureq::Agent, path: &str) -> Result<Value, String> {
    for attempt in 0..2 {
        let t = token(a, attempt == 1)?;
        let auth = format!("Bearer {t}");
        match get_json_with(a, &format!("{API}{path}"), &[("Authorization", auth.as_str()), ("Accept", "application/vnd.api+json")]) {
            Ok(v) => return Ok(v),
            Err(e) if attempt == 0 && e.contains("HTTP 401") => continue,
            Err(e) if e.contains("HTTP 404") => return Err("tidal: not found (or not available in this country)".to_string()),
            Err(e) => return Err(format!("tidal: {e}")),
        }
    }
    Err("tidal: request failed".to_string())
}

// ------------------------------------------------------------------ JSON:API reading
/// "PT3M45S" / "PT1H2M3.5S" / "PT45S" -> milliseconds
pub fn iso_duration_ms(s: &str) -> Option<u64> {
    let rest = s.trim().strip_prefix("PT")?;
    let mut total = 0f64;
    let mut num = String::new();
    for c in rest.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
        } else {
            let n: f64 = num.parse().ok()?;
            num.clear();
            match c {
                'H' => total += n * 3600.0,
                'M' => total += n * 60.0,
                'S' => total += n,
                _ => return None,
            }
        }
    }
    if !num.is_empty() { return None; }
    if total <= 0.0 { None } else { Some((total * 1000.0).round() as u64) }
}

/// ("type", "id") -> the resource in `included`
fn index_included(v: &Value) -> HashMap<(String, String), &Value> {
    let mut m = HashMap::new();
    for r in v["included"].as_array().into_iter().flatten() {
        if let (Some(t), Some(i)) = (r["type"].as_str(), r["id"].as_str()) {
            m.insert((t.to_string(), i.to_string()), r);
        }
    }
    m
}

/// ids in a relationship (or a relationship endpoint answer), tracks only
fn relationship_ids(rel: &Value, kind: &str) -> Vec<String> {
    rel["data"].as_array().into_iter().flatten()
        .filter(|r| r["type"].as_str() == Some(kind))
        .filter_map(|r| r["id"].as_str().map(|s| s.to_string()))
        .collect()
}

/// the largest image link of a resource's attributes (`imageLinks` is a list of {href, meta: {width, height}})
fn best_image(attrs: &Value) -> Option<String> {
    let links = attrs["imageLinks"].as_array()?;
    links.iter()
        .filter_map(|l| {
            let href = l["href"].as_str()?;
            if !href.starts_with("https://") { return None; }
            Some((l["meta"]["width"].as_u64().unwrap_or(0), href.to_string()))
        })
        .max_by_key(|(w, _)| *w)
        .map(|(_, h)| h)
}

fn first_non_empty(a: Option<&str>) -> Option<&str> { a.map(|s| s.trim()).filter(|s| !s.is_empty()) }

/// Lavalink track from one TIDAL track resource and the `included` index of the same answer
fn build_track(t: &Value, inc: &HashMap<(String, String), &Value>) -> Option<Value> {
    let id = t["id"].as_str()?;
    if !valid_id(id) { return None; }
    let at = &t["attributes"];
    let base = first_non_empty(at["title"].as_str())?;
    let title = match first_non_empty(at["version"].as_str()) {
        Some(v) => format!("{base} ({v})"),
        None => base.to_string(),
    };
    let ms = iso_duration_ms(at["duration"].as_str()?)?;

    let artist_ids = relationship_ids(&t["relationships"]["artists"], "artists");
    let names: Vec<String> = artist_ids.iter()
        .filter_map(|a| inc.get(&("artists".to_string(), a.clone())))
        .filter_map(|r| first_non_empty(r["attributes"]["name"].as_str()).map(|s| s.to_string()))
        .collect();
    let author = if names.is_empty() { "Unknown".to_string() } else { names.join(", ") };

    let artwork = relationship_ids(&t["relationships"]["albums"], "albums").iter()
        .filter_map(|a| inc.get(&("albums".to_string(), a.clone())))
        .find_map(|r| best_image(&r["attributes"]));

    let play = resolve::play_url(SRC, &title, &author, ms);
    let info = json!({
        "identifier": id, "isSeekable": true, "author": author, "length": ms,
        "isStream": false, "position": 0, "title": title, "uri": format!("https://tidal.com/track/{id}"),
        "artworkUrl": artwork, "isrc": first_non_empty(at["isrc"].as_str()), "sourceName": SRC,
        "aw": {"src": SRC, "play": play, "via": "soundcloud"}
    });
    Some(crate::make_track(info, json!({})))
}

fn tracks_from_answer(v: &Value) -> Vec<Value> {
    let inc = index_included(v);
    match &v["data"] {
        Value::Array(a) => a.iter().filter(|t| t["type"].as_str() == Some("tracks")).filter_map(|t| build_track(t, &inc)).collect(),
        one @ Value::Object(_) => build_track(one, &inc).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// tracks for a list of ids, in the same order (one request, up to 30 ids)
fn tracks_by_ids(a: &ureq::Agent, ids: &[String], cc: &str) -> Result<Vec<Value>, String> {
    let ids: Vec<&String> = ids.iter().filter(|i| valid_id(i)).take(30).collect();
    if ids.is_empty() { return Ok(Vec::new()); }
    let list = ids.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(",");
    let v = api(a, &format!("/tracks?countryCode={cc}&filter%5Bid%5D={list}&include=artists,albums"))?;
    let mut by_id: HashMap<String, Value> = HashMap::new();
    let inc = index_included(&v);
    for t in v["data"].as_array().into_iter().flatten() {
        if let (Some(id), Some(track)) = (t["id"].as_str(), build_track(t, &inc)) { by_id.insert(id.to_string(), track); }
    }
    Ok(ids.iter().filter_map(|i| by_id.get(i.as_str()).cloned()).collect())
}

// ------------------------------------------------------------------ loaders
fn track(a: &ureq::Agent, id: &str, cc: &str) -> Result<Loaded, String> {
    let v = api(a, &format!("/tracks/{id}?countryCode={cc}&include=artists,albums"))?;
    tracks_from_answer(&v).into_iter().next().map(Loaded::Track).ok_or_else(|| "tidal: track unavailable".to_string())
}

/// a collection: name from the resource itself, track ids from its relationship endpoint
fn collection(a: &ureq::Agent, kind: &str, id: &str, rel: &str, name_key: &str, cc: &str, fallback_name: &str) -> Result<Loaded, String> {
    let head = api(a, &format!("/{kind}/{id}?countryCode={cc}"))?;
    let name = first_non_empty(head["data"]["attributes"][name_key].as_str()).unwrap_or(fallback_name).to_string();
    let list = api(a, &format!("/{kind}/{id}/relationships/{rel}?countryCode={cc}"))?;
    let ids = relationship_ids(&list, "tracks");
    if ids.is_empty() { return Err(format!("tidal: the {fallback_name} has no tracks (or is private)")); }
    let tracks = tracks_by_ids(a, &ids, cc)?;
    if tracks.is_empty() { return Err(format!("tidal: none of the {fallback_name}'s tracks can be played in '{cc}'")); }
    Ok(Loaded::Playlist { name, tracks })
}

fn search(a: &ureq::Agent, q: &str, cc: &str) -> Result<Loaded, String> {
    if q.is_empty() { return Ok(Loaded::Empty); }
    let q: String = q.chars().take(200).collect();
    let list = api(a, &format!("/searchResults/{}/relationships/tracks?countryCode={cc}", sc::enc(&q)))?;
    let ids: Vec<String> = relationship_ids(&list, "tracks").into_iter().take(15).collect();
    Ok(Loaded::Search(tracks_by_ids(a, &ids, cc)?))
}

impl Plugin for Tidal {
    fn name(&self) -> &'static str { SRC }
    fn describes(&self) -> &'static str { "metadata via the official TIDAL API (needs a free developer app), audio from SoundCloud/Audius" }
    fn source_name(&self) -> &'static str { SRC }
    fn handles(&self, id: &str) -> bool { id.starts_with("tidalsearch:") || is_tidal(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        if let Some(p) = config_problem() {
            return Err(format!("tidal: {p}"));
        }
        let a = sc::new_agent(20);   // it also posts
        let cc = country();
        if let Some(q) = id.strip_prefix("tidalsearch:") { return search(&a, q.trim(), &cc); }
        let (kind, tid) = parse_ref(id).ok_or("tidal: unsupported link (tracks, albums, playlists and artists only)")?;
        match kind.as_str() {
            "track" => track(&a, &tid, &cc),
            "album" => collection(&a, "albums", &tid, "items", "title", &cc, "album"),
            "playlist" => collection(&a, "playlists", &tid, "items", "name", &cc, "playlist"),
            _ => collection(&a, "artists", &tid, "tracks", "name", &cc, "artist"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_answer() -> Value {
        json!({
            "data": {"id": "75413016", "type": "tracks",
                "attributes": {"title": "Song", "version": "Remastered", "duration": "PT3M45S", "isrc": "QMJMT1701237"},
                "relationships": {"artists": {"data": [{"id": "1", "type": "artists"}, {"id": "2", "type": "artists"}]},
                                  "albums": {"data": [{"id": "9", "type": "albums"}]}}},
            "included": [
                {"id": "1", "type": "artists", "attributes": {"name": "Main"}},
                {"id": "2", "type": "artists", "attributes": {"name": "Guest"}},
                {"id": "9", "type": "albums", "attributes": {"title": "Album", "imageLinks": [
                    {"href": "https://resources.tidal.com/s.jpg", "meta": {"width": 80, "height": 80}},
                    {"href": "https://resources.tidal.com/l.jpg", "meta": {"width": 1280, "height": 1280}}]}}
            ]
        })
    }

    #[test]
    fn durations_are_read() {
        assert_eq!(iso_duration_ms("PT3M45S"), Some(225_000));
        assert_eq!(iso_duration_ms("PT1H2M3S"), Some(3_723_000));
        assert_eq!(iso_duration_ms("PT45S"), Some(45_000));
        assert_eq!(iso_duration_ms("PT3M45.5S"), Some(225_500));
        assert_eq!(iso_duration_ms("PT0S"), None);
        assert_eq!(iso_duration_ms("3:45"), None);
        assert_eq!(iso_duration_ms("PT3X"), None);
        assert_eq!(iso_duration_ms("PT30"), None);
    }

    #[test]
    fn links_are_read() {
        assert_eq!(parse_ref("https://tidal.com/browse/track/75413016/u"), Some(("track".to_string(), "75413016".to_string())));
        assert_eq!(parse_ref("https://listen.tidal.com/album/1550545"), Some(("album".to_string(), "1550545".to_string())));
        assert_eq!(parse_ref("https://tidal.com/playlist/abd35446-6a67-4f2b-9f92-0636742c63cb"),
                   Some(("playlist".to_string(), "abd35446-6a67-4f2b-9f92-0636742c63cb".to_string())));
        assert_eq!(parse_ref("https://tidal.com/artist/8847?x=1"), Some(("artist".to_string(), "8847".to_string())));
        assert_eq!(parse_ref("https://tidal.com/track/a b"), None);
        assert_eq!(parse_ref("https://tidal.com/mix/abc"), None);
    }

    #[test]
    fn only_tidal_hosts_are_handled() {
        let p = Tidal;
        assert!(p.handles("https://tidal.com/track/1"));
        assert!(p.handles("https://listen.tidal.com/track/1"));
        assert!(p.handles("tidalsearch:daft punk"));
        assert!(!p.handles("https://tidal.com@evil.example/track/1"));
        assert!(!p.handles("https://nottidal.com/track/1"));
    }

    #[test]
    fn a_track_is_built_from_a_json_api_answer() {
        let v = sample_answer();
        let tracks = tracks_from_answer(&v);
        assert_eq!(tracks.len(), 1);
        let t = &tracks[0];
        assert_eq!(t["info"]["title"], "Song (Remastered)");
        assert_eq!(t["info"]["author"], "Main, Guest");
        assert_eq!(t["info"]["length"], 225_000);
        assert_eq!(t["info"]["uri"], "https://tidal.com/track/75413016");
        assert_eq!(t["info"]["isrc"], "QMJMT1701237");
        assert_eq!(t["info"]["artworkUrl"], "https://resources.tidal.com/l.jpg");
        assert_eq!(t["info"]["sourceName"], "tidal");
    }

    #[test]
    fn broken_resources_are_skipped_not_fatal() {
        let inc = HashMap::new();
        assert!(build_track(&json!({"id": "1", "attributes": {"title": "x"}}), &inc).is_none(), "no duration");
        assert!(build_track(&json!({"id": "1", "attributes": {"title": " ", "duration": "PT1M"}}), &inc).is_none(), "no title");
        assert!(build_track(&json!({"id": "a/b", "attributes": {"title": "x", "duration": "PT1M"}}), &inc).is_none(), "bad id");
        let t = build_track(&json!({"id": "1", "attributes": {"title": "x", "duration": "PT1M"}}), &inc).unwrap();
        assert_eq!(t["info"]["author"], "Unknown");
        assert!(tracks_from_answer(&json!({})).is_empty());
    }

    #[test]
    fn relationship_ids_keep_only_the_wanted_type() {
        let rel = json!({"data": [{"id": "1", "type": "tracks"}, {"id": "2", "type": "videos"}, {"id": "3", "type": "tracks"}]});
        assert_eq!(relationship_ids(&rel, "tracks"), vec!["1".to_string(), "3".to_string()]);
        assert!(relationship_ids(&json!({}), "tracks").is_empty());
    }

    #[test]
    fn a_missing_login_is_explained() {
        // the test environment has no TIDAL credentials
        if std::env::var("AW_TIDAL_CLIENT_ID").is_err() {
            let e = Tidal.load("https://tidal.com/track/1").err().unwrap_or_default();
            assert!(e.contains("AW_TIDAL_CLIENT_ID"), "{e}");
        }
    }
}
