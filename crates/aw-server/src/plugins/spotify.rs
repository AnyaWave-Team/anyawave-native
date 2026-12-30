//! Spotify: metadata only (title, artists, length, cover). Audio is matched on SoundCloud.
//! Spotify's official API now needs a Premium developer account and removed ISRC, so this reads the public embed
//! page of each item (no login, no key). Limits: playlists and albums show their first ~50 tracks, artists their top
//! tracks. Unofficial: it can break if Spotify changes the embed page.
//! Search (`spsearch:`) is the one thing that needs the official API: set AW_SPOTIFY_CLIENT_ID and
//! AW_SPOTIFY_CLIENT_SECRET (developer.spotify.com/dashboard; Spotify asks the app owner for Premium) and
//! optionally AW_SPOTIFY_MARKET (2 letters, default US). It returns at most 10 tracks. Links never need the keys.
//! Without the keys Deezer's public catalogue answers `spsearch:` (AW_SP_SEARCH_FALLBACK=off turns that off).
use super::util::{get, heard_track, meta_track, path_segments, Meta};
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::Value;
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

pub struct Spotify;

const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
const SEARCH_URL: &str = "https://api.spotify.com/v1/search";
/// the most the search endpoint gives in one answer
const SEARCH_LIMIT: usize = 10;
static TOKEN: Mutex<Option<(String, Instant)>> = Mutex::new(None);

fn ok_ref(t: &str, i: &str) -> Option<(String, String)> {
    if matches!(t, "track" | "album" | "playlist" | "artist") && !i.is_empty() && i.chars().all(|c| c.is_ascii_alphanumeric()) {
        Some((t.to_string(), i.to_string()))
    } else {
        None
    }
}

/// what the app shares: it redirects to the real page
fn is_short(id: &str) -> bool { sc::host_of(id).is_some_and(|h| h == "spotify.link" || h == "spotify.app.link") }

fn resolve_short(a: &ureq::Agent, url: &str) -> Result<String, String> {
    let u = if url.starts_with("http://") || url.starts_with("https://") { url.to_string() } else { format!("https://{url}") };
    let r = a.get(&u).call().map_err(|e| match e {
        ureq::Error::Status(c, _) => format!("spotify: the share link answered HTTP {c}"),
        ureq::Error::Transport(t) => format!("spotify: the share link could not be opened ({})", t.kind()),
    })?;
    let to = r.get_url().to_string();
    if parse_ref(&to).is_some() { return Ok(to); }
    sc::body_text(r).ok().and_then(|page| link_in(&page)).ok_or_else(|| "spotify: the share link does not lead to a track, album, playlist or artist".to_string())
}

/// Not everybody is redirected: some get a page with the real link in it.
fn link_in(page: &str) -> Option<String> {
    page.match_indices("https://open.spotify.com/").find_map(|(i, _)| {
        let u = page[i..].split(['"', '\'', '<', '>', '?', '&', '\\', ' ']).next()?;
        parse_ref(u).map(|_| u.to_string())
    })
}

/// (type, id) from an open.spotify.com link or a spotify:type:id URI. Old playlists have their owner in front:
/// ".../user/<name>/playlist/<id>", "spotify:user:<name>:playlist:<id>"
fn parse_ref(id: &str) -> Option<(String, String)> {
    if let Some(rest) = id.strip_prefix("spotify:") {
        let parts: Vec<&str> = rest.split(':').collect();
        let parts = if parts[0] == "user" && parts.len() > 3 { &parts[2..] } else { &parts[..] };
        return ok_ref(parts[0], parts.get(1)?);
    }
    if sc::host_of(id)? != "open.spotify.com" { return None; }
    let segs = path_segments(id);
    let segs: Vec<&String> = segs.iter().filter(|s| !s.starts_with("intl-") && s.as_str() != "embed").collect();
    let segs = if segs.len() > 3 && segs[0] == "user" { &segs[2..] } else { &segs[..] };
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
    let from = |v: &Value| v.as_array().and_then(|s| s.iter().filter_map(|x| x["url"].as_str()).next_back()).map(|s| s.to_string());
    from(&e["coverArt"]["sources"]).or_else(|| from(&e["visualIdentity"]["image"]))
}

fn track_meta(t: &Value, sid: &str, cover: Option<String>) -> Option<Meta> {
    let title = pick(t, &["title", "name"])?;
    let author = { let a = artists_of(t); if a.is_empty() { "Unknown".to_string() } else { a } };
    Some(Meta {
        identifier: sid.to_string(), title, author,
        length_ms: ["duration", "durationMs", "duration_ms"].iter().find_map(|k| t[*k].as_u64()).unwrap_or(0),
        uri: format!("https://open.spotify.com/track/{sid}"),
        artwork: cover_of(t).or(cover), isrc: None,
    })
}

fn preview_of(t: &Value) -> Option<&str> { t["audioPreview"]["url"].as_str() }

// ------------------------------------------------------------------ search (official API, client credentials)
fn env_trim(name: &str) -> Option<String> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn has_keys() -> bool { env_trim("AW_SPOTIFY_CLIENT_ID").is_some() && env_trim("AW_SPOTIFY_CLIENT_SECRET").is_some() }

/// AW_SP_SEARCH_FALLBACK=off | none | 0 | false | no (default: on)
fn search_fallback() -> bool {
    !env_trim("AW_SP_SEARCH_FALLBACK").is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "off" | "none" | "0" | "false" | "no"))
}

/// a two-letter country code, uppercase; anything else becomes "US"
fn market(v: &str) -> String {
    if v.len() == 2 && v.chars().all(|x| x.is_ascii_alphabetic()) { v.to_ascii_uppercase() } else { "US".to_string() }
}

fn fetch_token(a: &ureq::Agent, id: &str, secret: &str) -> Result<(String, Duration), String> {
    let basic = STANDARD.encode(format!("{id}:{secret}"));
    let res = a.post(TOKEN_URL)
        .set("Authorization", &format!("Basic {basic}"))
        .set("Content-Type", "application/x-www-form-urlencoded")
        .send_string("grant_type=client_credentials");
    let text = match res {
        Ok(r) => r.into_string().map_err(|e| format!("spotify: unreadable login answer ({e})"))?,
        Err(ureq::Error::Status(400 | 401 | 403, _)) => {
            return Err("spotify: the client ID / secret were rejected (check AW_SPOTIFY_CLIENT_ID and AW_SPOTIFY_CLIENT_SECRET)".into());
        }
        Err(ureq::Error::Status(c, _)) => return Err(format!("spotify: login answered HTTP {c}")),
        Err(ureq::Error::Transport(t)) => return Err(format!("spotify: login failed ({})", t.kind())),
    };
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("spotify: login answer is not JSON ({e})"))?;
    let token = v["access_token"].as_str().ok_or("spotify: the login answer has no access_token")?.to_string();
    let secs = v["expires_in"].as_u64().unwrap_or(3600);
    Ok((token, Duration::from_secs(secs.saturating_sub(120).max(60))))
}

fn token(a: &ureq::Agent, force: bool) -> Result<String, String> {
    let (Some(id), Some(secret)) = (env_trim("AW_SPOTIFY_CLIENT_ID"), env_trim("AW_SPOTIFY_CLIENT_SECRET")) else {
        return Err("spotify: search needs AW_SPOTIFY_CLIENT_ID and AW_SPOTIFY_CLIENT_SECRET (developer.spotify.com/dashboard). Links work without them; or use scsearch: / ytsearch:".into());
    };
    if !force {
        if let Ok(g) = TOKEN.lock() {
            if let Some((t, until)) = g.as_ref() {
                if Instant::now() < *until { return Ok(t.clone()); }
            }
        }
    }
    let (t, life) = fetch_token(a, &id, &secret)?;
    if let Ok(mut g) = TOKEN.lock() { *g = Some((t.clone(), Instant::now() + life)); }
    Ok(t)
}

/// the tracks of a /v1/search answer
fn search_tracks(v: &Value) -> Vec<Value> {
    v["tracks"]["items"].as_array().into_iter().flatten()
        .filter_map(|t| {
            let (_, sid) = ok_ref("track", t["id"].as_str()?)?;
            // the API lists the largest cover first
            let cover = t["album"]["images"][0]["url"].as_str().map(|s| s.to_string());
            let mut m = track_meta(t, &sid, cover)?;
            m.isrc = t["external_ids"]["isrc"].as_str().map(|s| s.to_string());
            Some(meta_track("spotify", &m))
        })
        .take(SEARCH_LIMIT)
        .collect()
}

/// a 401 gets one new token and one more try
fn search(a: &ureq::Agent, query: &str) -> Result<Loaded, String> {
    if query.is_empty() { return Ok(Loaded::Empty); }
    let url = format!("{SEARCH_URL}?type=track&limit={SEARCH_LIMIT}&market={}&q={}",
        market(&env_trim("AW_SPOTIFY_MARKET").unwrap_or_default()), sc::enc(query));
    let mut attempt = 0;
    loop {
        let auth = format!("Bearer {}", token(a, attempt > 0)?);
        match get(a, &url, &[("Authorization", auth.as_str())]) {
            Ok(text) => {
                let v: Value = serde_json::from_str(&text).map_err(|e| format!("spotify: search answer is not JSON ({e})"))?;
                return Ok(Loaded::Search(search_tracks(&v)));
            }
            Err(e) if attempt == 0 && e.contains("HTTP 401") => attempt += 1,
            Err(e) if e.contains("HTTP 403") => return Err("spotify: search was refused (HTTP 403). Check that the app owner has Spotify Premium".into()),
            Err(e) => return Err(format!("spotify: {e}")),
        }
    }
}

impl Plugin for Spotify {
    fn name(&self) -> &'static str { "spotify" }
    fn describes(&self) -> &'static str { "metadata only (track / album / playlist / artist links, spsearch: through Deezer, or Spotify itself with API keys), audio from SoundCloud" }
    fn source_name(&self) -> &'static str { "spotify" }
    fn handles(&self, id: &str) -> bool {
        id.starts_with("spsearch:") || id.starts_with("spotify:") || is_short(id) || sc::host_of(id).map(|h| h == "open.spotify.com").unwrap_or(false)
    }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        if let Some(q) = id.strip_prefix("spsearch:") {
            if !has_keys() && search_fallback() { return super::deezer::search(&sc::agent(), q.trim()); }
            return search(&sc::new_agent(20), q.trim());
        }
        let long = if is_short(id) { resolve_short(&sc::agent(), id)? } else { id.to_string() };
        let (kind, sid) = parse_ref(&long).ok_or("spotify: unsupported link (tracks, albums, playlists and artists only)")?;
        let a = sc::new_agent(20);   // it also posts
        let html = get(&a, &format!("https://open.spotify.com/embed/{kind}/{sid}"), &[("Accept-Language", "en-US,en;q=0.9")])?;
        let data = next_data(&html).ok_or("spotify: embed page not readable (layout changed or blocked)")?;
        let e = &data["props"]["pageProps"]["state"]["data"]["entity"];
        if e.is_null() { return Err("spotify: item not found or not public".into()); }

        if kind == "track" {
            let m = track_meta(e, &sid, None).ok_or("spotify: track data missing")?;
            return Ok(Loaded::Track(heard_track("spotify", &m, preview_of(e))));
        }
        let list = e["trackList"].as_array().ok_or("spotify: track list missing (layout changed?)")?;
        let cover = cover_of(e);
        let mut tracks: Vec<Value> = Vec::new();
        for t in list {
            let tid = t["uri"].as_str().and_then(|u| u.rsplit(':').next()).unwrap_or("").to_string();
            if tid.is_empty() { continue; }
            if let Some(m) = track_meta(t, &tid, cover.clone()) { tracks.push(heard_track("spotify", &m, preview_of(t))); }
        }
        if tracks.is_empty() { return Err("spotify: no tracks found".into()); }
        let name = pick(e, &["name", "title"]).unwrap_or_else(|| "Spotify playlist".to_string());
        Ok(Loaded::Playlist { name, tracks })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn links_and_uris_are_read() {
        let want = Some(("track".to_string(), "4uLU6hMCjMI75M1A2tKUQC".to_string()));
        assert_eq!(parse_ref("https://open.spotify.com/intl-th/track/4uLU6hMCjMI75M1A2tKUQC?si=x"), want);
        assert_eq!(parse_ref("spotify:track:4uLU6hMCjMI75M1A2tKUQC"), want);
        assert_eq!(parse_ref("https://open.spotify.com/show/abc"), None);
        let list = Some(("playlist".to_string(), "37i9dQZF1DXcBWIGoYBM5M".to_string()));
        assert_eq!(parse_ref("https://open.spotify.com/user/spotify/playlist/37i9dQZF1DXcBWIGoYBM5M?si=x"), list);
        assert_eq!(parse_ref("spotify:user:spotify:playlist:37i9dQZF1DXcBWIGoYBM5M"), list);
        for u in ["https://open.spotify.com/user/spotify", "spotify:user:spotify", "spotify:", "https://spotify.link/AbCdEf"] { assert_eq!(parse_ref(u), None, "{u}"); }
        let page = "<a href=\"https://open.spotify.com/\">x</a> <meta content='https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC?si=x&amp;y'>";
        assert_eq!(link_in(page).as_deref(), Some("https://open.spotify.com/track/4uLU6hMCjMI75M1A2tKUQC"));
        assert_eq!(link_in("<p>https://open.spotify.com/show/abc</p>"), None);
        assert!(Spotify.handles("https://spotify.link/AbCdEf") && !Spotify.handles("https://spotify.link.evil.example/AbCdEf"));
        assert_eq!(parse_ref("https://example.com/track/abc"), None);
    }

    #[test]
    fn a_search_answer_becomes_tracks() {
        let v = json!({"tracks":{"items":[
            {"id":"abc123","name":"Song","duration_ms":200000,"artists":[{"name":"A"},{"name":"B"}],
             "album":{"images":[{"url":"https://i.example/big"},{"url":"https://i.example/small"}]},
             "external_ids":{"isrc":"USAAA0000001"}},
            {"id":"../x","name":"bad id"},
            null]}});
        let t = search_tracks(&v);
        assert_eq!(t.len(), 1);
        let info = &t[0]["info"];
        assert_eq!(info["title"], "Song");
        assert_eq!(info["author"], "A, B");
        assert_eq!(info["length"], 200000);
        assert_eq!(info["artworkUrl"], "https://i.example/big");
        assert_eq!(info["isrc"], "USAAA0000001");
        assert_eq!(info["uri"], "https://open.spotify.com/track/abc123");
        assert!(search_tracks(&json!({})).is_empty());
    }

    #[test]
    fn market_is_two_letters() {
        assert_eq!(market("th"), "TH");
        assert_eq!(market(""), "US");
        assert_eq!(market("t&"), "US");
    }
}
