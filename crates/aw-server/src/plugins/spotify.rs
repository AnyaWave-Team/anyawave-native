//! Spotify: metadata only (title, artists, length, cover). Audio is matched on SoundCloud.
//! Spotify's official API now needs a Premium developer account and removed ISRC, so this reads the public embed
//! page of each item (no login, no key). Limits: playlists and albums show their first ~50 tracks, artists their top
//! tracks, and there is no search. Unofficial: it can break if Spotify changes the embed page.
use super::util::{get, meta_track, path_segments, Meta};
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::Value;

pub struct Spotify;

fn ok_ref(t: &str, i: &str) -> Option<(String, String)> {
    if matches!(t, "track" | "album" | "playlist" | "artist") && !i.is_empty() && i.chars().all(|c| c.is_ascii_alphanumeric()) {
        Some((t.to_string(), i.to_string()))
    } else {
        None
    }
}

/// (type, id) from an open.spotify.com link or a spotify:type:id URI
fn parse_ref(id: &str) -> Option<(String, String)> {
    if let Some(rest) = id.strip_prefix("spotify:") {
        let mut it = rest.split(':');
        let t = it.next()?;
        let i = it.next()?;
        return ok_ref(t, i);
    }
    if sc::host_of(id)? != "open.spotify.com" { return None; }
    let segs = path_segments(id);
    let segs: Vec<&String> = segs.iter().filter(|s| !s.starts_with("intl-") && s.as_str() != "embed").collect();
    ok_ref(segs.first()?.as_str(), segs.get(1)?.as_str())
}

fn next_data(html: &str) -> Option<Value> {
    let i = html.find("id=\"__NEXT_DATA__\"")?;
    let rest = html.get(i..)?;
    let s = rest.find('>')? + 1;
    let body = rest.get(s..)?;
    let end = body.find("</script>")?;
    serde_json::from_str(body.get(..end)?).ok()
}

fn pick(e: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| e[*k].as_str().filter(|s| !s.is_empty()).map(|s| s.to_string()))
}

fn artists_of(e: &Value) -> String {
    let v: Vec<&str> = e["artists"].as_array().map(|a| a.iter().filter_map(|x| x["name"].as_str()).collect()).unwrap_or_default();
    if v.is_empty() { pick(e, &["subtitle"]).unwrap_or_default() } else { v.join(", ") }
}

fn cover_of(e: &Value) -> Option<String> {
    let from = |v: &Value| v.as_array().and_then(|s| s.iter().filter_map(|x| x["url"].as_str()).last()).map(|s| s.to_string());
    from(&e["coverArt"]["sources"]).or_else(|| from(&e["visualIdentity"]["image"]))
}

fn track_meta(t: &Value, sid: &str, cover: Option<String>) -> Option<Meta> {
    let title = pick(t, &["title", "name"])?;
    let author = { let a = artists_of(t); if a.is_empty() { "Unknown".to_string() } else { a } };
    Some(Meta {
        identifier: sid.to_string(), title, author,
        length_ms: t["duration"].as_u64().or_else(|| t["durationMs"].as_u64()).unwrap_or(0),
        uri: format!("https://open.spotify.com/track/{sid}"),
        artwork: cover_of(t).or(cover), isrc: None,
    })
}

impl Plugin for Spotify {
    fn name(&self) -> &'static str { "spotify" }
    fn describes(&self) -> &'static str { "metadata only (track / album / playlist / artist links), audio from SoundCloud" }
    fn source_name(&self) -> &'static str { "spotify" }
    fn handles(&self, id: &str) -> bool {
        id.starts_with("spsearch:") || id.starts_with("spotify:") || sc::host_of(id).map(|h| h == "open.spotify.com").unwrap_or(false)
    }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        if id.starts_with("spsearch:") {
            return Err("spotify: search is not available (no public API). Paste a Spotify link, or use scsearch: / ytsearch:".into());
        }
        let (kind, sid) = parse_ref(id).ok_or("spotify: unsupported link (tracks, albums, playlists and artists only)")?;
        let a = sc::agent();
        let html = get(&a, &format!("https://open.spotify.com/embed/{kind}/{sid}"), &[("Accept-Language", "en-US,en;q=0.9")])?;
        let data = next_data(&html).ok_or("spotify: embed page not readable (layout changed or blocked)")?;
        let e = &data["props"]["pageProps"]["state"]["data"]["entity"];
        if e.is_null() { return Err("spotify: item not found or not public".into()); }

        if kind == "track" {
            let m = track_meta(e, &sid, None).ok_or("spotify: track data missing")?;
            return Ok(Loaded::Track(meta_track("spotify", &m)));
        }
        let list = e["trackList"].as_array().ok_or("spotify: track list missing (layout changed?)")?;
        let cover = cover_of(e);
        let mut tracks: Vec<Value> = Vec::new();
        for t in list {
            let tid = t["uri"].as_str().and_then(|u| u.rsplit(':').next()).unwrap_or("").to_string();
            if tid.is_empty() { continue; }
            if let Some(m) = track_meta(t, &tid, cover.clone()) { tracks.push(meta_track("spotify", &m)); }
        }
        if tracks.is_empty() { return Err("spotify: no tracks found".into()); }
        let name = pick(e, &["name", "title"]).unwrap_or_else(|| "Spotify playlist".to_string());
        Ok(Loaded::Playlist { name, tracks })
    }
}
