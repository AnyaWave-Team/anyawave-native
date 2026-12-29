//! JOOX: metadata only (title, artists, length, cover). Audio is matched when the track is played
//! (SoundCloud first, then Audius, see resolve.rs). JOOX's own streams need a JOOX account and are region locked,
//! so this plugin never plays them.
//! Uses the public web API behind joox.com (cache.api.joox.com, no key). Unofficial: it can change any time.
//! Links: single (song) links of joox.com, `share_song?songid=`, album and artist (top songs) links.
//! JOOX refuses playlist requests from servers ("exceeded quota" every time), so playlist links answer with a clear message.
//! Search: `jooxsearch:`.
//! Settings: AW_JOOX_COUNTRY=th        two letters: hk th id my za mm ... (default th). A link such as
//!                                     joox.com/hk/single/... uses its own country.
//!           AW_JOOX_LANG=th           language of the answers (default: chosen from the country)
use aw_engine::say;
use super::util::{json_after, meta_track, path_segments, query_param, Meta};
use super::{far::Far, Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};
use std::{sync::OnceLock, time::Duration};

pub struct Joox;

const SRC: &str = "joox";
const API: &str = "https://cache.api.joox.com";
const SEARCH_RESULTS: usize = 15;
const MAX_TRACKS: usize = 100;
pub static NEAR: Far = Far::new("https://cache.api.joox.com/", 2);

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

fn secs(v: &Value) -> u64 {
    v.as_u64().or_else(|| v.as_f64().filter(|x| *x > 0.0).map(|x| x as u64)).or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0)
}

fn https(s: Option<&str>) -> Option<String> { non_empty(s).filter(|u| u.starts_with("https://") || u.starts_with("http://")).map(|u| u.to_string()) }

fn names(list: &Value, key: &str) -> Vec<String> {
    list.as_array().map(|a| a.iter().filter_map(|x| non_empty(x[key].as_str())).map(|s| s.to_string()).collect()).unwrap_or_default()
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
    let mut who = names(&it["artist_list"], "name");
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
fn get_json(url: &str) -> Result<Value, String> { serde_json::from_str(&NEAR.get(url, &[])?).map_err(|e| format!("json: {e}")) }

/// GET JSON. JOOX counts requests per address and answers "exceeded quota" with HTTP 200; that often clears within
/// a second or two, so it gets one more try.
fn api(url: &str) -> Result<Value, String> { patiently(|| get_json(url)) }

/// `{"single": {..}, "comments": .., "topsongs": ..}`: the song comes first, the many kilobytes after it are of no use here
fn song_of_page(text: &str) -> Option<Value> { json_after(text, "\"single\":").filter(Value::is_object).map(|s| json!({"single": s})) }

fn get_song_page(url: &str) -> Result<Value, String> {
    let text = NEAR.get_start(url, |t| song_of_page(t).is_some())?;
    match song_of_page(&text) { Some(v) => Ok(v), None => serde_json::from_str(&text).map_err(|e| format!("json: {e}")) }
}

fn patiently(get: impl Fn() -> Result<Value, String>) -> Result<Value, String> {
    let mut v = get().map_err(|e| format!("joox: {e}"))?;
    if over_quota(&v) {
        std::thread::sleep(Duration::from_millis(1500));
        v = get().map_err(|e| format!("joox: {e}"))?;
        if over_quota(&v) { return Err("joox: JOOX is limiting this server's requests, try again in a minute".to_string()); }
    }
    Ok(v)
}

/// the notice is the whole answer, or sits inside `single.data` on the song page
fn over_quota(v: &Value) -> bool {
    [v, &v["single"]["data"]].iter().any(|x| x["error_code"] == -30000 || x["status"] == 429)
}

/// `tracks` is a list of groups: the same recording on several albums. The first of each group is taken, and a song
/// that comes back in another group is dropped.
fn search_tracks(v: &Value, cc: &str) -> Vec<Meta> {
    let mut out: Vec<Meta> = Vec::new();
    for group in v["tracks"].as_array().into_iter().flatten() {
        let Some(m) = open_meta(group.get(0).unwrap_or(group), cc, None) else { continue };
        if out.iter().any(|o| o.title == m.title && o.author == m.author && o.length_ms == m.length_ms) { continue; }
        out.push(m);
        if out.len() >= SEARCH_RESULTS { break; }
    }
    out
}

fn search(q: &str, r: &Region) -> Result<Loaded, String> {
    if q.is_empty() { return Ok(Loaded::Empty); }
    let q: String = q.chars().take(200).collect();
    let v = api(&format!("{API}/openjoox/v2/search_type?country={}&lang={}&key={}&type=0", r.cc, r.lang, sc::enc(&q)))?;
    Ok(Loaded::Search(search_tracks(&v, &r.cc).iter().map(|m| meta_track(SRC, m)).collect()))
}

/// songs JOOX only previews here carry the length of the preview, not of the song
fn preview_length(s: &Value) -> bool { secs(&s["refrain_duration"]) > 0 && secs(&s["refrain_duration"]) == secs(&s["play_duration"]) }

/// the real length of a song, from the track list of its album
fn length_from_album(album: &str, id: &str, r: &Region) -> Option<u64> {
    if !safe_id(album) { return None; }
    let v = api(&format!("{API}/openjoox/v1/album/{}/tracks?country={}&lang={}&index=0&num=50", sc::enc(album), r.cc, r.lang)).ok()?;
    v["tracks"]["items"].as_array()?.iter().find(|t| t["id"] == id).map(|t| secs(&t["play_duration"])).filter(|n| *n > 0)
}

/// `page/single` is the page data of joox.com
fn single(id: &str, r: &Region) -> Result<Loaded, String> {
    let lang = r.lang.to_ascii_lowercase();
    let url = format!("{API}/page/single?regionURI={}-{lang}&country={}&lang={lang}&id={}", r.cc, r.cc, sc::enc(id));
    let mut v = patiently(|| get_song_page(&url))?;
    let s = &mut v["single"];
    if !s.is_object() || s["status_code"].as_i64().unwrap_or(0) != 0 { return Err("joox: song not found (or not available in this country)".to_string()); }
    if s["id"].is_null() { s["id"] = Value::String(id.to_string()); }
    if preview_length(s) {
        // 0 = unknown: the audio is then matched by name only, while a wrong length would rule the right audio out
        let len = s["album_id"].as_str().and_then(|album| length_from_album(album, id, r)).unwrap_or(0);
        s["play_duration"] = Value::from(len);
    }
    open_meta(s, &r.cc, None).map(|m| Loaded::Track(meta_track(SRC, &m))).ok_or_else(|| "joox: the song page has no title".to_string())
}

/// a page of `openjoox/v1/.../tracks`: {"tracks": {"items": [...], "next_index": n}}
fn open_tracks(path: &str, r: &Region, cover: Option<&str>) -> Result<(Value, Vec<Value>), String> {
    let mut first = Value::Null;
    let mut out: Vec<Value> = Vec::new();
    let mut index = 0u64;
    for round in 0..2 {
        let url = format!("{API}/openjoox/v1/{path}/tracks?country={}&lang={}&index={index}&num=50", r.cc, r.lang);
        let v = match api(&url) {
            Ok(v) => v,
            // the tracks read so far are still a good answer
            Err(e) if !out.is_empty() => { tracing::warn!(easy = %say!(en: "Only the first {n} songs of this list could be read: {why}", th: "อ่านรายการเพลงนี้ได้แค่ {n} เพลงแรก: {why}", es: "Solo se pudieron leer las primeras {n} canciones de esta lista: {why}", n = out.len(), why = say::why(&e.to_string())), "{path}: stopped after {} tracks ({e})", out.len()); break; }
            Err(e) => return Err(e),
        };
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

fn album(id: &str, r: &Region) -> Result<Loaded, String> {
    let (head, tracks) = open_tracks(&format!("album/{}", sc::enc(id)), r, None)?;
    if tracks.is_empty() { return Err("joox: the album has no playable tracks (not found?)".to_string()); }
    let name = non_empty(head["name"].as_str()).or(non_empty(head["title"].as_str())).or(non_empty(head["album_name"].as_str())).unwrap_or("JOOX album");
    Ok(Loaded::Playlist { name: name.to_string(), tracks })
}

fn artist_name(page: &Value, id: &str) -> Option<String> {
    let of = |song: &Value| song["artist_list"].as_array()?.iter().find(|x| x["id"] == id).and_then(|x| non_empty(x["name"].as_str())).map(str::to_string);
    page["tracks"]["items"].as_array()?.iter().find_map(of)
}

fn artist(id: &str, r: &Region) -> Result<Loaded, String> {
    let (head, tracks) = open_tracks(&format!("artist/{}", sc::enc(id)), r, None)?;
    if tracks.is_empty() { return Err("joox: no tracks for this artist (not found?)".to_string()); }
    // the songs name their artists; only when none does, it is asked for
    let who = artist_name(&head, id).or_else(|| {
        let url = format!("{API}/openjoox/v1/artist/{}?country={}&lang={}", sc::enc(id), r.cc, r.lang);
        non_empty(api(&url).ok()?["name"].as_str()).map(str::to_string)
    }).unwrap_or_else(|| "JOOX artist".to_string());
    Ok(Loaded::Playlist { name: format!("{who} - tracks"), tracks })
}

impl Plugin for Joox {
    fn name(&self) -> &'static str { SRC }
    fn describes(&self) -> &'static str { "metadata only (songs, albums, artists, jooxsearch:), audio from SoundCloud/Audius" }
    fn source_name(&self) -> &'static str { SRC }
    fn handles(&self, id: &str) -> bool { id.starts_with("jooxsearch:") || is_joox(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        if let Some(q) = id.strip_prefix("jooxsearch:") { return search(q.trim(), &Region::new(None)); }
        let (kind, rid, cc) = parse_ref(id)?;
        let r = Region::new(cc);
        match kind {
            "single" => single(&rid, &r),
            "album" => album(&rid, &r),
            _ => artist(&rid, &r),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_song_is_read_before_its_page_is_complete() {
        let page = "{\n\t\"single\": {\"album_id\":\"a\",\"name\":\"Hello\"},\"similarSongs\":{\"single\":{\"name\":\"Other\"}}}";
        let cut = page.find("},").unwrap();
        assert!(song_of_page(&page[..cut]).is_none());
        for text in [&page[..=cut], page] { assert_eq!(song_of_page(text).unwrap()["single"]["name"], "Hello"); }
        // the notice of the quota is found in either form
        assert!(song_of_page("{\"error_code\":-30000}").is_none());
        assert!(over_quota(&song_of_page("{\"single\":{\"data\":{\"error_code\":-30000}}}").unwrap()));
    }

    #[test]
    fn the_songs_of_an_artist_name_them() {
        let page = json!({"tracks": {"items": [{"artist_list": [{"id": "g", "name": "Guest"}]}, {"artist_list": [{"id": "g", "name": "Guest"}, {"id": "a==", "name": "Adele"}]}]}});
        assert_eq!(artist_name(&page, "a==").as_deref(), Some("Adele"));
        assert_eq!((artist_name(&page, "x"), artist_name(&json!({}), "x")), (None, None));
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
    fn search_groups_give_each_song_once() {
        let song = |id: &str, name: &str, secs: u64| json!({"id": id, "name": name, "artist_list": [{"name": "Bodyslam"}], "play_duration": secs});
        let v = json!({"tracks": [[song("a==", "แสงสุดท้าย", 283), song("b", "แสงสุดท้าย", 283)], [song("c", "แสงสุดท้าย", 283)],
                                  [song("d", "แสงสุดท้าย", 301)], [], [{"id": "bad id!", "name": "x"}]]});
        let got = search_tracks(&v, "th");
        assert_eq!(got.iter().map(|m| m.identifier.as_str()).collect::<Vec<_>>(), ["a==", "d"]);
        assert_eq!(got[0].uri, "https://www.joox.com/th/single/a%3D%3D");
        assert!(search_tracks(&json!({}), "th").is_empty());
    }

    #[test]
    fn the_length_of_a_preview_is_not_taken_for_the_song() {
        assert!(preview_length(&json!({"play_duration": 30, "refrain_duration": 30})));
        assert!(!preview_length(&json!({"play_duration": 241, "refrain_duration": 30})));
        assert!(!preview_length(&json!({"play_duration": 241})));
        assert!(!preview_length(&json!({})));
    }

    #[test]
    fn a_quota_notice_is_recognised() {
        assert!(over_quota(&json!({"error": "exceeded quota", "error_code": -30000, "status": 429})));
        assert!(over_quota(&json!({"single": {"status_code": -1, "data": {"error_code": -30000}}})));
        assert!(!over_quota(&json!({"single": {"id": "x", "name": "Song"}})));
        assert!(!over_quota(&json!({"tracks": []})));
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
        assert!(matches!(search("", &Region::new(None)), Ok(Loaded::Empty)));
    }
}
