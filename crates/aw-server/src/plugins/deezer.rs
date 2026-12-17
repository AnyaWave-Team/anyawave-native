//! Deezer: metadata (title, artist, length, cover, ISRC) from Deezer's public API (no key, no login).
//! Audio: Deezer's full-length streams are encrypted and need an account to decrypt, so this plugin does not
//! play them. Like Spotify and Apple Music, each track keeps its Deezer title, artist and cover and the audio is
//! matched when it is played (SoundCloud first, then Audius, see resolve.rs).
//! Optional: AW_DEEZER_PREVIEW_FALLBACK=on makes a track play Deezer's free 30 s preview when no full-length match
//! can be found (default: off, so a song never silently turns into a 30 s clip).
//! Links: track, album, playlist and artist (top tracks) links of deezer.com and the share links link.deezer.com /
//! deezer.page.link / dzr.page.link. Search: `dzsearch:`.
//! Deezer allows about 50 requests per 5 seconds per IP; a "quota" answer is retried once.
use super::util::{get_json, path_segments};
use super::{resolve, Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};
use std::{sync::OnceLock, time::Duration};

pub struct Deezer;

const API: &str = "https://api.deezer.com";
const SRC: &str = "deezer";

/// AW_DEEZER_PREVIEW_FALLBACK=on | true | 1 | yes
fn preview_fallback() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("AW_DEEZER_PREVIEW_FALLBACK") {
        Ok(v) => matches!(v.trim().to_ascii_lowercase().as_str(), "on" | "true" | "1" | "yes"),
        Err(_) => false,
    })
}

fn numeric(s: &str) -> bool { !s.is_empty() && s.len() <= 20 && s.chars().all(|c| c.is_ascii_digit()) }

fn host_without_port(id: &str) -> String {
    sc::host_of(id).unwrap_or_default().split(':').next().unwrap_or("").to_string()
}

/// the three share-link hosts: they redirect to the real page
fn is_short(id: &str) -> bool {
    matches!(host_without_port(id).as_str(), "link.deezer.com" | "deezer.page.link" | "dzr.page.link")
}

fn is_deezer(id: &str) -> bool {
    let h = host_without_port(id);
    h == "deezer.com" || h.ends_with(".deezer.com") || h == "deezer.page.link" || h == "dzr.page.link"
}

/// ("track" | "album" | "playlist" | "artist", numeric id) from a deezer.com link like
/// https://www.deezer.com/en/track/3135556?utm_source=x
fn parse_ref(url: &str) -> Option<(String, String)> {
    let segs = path_segments(url);
    let i = segs.iter().position(|s| matches!(s.as_str(), "track" | "album" | "playlist" | "artist"))?;
    let id = segs.get(i + 1)?;
    if !numeric(id) { return None; }
    Some((segs[i].clone(), id.clone()))
}

fn resolve_short(a: &ureq::Agent, url: &str) -> Result<String, String> {
    let u = if url.starts_with("http://") || url.starts_with("https://") { url.to_string() } else { format!("https://{url}") };
    let r = a.get(&u).call().map_err(|e| match e {
        ureq::Error::Status(c, _) => format!("deezer: the share link answered HTTP {c}"),
        ureq::Error::Transport(t) => format!("deezer: the share link could not be opened ({})", t.kind()),
    })?;
    let fin = r.get_url().to_string();
    if is_deezer(&fin) && !is_short(&fin) && parse_ref(&fin).is_some() { Ok(fin) } else {
        Err("deezer: the share link does not lead to a track, album, playlist or artist".to_string())
    }
}

/// Deezer answers errors with HTTP 200 and {"error": {"type", "message", "code"}}
fn api_error(v: &Value) -> Option<String> {
    let e = v.get("error")?;
    let code = e["code"].as_u64().unwrap_or(0);
    let msg = e["message"].as_str().unwrap_or("error");
    Some(match code {
        800 => "deezer: not found (or not available)".to_string(),
        4 | 700 => "deezer: too many requests, try again in a few seconds".to_string(),
        _ => format!("deezer: {msg} (code {code})"),
    })
}

fn api(a: &ureq::Agent, path: &str) -> Result<Value, String> {
    for attempt in 0..2 {
        let v = get_json(a, &format!("{API}{path}"))?;
        match api_error(&v) {
            None => return Ok(v),
            Some(e) => {
                let busy = matches!(v["error"]["code"].as_u64(), Some(4) | Some(700));
                if busy && attempt == 0 { std::thread::sleep(Duration::from_millis(1200)); continue; }
                return Err(e);
            }
        }
    }
    Err("deezer: request failed".to_string())
}

fn non_empty(s: Option<&str>) -> Option<&str> { s.filter(|x| !x.is_empty()) }

/// Lavalink track from a Deezer track object. `cover` is used when the object has no album art (album listings).
fn build_track(t: &Value, cover: Option<&str>, with_preview: bool) -> Option<Value> {
    let id = t["id"].as_u64()?;
    let title = t["title"].as_str()?.trim();
    if title.is_empty() { return None; }
    let author = non_empty(t["artist"]["name"].as_str()).unwrap_or("Unknown");
    let secs = t["duration"].as_u64().unwrap_or(0);
    if secs == 0 { return None; }
    let uri = t["link"].as_str().map(|s| s.split('?').next().unwrap_or(s).to_string())
        .unwrap_or_else(|| format!("https://www.deezer.com/track/{id}"));
    let artwork = non_empty(t["album"]["cover_xl"].as_str()).or(non_empty(t["album"]["cover_big"].as_str())).or(cover);
    let preview = if with_preview {
        t["preview"].as_str().filter(|u| u.starts_with("https://") || u.starts_with("http://"))
    } else {
        None
    };
    let play = resolve::play_url_with_fallback(SRC, title, author, secs * 1000, preview);
    let info = json!({
        "identifier": id.to_string(), "isSeekable": true, "author": author, "length": secs * 1000,
        "isStream": false, "position": 0, "title": title, "uri": uri,
        "artworkUrl": artwork, "isrc": non_empty(t["isrc"].as_str()), "sourceName": SRC,
        "aw": {"src": SRC, "play": play, "via": "soundcloud"}
    });
    Some(crate::make_track(info, json!({})))
}

fn tracks_of(list: &Value, cover: Option<&str>) -> Vec<Value> {
    let with_preview = preview_fallback();
    list.as_array().map(|a| a.iter().filter_map(|t| build_track(t, cover, with_preview)).collect()).unwrap_or_default()
}

fn track(a: &ureq::Agent, id: &str) -> Result<Loaded, String> {
    let v = api(a, &format!("/track/{id}"))?;
    build_track(&v, None, preview_fallback()).map(Loaded::Track).ok_or_else(|| "deezer: track unavailable".to_string())
}

fn album(a: &ureq::Agent, id: &str) -> Result<Loaded, String> {
    let head = api(a, &format!("/album/{id}"))?;
    let name = head["title"].as_str().unwrap_or("Deezer album").to_string();
    let cover = non_empty(head["cover_xl"].as_str()).or(non_empty(head["cover_big"].as_str())).map(|s| s.to_string());
    let list = api(a, &format!("/album/{id}/tracks?limit=100"))?;
    let tracks = tracks_of(&list["data"], cover.as_deref());
    if tracks.is_empty() { return Err("deezer: the album has no playable tracks".to_string()); }
    Ok(Loaded::Playlist { name, tracks })
}

fn playlist(a: &ureq::Agent, id: &str) -> Result<Loaded, String> {
    let head = api(a, &format!("/playlist/{id}"))?;
    let name = head["title"].as_str().unwrap_or("Deezer playlist").to_string();
    let list = api(a, &format!("/playlist/{id}/tracks?limit=100"))?;
    let tracks = tracks_of(&list["data"], None);
    if tracks.is_empty() { return Err("deezer: the playlist is empty or private".to_string()); }
    Ok(Loaded::Playlist { name, tracks })
}

fn artist(a: &ureq::Agent, id: &str) -> Result<Loaded, String> {
    let head = api(a, &format!("/artist/{id}"))?;
    let who = head["name"].as_str().unwrap_or("Deezer artist");
    let list = api(a, &format!("/artist/{id}/top?limit=25"))?;
    let tracks = tracks_of(&list["data"], None);
    if tracks.is_empty() { return Err("deezer: no top tracks for this artist".to_string()); }
    Ok(Loaded::Playlist { name: format!("{who} - top tracks"), tracks })
}

fn search(a: &ureq::Agent, q: &str) -> Result<Loaded, String> {
    if q.is_empty() { return Ok(Loaded::Empty); }
    let q: String = q.chars().take(200).collect();
    let v = api(a, &format!("/search?q={}&limit=15", sc::enc(&q)))?;
    Ok(Loaded::Search(tracks_of(&v["data"], None)))
}

impl Plugin for Deezer {
    fn name(&self) -> &'static str { SRC }
    fn describes(&self) -> &'static str { "metadata (tracks, albums, playlists, artists, dzsearch:), audio from SoundCloud/Audius, optional 30 s preview fallback" }
    fn source_name(&self) -> &'static str { SRC }
    fn handles(&self, id: &str) -> bool { id.starts_with("dzsearch:") || is_deezer(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        let a = sc::agent();
        if let Some(q) = id.strip_prefix("dzsearch:") { return search(&a, q.trim()); }
        let url = if is_short(id) { resolve_short(&a, id)? } else { id.to_string() };
        let (kind, did) = parse_ref(&url).ok_or("deezer: unsupported link (tracks, albums, playlists and artists only)")?;
        match kind.as_str() {
            "track" => track(&a, &did),
            "album" => album(&a, &did),
            "playlist" => playlist(&a, &did),
            _ => artist(&a, &did),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::{STANDARD, STANDARD_NO_PAD}, Engine};

    fn info_of(track: &Value) -> Value {
        let raw = STANDARD.decode(track["encoded"].as_str().unwrap()).unwrap();
        serde_json::from_slice(&raw).unwrap()
    }

    fn sample() -> Value {
        json!({"id": 3135556, "title": "Harder, Better, Faster, Stronger", "duration": 224,
               "link": "https://www.deezer.com/track/3135556?utm_source=deezer", "isrc": "GBDUW0000059",
               "preview": "https://cdnt-preview.dzcdn.net/api/1/1/a.mp3",
               "artist": {"name": "Daft Punk"}, "album": {"title": "Discovery", "cover_xl": "https://cdn.example/xl.jpg"}})
    }

    #[test]
    fn links_are_read() {
        assert_eq!(parse_ref("https://www.deezer.com/en/track/3135556?utm_source=x"), Some(("track".to_string(), "3135556".to_string())));
        assert_eq!(parse_ref("https://deezer.com/album/302127"), Some(("album".to_string(), "302127".to_string())));
        assert_eq!(parse_ref("https://www.deezer.com/fr/playlist/908622995"), Some(("playlist".to_string(), "908622995".to_string())));
        assert_eq!(parse_ref("https://www.deezer.com/artist/27"), Some(("artist".to_string(), "27".to_string())));
        assert_eq!(parse_ref("https://www.deezer.com/track/abc"), None);
        assert_eq!(parse_ref("https://www.deezer.com/profile/5"), None);
    }

    #[test]
    fn only_deezer_hosts_are_handled() {
        let p = Deezer;
        assert!(p.handles("https://www.deezer.com/track/3135556"));
        assert!(p.handles("https://link.deezer.com/s/abc"));
        assert!(p.handles("dzsearch:daft punk"));
        assert!(!p.handles("https://www.deezer.com@evil.example/track/3135556"));
        assert!(!p.handles("https://notdeezer.com/track/3135556"));
        assert!(is_short("https://link.deezer.com/s/abc"));
        assert!(!is_short("https://www.deezer.com/track/1"));
    }

    #[test]
    fn deezer_errors_are_translated() {
        assert!(api_error(&json!({"data": []})).is_none());
        assert!(api_error(&json!({"error": {"type": "DataException", "message": "no data", "code": 800}})).unwrap().contains("not found"));
        assert!(api_error(&json!({"error": {"type": "Exception", "message": "Quota limit exceeded", "code": 4}})).unwrap().contains("too many requests"));
        assert!(api_error(&json!({"error": {"message": "boom", "code": 999}})).unwrap().contains("boom"));
    }

    #[test]
    fn a_track_keeps_its_deezer_data() {
        let t = build_track(&sample(), None, false).unwrap();
        assert_eq!(t["info"]["title"], "Harder, Better, Faster, Stronger");
        assert_eq!(t["info"]["author"], "Daft Punk");
        assert_eq!(t["info"]["length"], 224_000);
        assert_eq!(t["info"]["uri"], "https://www.deezer.com/track/3135556");
        assert_eq!(t["info"]["isrc"], "GBDUW0000059");
        assert_eq!(t["info"]["sourceName"], "deezer");
        assert_eq!(t["info"]["artworkUrl"], "https://cdn.example/xl.jpg");
    }

    #[test]
    fn the_preview_is_only_a_fallback_when_asked_for() {
        fn fallback_of(track: &Value) -> Option<String> {
            let info = info_of(track);
            let play = info["aw"]["play"].as_str().unwrap().strip_prefix(resolve::PREFIX).unwrap().to_string();
            let j: Value = serde_json::from_slice(&STANDARD_NO_PAD.decode(play).unwrap()).unwrap();
            j["f"].as_str().map(|s| s.to_string())
        }
        assert_eq!(fallback_of(&build_track(&sample(), None, false).unwrap()), None);
        assert_eq!(fallback_of(&build_track(&sample(), None, true).unwrap()).as_deref(), Some("https://cdnt-preview.dzcdn.net/api/1/1/a.mp3"));
        let mut odd = sample();
        odd["preview"] = json!("file:///etc/passwd");
        assert_eq!(fallback_of(&build_track(&odd, None, true).unwrap()), None, "only http(s) previews are accepted");
    }

    #[test]
    fn album_tracks_use_the_album_cover() {
        let mut t = sample();
        t["album"] = json!({});
        let b = build_track(&t, Some("https://cdn.example/album.jpg"), false).unwrap();
        assert_eq!(b["info"]["artworkUrl"], "https://cdn.example/album.jpg");
    }

    #[test]
    fn unusable_tracks_are_skipped() {
        let mut no_len = sample();
        no_len["duration"] = json!(0);
        assert!(build_track(&no_len, None, false).is_none());
        assert!(build_track(&json!({"id": 1, "title": "", "duration": 10}), None, false).is_none());
        assert!(build_track(&json!({"title": "x", "duration": 10}), None, false).is_none());
    }

    #[test]
    fn empty_search_is_empty() {
        let a = sc::agent();
        assert!(matches!(search(&a, ""), Ok(Loaded::Empty)));
    }
}
