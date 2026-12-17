//! JOOX: metadata only (title, artists, length, cover). Audio is matched when the track is played
//! (SoundCloud first, then Audius, see resolve.rs). JOOX's own streams need a JOOX account and are region locked,
//! so this plugin never plays them.
//! Uses the public web API behind joox.com (api-jooxtt.sanook.com, no key). Unofficial: it can change any time.
//! Links: single (song) links of joox.com, `share_song?songid=`, album and artist (top songs) links.
//! JOOX playlists have no public API, so playlist links answer with a clear message.
//! Search: `jooxsearch:`.
//! Settings: AW_JOOX_COUNTRY=th        two letters: hk th id my za mm ... (default th). A link such as
//!                                     joox.com/hk/single/... uses its own country.
//!           AW_JOOX_LANG=th           language of the answers (default: chosen from the country)
//!           AW_JOOX_COOKIE=...        optional JOOX cookie ("wmid=...; session_key=..."), only used as a second try
//!                                     when the cookie-free song lookup does not answer
use super::util::{get, get_json, meta_track, path_segments, query_param, Meta};
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use base64::{engine::general_purpose::{STANDARD, STANDARD_NO_PAD}, Engine};
use serde_json::Value;
use std::sync::OnceLock;

pub struct Joox;

const SRC: &str = "joox";
const API: &str = "https://api-jooxtt.sanook.com";
const OLD_API: &str = "http://api.joox.com";
const MAX_TRACKS: usize = 100;

fn host_without_port(id: &str) -> String {
    sc::host_of(id).unwrap_or_default().split(':').next().unwrap_or("").to_string()
}

fn is_joox(id: &str) -> bool {
    let h = host_without_port(id);
    h == "joox.com" || h.ends_with(".joox.com")
}

// ------------------------------------------------------------------ settings
fn two_letters(s: &str) -> Option<String> {
    let t = s.trim();
    if t.len() == 2 && t.chars().all(|c| c.is_ascii_alphabetic()) { Some(t.to_ascii_lowercase()) } else { None }
}

fn default_country() -> &'static str {
    static C: OnceLock<String> = OnceLock::new();
    C.get_or_init(|| std::env::var("AW_JOOX_COUNTRY").ok().and_then(|v| two_letters(&v)).unwrap_or_else(|| "th".to_string()))
}

/// the answer language JOOX expects for a country
fn lang_for(country: &str) -> String {
    if let Ok(v) = std::env::var("AW_JOOX_LANG") {
        let v = v.trim();
        if !v.is_empty() && v.len() <= 8 && v.chars().all(|c| c.is_ascii_alphabetic() || c == '_') { return v.to_string(); }
    }
    match country { "hk" => "zh_TW", "th" => "th", "id" => "id", _ => "en" }.to_string()
}

fn cookie() -> Option<&'static str> {
    static C: OnceLock<Option<String>> = OnceLock::new();
    C.get_or_init(|| std::env::var("AW_JOOX_COOKIE").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty() && !v.chars().any(|c| c.is_control()))).as_deref()
}

/// who a request is made for: country + language
struct Region { cc: String, lang: String }

impl Region {
    fn new(cc: Option<String>) -> Region {
        let cc = cc.unwrap_or_else(|| default_country().to_string());
        let lang = lang_for(&cc);
        Region { cc, lang }
    }
}

// ------------------------------------------------------------------ links
const ID_EXTRA: [char; 5] = ['+', '/', '=', '_', '-'];

/// JOOX ids are letters and digits, often base64-like ("dgHjyTJ8YtJkvQdmlCuHLg==")
fn safe_id(s: &str) -> bool { !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || ID_EXTRA.contains(&c)) }

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(v) = hex { out.push(v); i += 3; continue; }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// ("single" | "album" | "artist", id, country from the link) from a joox.com link
fn parse_ref(url: &str) -> Result<(&'static str, String, Option<String>), String> {
    let segs = path_segments(url);
    let cc = segs.first().and_then(|s| two_letters(s));
    for key in ["songid", "song_id", "songId"] {
        if let Some(v) = query_param(url, key) {
            let id = pct_decode(&v);
            if safe_id(&id) { return Ok(("single", id, cc)); }
        }
    }
    let Some(i) = segs.iter().position(|s| matches!(s.as_str(), "single" | "song" | "album" | "artist" | "singer" | "playlist")) else {
        return Err("joox: unsupported link (songs, albums and artists only)".to_string());
    };
    let kind = match segs[i].as_str() {
        "single" | "song" => "single",
        "album" => "album",
        "artist" | "singer" => "artist",
        _ => return Err("joox: JOOX playlists have no public API. Paste a song, album or artist link, or use jooxsearch:".to_string()),
    };
    let id = pct_decode(segs.get(i + 1).ok_or("joox: the link has no id")?);
    if !safe_id(&id) { return Err("joox: the link has an id that is not valid".to_string()); }
    Ok((kind, id, cc))
}

fn single_uri(cc: &str, id: &str) -> String { format!("https://www.joox.com/{cc}/single/{}", sc::enc(id)) }

// ------------------------------------------------------------------ reading answers
fn non_empty(s: Option<&str>) -> Option<&str> { s.map(str::trim).filter(|x| !x.is_empty()) }

/// the search API writes text as base64
fn b64_text(s: &str) -> String {
    let raw = STANDARD.decode(s.trim()).or_else(|_| STANDARD_NO_PAD.decode(s.trim().trim_end_matches('=')));
    match raw { Ok(b) => String::from_utf8_lossy(&b).trim().to_string(), Err(_) => s.trim().to_string() }
}

fn secs(v: &Value) -> u64 {
    v.as_u64().or_else(|| v.as_f64().filter(|x| *x > 0.0).map(|x| x as u64)).or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0)
}

fn https(s: Option<&str>) -> Option<String> { non_empty(s).filter(|u| u.starts_with("https://") || u.starts_with("http://")).map(|u| u.to_string()) }

/// "{...}" or "Callback({...})" -> the JSON text
fn strip_jsonp(t: &str) -> &str {
    let t = t.trim();
    if t.starts_with('{') { return t; }
    match (t.find('('), t.rfind(')')) {
        (Some(a), Some(b)) if b > a => t[a + 1..b].trim(),
        _ => t,
    }
}

fn names(list: &Value, key: &str, decode: bool) -> Vec<String> {
    list.as_array().map(|a| a.iter().filter_map(|x| non_empty(x[key].as_str())).map(|s| if decode { b64_text(s) } else { s.to_string() }).filter(|s| !s.is_empty()).collect()).unwrap_or_default()
}

/// one item of `web_search` (text fields are base64)
fn search_meta(it: &Value, cc: &str) -> Option<Meta> {
    let id = it["songid"].as_str().filter(|i| safe_id(i))?;
    let title = non_empty(it["info1"].as_str()).map(b64_text).filter(|t| !t.is_empty())?;
    let mut who = names(&it["singer_list"], "name", true);
    if who.is_empty() { if let Some(a) = non_empty(it["info2"].as_str()).map(b64_text).filter(|a| !a.is_empty()) { who.push(a); } }
    Some(Meta {
        identifier: id.to_string(), title,
        author: if who.is_empty() { "Unknown".to_string() } else { who.join(", ") },
        length_ms: secs(&it["playtime"]) * 1000, uri: single_uri(cc, id),
        artwork: https(it["imgSrc"].as_str()), isrc: None,
    })
}

/// the biggest picture of an `images` list: [{"width": 300, "url": "..."}]
fn best_image(v: &Value) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    for x in v.as_array().into_iter().flatten() {
        if let Some(u) = https(x["url"].as_str()) {
            let w = secs(&x["width"]);
            if best.as_ref().map(|(bw, _)| w >= *bw).unwrap_or(true) { best = Some((w, u)); }
        }
    }
    best.map(|(_, u)| u)
}

/// one track of the `openjoox/v1` lists (albums, artists) or of `page/single`
fn open_meta(it: &Value, cc: &str, cover: Option<&str>) -> Option<Meta> {
    let id = non_empty(it["id"].as_str()).or(non_empty(it["songid"].as_str())).or(non_empty(it["single_id"].as_str())).filter(|i| safe_id(i))?;
    let title = non_empty(it["name"].as_str()).or(non_empty(it["title"].as_str())).or(non_empty(it["song_name"].as_str()))?;
    let mut who = names(&it["artist_list"], "name", false);
    if who.is_empty() { if let Some(a) = non_empty(it["artist_name"].as_str()).or(non_empty(it["singer_name"].as_str())) { who.push(a.to_string()); } }
    let len = [&it["play_duration"], &it["duration"], &it["playtime"], &it["interval"]].iter().map(|v| secs(v)).find(|n| *n > 0).unwrap_or(0);
    Some(Meta {
        identifier: id.to_string(), title: title.to_string(),
        author: if who.is_empty() { "Unknown".to_string() } else { who.join(", ") },
        length_ms: len * 1000, uri: single_uri(cc, id),
        artwork: best_image(&it["images"]).or_else(|| https(it["image"].as_str())).or_else(|| https(it["cover_url"].as_str())).or_else(|| cover.map(|c| c.to_string())),
        isrc: None,
    })
}

// ------------------------------------------------------------------ requests
fn api_headers() -> Vec<(&'static str, &'static str)> {
    vec![("Origin", "http://www.joox.com"), ("Referer", "http://www.joox.com")]
}

fn search(a: &ureq::Agent, q: &str, r: &Region) -> Result<Loaded, String> {
    if q.is_empty() { return Ok(Loaded::Empty); }
    let q: String = q.chars().take(200).collect();
    let url = format!("{API}/web-fcgi-bin/web_search?country={}&lang={}&sin=0&ein=29&search_input={}", r.cc, r.lang, sc::enc(&q));
    let text = get(a, &url, &api_headers()).map_err(|e| format!("joox: {e}"))?;
    // the API sometimes answers with single quotes instead of JSON quotes
    let v: Value = serde_json::from_str(strip_jsonp(&text)).or_else(|_| serde_json::from_str(&strip_jsonp(&text).replace('\'', "\"")))
        .map_err(|e| format!("joox: the search answer is not JSON ({e})"))?;
    let tracks: Vec<Value> = v["itemlist"].as_array().into_iter().flatten().filter_map(|it| search_meta(it, &r.cc)).take(15).map(|m| meta_track(SRC, &m)).collect();
    Ok(Loaded::Search(tracks))
}

/// Song lookup without a cookie: `page/single` (the page data of joox.com)
fn single_from_page(a: &ureq::Agent, id: &str, r: &Region) -> Result<Meta, String> {
    let lang = r.lang.to_ascii_lowercase();
    let url = format!("{API}/page/single?regionURI={}-{lang}&country={}&lang={lang}&id={}", r.cc, r.cc, sc::enc(id));
    let v = get_json(a, &url)?;
    let s = &v["single"];
    if s.is_null() || s["status_code"].as_i64().unwrap_or(0) != 0 { return Err("joox: song not found (or not available in this country)".to_string()); }
    open_meta(&{ let mut s = s.clone(); if s["id"].is_null() { s["id"] = Value::String(id.to_string()); } s }, &r.cc, None).ok_or_else(|| "joox: the song page has no title".to_string())
}

/// Song lookup with `web_get_songinfo` (older web API; may want a cookie)
fn single_from_info(a: &ureq::Agent, id: &str, r: &Region) -> Result<Meta, String> {
    let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let mut headers = api_headers();
    if let Some(c) = cookie() { headers.push(("Cookie", c)); }
    let mut last = "joox: song lookup failed".to_string();
    for base in [format!("{API}/web-fcgi-bin/web_get_songinfo"), format!("{OLD_API}/web-fcgi-bin/web_get_songinfo")] {
        let url = format!("{base}?songid={0}&song_id={0}&country={1}&lang={2}&from_type=-1&channel_id=-1&_={ts}", sc::enc(id), r.cc, r.lang);
        let text = match get(a, &url, &headers) { Ok(t) => t, Err(e) => { last = format!("joox: {e}"); continue; } };
        let Ok(v) = serde_json::from_str::<Value>(strip_jsonp(&text)) else { last = "joox: the song answer is not JSON".to_string(); continue; };
        if v["msg"].as_str().map(|m| m.contains("cookie")).unwrap_or(false) {
            last = "joox: JOOX wants a login cookie for this lookup (set AW_JOOX_COOKIE)".to_string();
            continue;
        }
        let Some(title) = non_empty(v["msong"].as_str()) else { last = "joox: song not found (or not available in this country)".to_string(); continue };
        return Ok(Meta {
            identifier: id.to_string(), title: title.to_string(),
            author: non_empty(v["msinger"].as_str()).unwrap_or("Unknown").to_string(),
            length_ms: [&v["minterval"], &v["interval"], &v["playtime"]].iter().map(|x| secs(x)).find(|n| *n > 0).unwrap_or(0) * 1000,
            uri: single_uri(&r.cc, id), artwork: https(v["imgSrc"].as_str()), isrc: None,
        });
    }
    Err(last)
}

fn single(a: &ureq::Agent, id: &str, r: &Region) -> Result<Loaded, String> {
    let m = match single_from_page(a, id, r) {
        Ok(m) => m,
        Err(first) => single_from_info(a, id, r).map_err(|second| if second.contains("cookie") { second } else { first })?,
    };
    Ok(Loaded::Track(meta_track(SRC, &m)))
}

/// a page of `openjoox/v1/.../tracks`: {"tracks": {"items": [...], "next_index": n}}
fn open_tracks(a: &ureq::Agent, path: &str, r: &Region, cover: Option<&str>) -> Result<(Value, Vec<Value>), String> {
    let mut first = Value::Null;
    let mut out: Vec<Value> = Vec::new();
    let mut index = 0u64;
    for round in 0..2 {
        let url = format!("{API}/openjoox/v1/{path}/tracks?country={}&lang={}&index={index}&num=50", r.cc, r.lang);
        let v = get_json(a, &url)?;
        for it in v["tracks"]["items"].as_array().into_iter().flatten() {
            if let Some(m) = open_meta(it, &r.cc, cover) { out.push(meta_track(SRC, &m)); }
        }
        let next = v["tracks"]["next_index"].as_u64().unwrap_or(0);
        if round == 0 { first = v; }
        if next == 0 || out.len() >= MAX_TRACKS { break; }
        index = next;
    }
    out.truncate(MAX_TRACKS);
    Ok((first, out))
}

fn album(a: &ureq::Agent, id: &str, r: &Region) -> Result<Loaded, String> {
    let (head, tracks) = open_tracks(a, &format!("album/{}", sc::enc(id)), r, None)?;
    if tracks.is_empty() { return Err("joox: the album has no playable tracks (not found?)".to_string()); }
    let name = non_empty(head["name"].as_str()).or(non_empty(head["title"].as_str())).or(non_empty(head["album_name"].as_str())).unwrap_or("JOOX album");
    Ok(Loaded::Playlist { name: name.to_string(), tracks })
}

fn artist(a: &ureq::Agent, id: &str, r: &Region) -> Result<Loaded, String> {
    let (_, tracks) = open_tracks(a, &format!("artist/{}", sc::enc(id)), r, None)?;
    if tracks.is_empty() { return Err("joox: no tracks for this artist (not found?)".to_string()); }
    let url = format!("{API}/openjoox/v1/artist/{}?country={}&lang={}", sc::enc(id), r.cc, r.lang);
    let who = get_json(a, &url).ok().and_then(|v| non_empty(v["name"].as_str()).map(|s| s.to_string())).unwrap_or_else(|| "JOOX artist".to_string());
    Ok(Loaded::Playlist { name: format!("{who} - tracks"), tracks })
}

impl Plugin for Joox {
    fn name(&self) -> &'static str { SRC }
    fn describes(&self) -> &'static str { "metadata only (songs, albums, artists, jooxsearch:), audio from SoundCloud/Audius" }
    fn source_name(&self) -> &'static str { SRC }
    fn handles(&self, id: &str) -> bool { id.starts_with("jooxsearch:") || is_joox(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        let a = sc::agent();
        if let Some(q) = id.strip_prefix("jooxsearch:") { return search(&a, q.trim(), &Region::new(None)); }
        let (kind, rid, cc) = parse_ref(id)?;
        let r = Region::new(cc);
        match kind {
            "single" => single(&a, &rid, &r),
            "album" => album(&a, &rid, &r),
            _ => artist(&a, &rid, &r),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn b64(s: &str) -> String { STANDARD.encode(s) }

    #[test]
    fn links_are_read() {
        let r = |u: &str| parse_ref(u).map(|(k, i, c)| (k.to_string(), i, c));
        assert_eq!(r("https://www.joox.com/th/single/dgHjyTJ8YtJkvQdmlCuHLg%3D%3D"), Ok(("single".into(), "dgHjyTJ8YtJkvQdmlCuHLg==".into(), Some("th".into()))));
        assert_eq!(r("https://www.joox.com/hk/single/abc123?from=share"), Ok(("single".into(), "abc123".into(), Some("hk".into()))));
        assert_eq!(r("https://www.joox.com/th/share_song?songid=XyZ%2B12%3D&lang=th"), Ok(("single".into(), "XyZ+12=".into(), Some("th".into()))));
        assert_eq!(r("https://www.joox.com/id/album/12345"), Ok(("album".into(), "12345".into(), Some("id".into()))));
        assert_eq!(r("https://www.joox.com/my/artist/qZLVkMImkW5mGKY5BP2nkQ=="), Ok(("artist".into(), "qZLVkMImkW5mGKY5BP2nkQ==".into(), Some("my".into()))));
        assert!(r("https://www.joox.com/th/playlist/abc").unwrap_err().contains("playlists"));
        assert!(r("https://www.joox.com/th/").unwrap_err().contains("unsupported"));
        assert!(r("https://www.joox.com/th/single/bad%20id").unwrap_err().contains("not valid"));
        assert!(r("https://www.joox.com/th/single").unwrap_err().contains("no id"));
    }

    #[test]
    fn percent_escapes_are_decoded() {
        assert_eq!(pct_decode("a%3D%3D"), "a==");
        assert_eq!(pct_decode("x%2By"), "x+y");
        assert_eq!(pct_decode("100%"), "100%");
        assert_eq!(pct_decode("%zz"), "%zz");
        assert_eq!(pct_decode("%E2%9C%93"), "✓");
        assert_eq!(pct_decode(""), "");
    }

    #[test]
    fn only_joox_hosts_are_handled() {
        let p = Joox;
        assert!(p.handles("https://www.joox.com/th/single/abc"));
        assert!(p.handles("https://joox.com/th/single/abc"));
        assert!(p.handles("jooxsearch:ลาลาลา"));
        assert!(!p.handles("https://www.joox.com@evil.example/th/single/abc"));
        assert!(!p.handles("https://notjoox.com/th/single/abc"));
    }

    #[test]
    fn a_search_item_is_decoded_from_base64() {
        let it = json!({"songid": "dgHjyTJ8YtJkvQdmlCuHLg==", "info1": b64("ใจกลางเมือง"), "info2": b64("Artist X"), "info3": b64("Album"),
                        "playtime": 245, "albummid": "99",
                        "singer_list": [{"id": 1, "name": b64("Artist X")}, {"id": 2, "name": b64("Guest Y")}]});
        let m = search_meta(&it, "th").unwrap();
        assert_eq!(m.title, "ใจกลางเมือง");
        assert_eq!(m.author, "Artist X, Guest Y");
        assert_eq!(m.length_ms, 245_000);
        assert_eq!(m.uri, "https://www.joox.com/th/single/dgHjyTJ8YtJkvQdmlCuHLg%3D%3D");
        let t = meta_track(SRC, &m);
        assert_eq!(t["info"]["sourceName"], "joox");
        // without singer_list the artist comes from info2
        let it2 = json!({"songid": "abc", "info1": b64("Song"), "info2": b64("Solo"), "playtime": 10});
        assert_eq!(search_meta(&it2, "hk").unwrap().author, "Solo");
        // broken items are skipped
        assert!(search_meta(&json!({"songid": "bad id!", "info1": b64("x")}), "th").is_none());
        assert!(search_meta(&json!({"songid": "abc"}), "th").is_none());
        assert!(search_meta(&json!({"songid": "abc", "info1": ""}), "th").is_none());
    }

    #[test]
    fn base64_text_falls_back_to_plain_text() {
        assert_eq!(b64_text(&b64("hello")), "hello");
        assert_eq!(b64_text("hello world!"), "hello world!");
        assert_eq!(b64_text("aGVsbG8"), "hello", "padding may be missing");
    }

    #[test]
    fn open_api_tracks_are_read_in_plain_text() {
        let it = json!({"id": "tr1", "name": "Song", "artist_list": [{"id": "a", "name": "A"}, {"id": "b", "name": "B"}],
                        "play_duration": 200, "images": [{"width": 100, "url": "https://i/100.jpg"}, {"width": 600, "url": "https://i/600.jpg"}],
                        "is_playable": true});
        let m = open_meta(&it, "hk", None).unwrap();
        assert_eq!(m.title, "Song");
        assert_eq!(m.author, "A, B");
        assert_eq!(m.length_ms, 200_000);
        assert_eq!(m.artwork.as_deref(), Some("https://i/600.jpg"));
        let bare = json!({"id": "tr2", "name": "Bare"});
        let m2 = open_meta(&bare, "hk", Some("https://cover/x.jpg")).unwrap();
        assert_eq!(m2.author, "Unknown");
        assert_eq!(m2.length_ms, 0);
        assert_eq!(m2.artwork.as_deref(), Some("https://cover/x.jpg"));
        assert!(open_meta(&json!({"name": "no id"}), "hk", None).is_none());
        assert!(open_meta(&json!({"id": "x", "name": " "}), "hk", None).is_none());
    }

    #[test]
    fn jsonp_and_quotes_are_handled() {
        assert_eq!(strip_jsonp("MusicInfoCallback({\"msong\":\"a\"})"), "{\"msong\":\"a\"}");
        assert_eq!(strip_jsonp("{\"a\":1}"), "{\"a\":1}");
    }

    #[test]
    fn region_settings_are_checked() {
        assert_eq!(two_letters("TH"), Some("th".to_string()));
        assert_eq!(two_letters("tha"), None);
        assert_eq!(two_letters("1a"), None);
        let r = Region::new(Some("hk".to_string()));
        assert_eq!(r.cc, "hk");
        assert_eq!(r.lang, "zh_TW");
        assert_eq!(Region::new(Some("za".to_string())).lang, "en");
    }

    #[test]
    fn empty_search_is_empty() {
        assert!(matches!(search(&sc::agent(), "", &Region::new(None)), Ok(Loaded::Empty)));
    }
}
