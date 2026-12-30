//! Apple Music: metadata only (title, artist, length, cover). Audio is matched on SoundCloud.
//! Songs, albums and artists use Apple's public iTunes lookup/search API (no key). Playlists read the public playlist page,
//! then look every song up through the same API. Search: `amsearch:` (storefront: AW_APPLE_COUNTRY, default us).
//! Stability: the page URL is rebuilt from checked path parts (never the raw user text), and a playlist still loads
//! when one of its lookup batches fails.
use super::util::{get, get_json, heard_track, path_segments, query_param, Meta};
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::Value;
use std::collections::HashMap;

pub struct AppleMusic;

const ARTIST_SONGS: usize = 25;

fn is_apple(id: &str) -> bool {
    match sc::host_of(id) {
        Some(h) => h == "music.apple.com" || h == "itunes.apple.com" || h == "embed.music.apple.com" || h == "geo.music.apple.com",
        None => false,
    }
}

fn numeric(s: &str) -> bool { !s.is_empty() && s.len() <= 20 && s.chars().all(|c| c.is_ascii_digit()) }

/// Apple's own limit; without it an album ends after 50 songs
const ALBUM_SONGS: usize = 200;

/// the number at the end of a link; iTunes links write "id617154241"
fn id_of(last: &str) -> &str { last.strip_prefix("id").filter(|n| numeric(n)).unwrap_or(last) }

/// a URL path part we are willing to put into a request (letters, digits, - . _ ~ and %XX escapes). A Thai letter takes
/// nine characters there, and names have up to 255.
fn safe_segment(s: &str) -> bool {
    !s.is_empty() && s.len() <= 2400 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~' | '%'))
}

/// two-letter storefront code, lowercase; anything else becomes "us"
fn storefront(s: &str) -> String {
    let t = s.trim();
    if t.len() == 2 && t.chars().all(|c| c.is_ascii_alphabetic()) { t.to_ascii_lowercase() } else { "us".to_string() }
}

fn song_meta(r: &Value) -> Option<Meta> {
    if r["wrapperType"] != "track" || r["kind"] != "song" { return None; }
    let title = r["trackName"].as_str()?.to_string();
    Some(Meta {
        identifier: r["trackId"].as_u64().map(|n| n.to_string()).unwrap_or_default(),
        title,
        author: r["artistName"].as_str().unwrap_or("Unknown").to_string(),
        length_ms: r["trackTimeMillis"].as_u64().unwrap_or(0),
        uri: r["trackViewUrl"].as_str().unwrap_or("").replace("&uo=4", "").replace("?uo=4", ""),
        artwork: r["artworkUrl100"].as_str().map(|s| s.replace("100x100bb", "600x600bb")),
        isrc: None,
    })
}

fn tracks_from(v: &Value) -> Vec<Value> {
    v["results"].as_array().map(|a| a.iter().filter_map(|r| Some(heard_track("applemusic", &song_meta(r)?, r["previewUrl"].as_str()))).collect()).unwrap_or_default()
}

fn lookup(a: &ureq::Agent, ids: &str, cc: &str, songs: bool) -> Result<Value, String> {
    if !ids.split(',').all(numeric) { return Err("apple music: bad id".into()); }
    let extra = if songs { format!("&entity=song&limit={ALBUM_SONGS}") } else { String::new() };
    get_json(a, &format!("https://itunes.apple.com/lookup?id={ids}&country={cc}{extra}"))
}

fn track_by_id(a: &ureq::Agent, id: &str, cc: &str) -> Result<Loaded, String> {
    let v = lookup(a, id, cc, false)?;
    tracks_from(&v).into_iter().next().map(Loaded::Track)
        .ok_or_else(|| format!("apple music: song not found in the '{cc}' storefront"))
}

fn album(a: &ureq::Agent, id: &str, cc: &str) -> Result<Loaded, String> {
    let v = lookup(a, id, cc, true)?;
    let name = v["results"].as_array().and_then(|r| r.first()).and_then(|c| c["collectionName"].as_str()).unwrap_or("Apple Music album").to_string();
    let tracks = tracks_from(&v);
    if tracks.is_empty() { return Err(format!("apple music: album not found in the '{cc}' storefront")); }
    Ok(Loaded::Playlist { name, tracks })
}

/// the artist's songs in the order Apple's lookup gives them (its own ranking)
fn artist(a: &ureq::Agent, id: &str, cc: &str) -> Result<Loaded, String> {
    if !numeric(id) { return Err("apple music: bad id".into()); }
    let v = get_json(a, &format!("https://itunes.apple.com/lookup?id={id}&country={cc}&entity=song&limit={ARTIST_SONGS}"))?;
    let tracks = tracks_from(&v);
    if tracks.is_empty() { return Err(format!("apple music: no songs for this artist in the '{cc}' storefront")); }
    let who = v["results"].as_array().into_iter().flatten().find(|r| r["wrapperType"] == "artist")
        .and_then(|r| r["artistName"].as_str()).unwrap_or("Apple Music artist");
    Ok(Loaded::Playlist { name: format!("{who} - top songs"), tracks })
}

/// every <script type="application/ld+json"> block of a page
fn ld_blocks(html: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("application/ld+json") {
        let Some(after) = rest.get(i..) else { break };
        let Some(p) = after.find('>') else { break };
        let Some(body) = after.get(p + 1..) else { break };
        let Some(end) = body.find("</script>") else { break };
        if let Some(j) = body.get(..end).and_then(|t| serde_json::from_str::<Value>(t).ok()) { out.push(j); }
        rest = body.get(end..).unwrap_or("");
    }
    out
}

/// Playlists that people made themselves (`pl.u-...`) have no ld+json block; their songs are only in the
/// page's `serialized-server-data`. Returns the playlist name and its songs (only the track list, not the
/// recommendations further down the page).
fn server_data_playlist(html: &str) -> Option<(String, Vec<Meta>)> {
    let tag = html.find("id=\"serialized-server-data\"")?;
    let after = html.get(tag..)?;
    let body = after.get(after.find('>')? + 1..)?;
    let data: Value = serde_json::from_str(body.get(..body.find("</script>")?)?).ok()?;
    let pages = data.get("data").unwrap_or(&data);
    let sections = pages[0]["data"]["sections"].as_array()?;
    let mut name = "Apple Music playlist".to_string();
    let mut songs = Vec::new();
    for s in sections {
        let items = s["items"].as_array().map(Vec::as_slice).unwrap_or_default();
        if s["itemKind"] == "containerDetailHeaderLockup" {
            if let Some(t) = items.first().and_then(|i| i["title"].as_str()) { name = t.to_string(); }
        }
        if s["itemKind"] != "trackLockup" || !s["id"].as_str().is_some_and(|id| id.starts_with("track-list")) { continue; }
        songs.extend(items.iter().filter_map(server_data_song));
    }
    (!songs.is_empty()).then_some((name, songs))
}

fn server_data_song(i: &Value) -> Option<Meta> {
    let d = &i["contentDescriptor"];
    if d["kind"] != "song" { return None; }
    let id = d["identifiers"]["storeAdamID"].as_str().filter(|id| numeric(id))?;
    let artwork = i["artwork"]["dictionary"]["url"].as_str()
        .map(|u| u.replace("{w}", "600").replace("{h}", "600").replace("{f}", "jpg"));
    Some(Meta {
        identifier: id.to_string(),
        title: i["title"].as_str().filter(|t| !t.is_empty())?.to_string(),
        author: i["artistName"].as_str().or_else(|| i["subtitleLinks"][0]["title"].as_str()).unwrap_or("Unknown").to_string(),
        length_ms: i["duration"].as_u64().unwrap_or(0),
        uri: d["url"].as_str().unwrap_or("").to_string(),
        artwork,
        isrc: None,
    })
}

/// The previews of songs that a page lists without them. They only help to find the audio: without an answer the list is as good.
fn previews_of(a: &ureq::Agent, songs: &[Meta], cc: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for part in songs.chunks(100) {
        let ids: Vec<&str> = part.iter().map(|m| m.identifier.as_str()).collect();
        match lookup(a, &ids.join(","), cc, false) {
            Ok(v) => out.extend(v["results"].as_array().into_iter().flatten().filter_map(|r| Some((r["trackId"].as_u64()?.to_string(), r["previewUrl"].as_str()?.to_string())))),
            Err(e) => { tracing::debug!("apple music: no previews: {e}"); break }
        }
    }
    out
}

/// `page_url` must already be a checked https://music.apple.com/... URL (see `load`)
fn playlist(a: &ureq::Agent, page_url: &str, cc: &str) -> Result<Loaded, String> {
    let html = get(a, page_url, &[("Accept-Language", "en-US,en;q=0.9")])?;
    let Some(block) = ld_blocks(&html).into_iter().find(|b| b["@type"] == "MusicPlaylist") else {
        let (name, songs) = server_data_playlist(&html)
            .ok_or("apple music: playlist page not readable (not shared publicly, empty, or the layout changed)")?;
        let songs = &songs[..songs.len().min(300)];
        let previews = previews_of(a, songs, cc);
        let tracks = songs.iter().map(|m| heard_track("applemusic", m, previews.get(&m.identifier).map(String::as_str))).collect();
        return Ok(Loaded::Playlist { name, tracks });
    };
    let name = block["name"].as_str().unwrap_or("Apple Music playlist").to_string();
    let mut ids: Vec<String> = Vec::new();
    for t in block["track"].as_array().cloned().unwrap_or_default().iter().take(100) {
        let Some(u) = t["url"].as_str() else { continue };
        let id = query_param(u, "i").or_else(|| path_segments(u).last().cloned()).unwrap_or_default();
        if numeric(&id) { ids.push(id); }
    }
    if ids.is_empty() { return Err("apple music: no songs found in this playlist page".into()); }
    let mut by_id: HashMap<String, Value> = HashMap::new();
    let mut last_err: Option<String> = None;
    for chunk in ids.chunks(50) {
        // one failed batch must not throw away the batches that worked
        match lookup(a, &chunk.join(","), cc, false) {
            Ok(v) => {
                for r in v["results"].as_array().cloned().unwrap_or_default() {
                    if let Some(m) = song_meta(&r) { let tv = heard_track("applemusic", &m, r["previewUrl"].as_str()); by_id.insert(m.identifier.clone(), tv); }
                }
            }
            Err(e) => last_err = Some(e),
        }
    }
    let tracks: Vec<Value> = ids.iter().filter_map(|i| by_id.get(i).cloned()).collect();
    if tracks.is_empty() {
        return Err(last_err.unwrap_or_else(|| format!("apple music: songs not found in the '{cc}' storefront")));
    }
    Ok(Loaded::Playlist { name, tracks })
}

impl Plugin for AppleMusic {
    fn name(&self) -> &'static str { "applemusic" }
    fn describes(&self) -> &'static str { "metadata only (songs, albums, playlists, artists, amsearch:), audio from SoundCloud" }
    fn source_name(&self) -> &'static str { "applemusic" }
    fn handles(&self, id: &str) -> bool { id.starts_with("amsearch:") || is_apple(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        let a = sc::agent();
        if let Some(q) = id.strip_prefix("amsearch:") {
            let q = q.trim();
            if q.is_empty() { return Ok(Loaded::Empty); }
            let cc = storefront(&std::env::var("AW_APPLE_COUNTRY").unwrap_or_else(|_| "us".into()));
            let v = get_json(&a, &format!("https://itunes.apple.com/search?term={}&entity=song&limit=15&country={}", sc::enc(q), sc::enc(&cc)))?;
            return Ok(Loaded::Search(tracks_from(&v)));
        }
        let segs = path_segments(id);
        if segs.len() > 8 || segs.iter().any(|s| !safe_segment(s)) {
            return Err("apple music: link has unsupported characters or is too long".into());
        }
        let pos = segs.iter().position(|s| matches!(s.as_str(), "album" | "song" | "playlist" | "music-video" | "artist"))
            .ok_or("apple music: unsupported link (songs, albums, playlists and artists only)")?;
        let cc = if pos >= 1 && segs[0].len() == 2 && segs[0].chars().all(|c| c.is_ascii_alphabetic()) { segs[0].to_ascii_lowercase() } else { "us".to_string() };
        let last = segs.last().map(|s| id_of(s).to_string()).unwrap_or_default();
        match segs[pos].as_str() {
            "song" => track_by_id(&a, &last, &cc),
            "album" => match query_param(id, "i") {
                Some(t) => track_by_id(&a, &t, &cc),
                None => album(&a, &last, &cc),
            },
            "playlist" => playlist(&a, &format!("https://music.apple.com/{}", segs.join("/")), &cc),
            "artist" => artist(&a, &last, &cc),
            _ => Err("apple music: only songs, albums, playlists and artists are supported".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_path_parts_are_allowed() {
        assert!(safe_segment("pl.u-8aAVXv3tVxpX"));
        assert!(safe_segment("my%20playlist"));
        assert!(safe_segment(&"%E0%B8%81".repeat(255)), "a long Thai name");
        assert!(!safe_segment("a@evil.example"));
        assert!(!safe_segment("a b"));
        assert!(!safe_segment(""));
    }

    #[test]
    fn links_of_itunes_and_of_websites() {
        assert_eq!([id_of("id617154241"), id_of("617154241"), id_of("idol"), id_of("id")], ["617154241", "617154241", "idol", "id"]);
        for u in ["https://geo.music.apple.com/us/album/_/1440857781", "https://itunes.apple.com/us/album/id617154241"] { assert!(AppleMusic.handles(u), "{u}"); }
    }

    #[test]
    fn storefront_is_two_letters_or_us() {
        assert_eq!(storefront("TH"), "th");
        assert_eq!(storefront("../x"), "us");
        assert_eq!(storefront(""), "us");
    }

    #[test]
    fn user_playlists_are_read_from_the_server_data() {
        let song = |id: &str, kind: &str| serde_json::json!({"title": "Song", "artistName": "Artist", "duration": 1000,
            "contentDescriptor": {"kind": kind, "identifiers": {"storeAdamID": id}, "url": "https://music.apple.com/th/album/x/1?i=2"},
            "artwork": {"dictionary": {"url": "https://example.invalid/{w}x{h}bb.{f}"}}});
        let data = serde_json::json!({"data": [{"data": {"sections": [
            {"itemKind": "containerDetailHeaderLockup", "id": "playlist-detail-header", "items": [{"title": "Mine"}]},
            {"itemKind": "trackLockup", "id": "track-list - pl.u-x", "items": [song("2", "song"), song("3", "musicVideo"), song("bad", "song")]},
            {"itemKind": "trackLockup", "id": "recommended", "items": [song("4", "song")]}]}}]});
        let html = format!("<script type=\"application/json\" id=\"serialized-server-data\">{data}</script>");
        let (name, songs) = server_data_playlist(&html).unwrap();
        assert_eq!((name.as_str(), songs.len()), ("Mine", 1));
        assert_eq!((songs[0].identifier.as_str(), songs[0].author.as_str()), ("2", "Artist"));
        assert_eq!(songs[0].artwork.as_deref(), Some("https://example.invalid/600x600bb.jpg"));
        assert!(server_data_playlist("<html></html>").is_none());
    }

    #[test]
    fn only_apple_hosts_are_handled() {
        let p = AppleMusic;
        assert!(p.handles("https://music.apple.com/us/album/x/123"));
        assert!(!p.handles("https://music.apple.com@evil.example/us/album/x/123"));
        assert!(!p.handles("https://evil.example/music.apple.com"));
    }
}
