//! Radio: more than 50,000 internet radio stations from the Radio Browser directory (radio-browser.info): free, open,
//! no key, no login. The stations are ordinary open streams (MP3 / AAC / Ogg / FLAC): no DRM. Tracks are live
//! streams (`isStream: true`): they play from the station itself, nothing is matched on SoundCloud.
//!
//! Search: `radiosearch:jazz` (also `rbsearch:`). Words are matched against the station name; filters can be added:
//!     radiosearch:jazz country:TH            two-letter country code (also cc:TH)
//!     radiosearch:country:Thailand           full country name (use _ for spaces: country:United_States)
//!     radiosearch:tag:rock lang:thai         tag and language
//!     radiosearch:news codec:aac min:96      codec, minimum bitrate (kbps)
//! Results are the most popular matching stations that can be played here (see below).
//! Links: `radio:<station uuid>` and https://www.radio-browser.info/history/<uuid>.
//!
//! What is left out: stations that are HLS (live .m3u8: the engine reads VOD HLS only), stations whose last health
//! check failed, video streams, and codecs the decoder does not know (WMA, RealAudio ...).
//! Playback: a track stores only a hidden `aw-radio:<uuid>` token. When it is played, the station's current stream
//! address is asked from Radio Browser (`/json/url/<uuid>`: it also counts as a "click", which Radio Browser asks every
//! app to send, it keeps the directory useful), .pls / .m3u playlists are opened, and the address is handed to the
//! engine with the `#aw-live` mark: endless stream, reconnects by itself, reads SHOUTcast 1 "ICY 200 OK" answers.
//! Settings: AW_RADIO_SERVER=https://de1.api.radio-browser.info   use one Radio Browser server only (default: the
//!                                                                 public server list, picked at random, with fallbacks)
//!           AW_RADIO_RESULTS=15                                   search results per search (1-30, default 15)
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};
use std::io::Read;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub struct Radio;

const SRC: &str = "radio";
/// hidden play URL of a station: aw-radio:<station uuid>
pub const PREFIX: &str = "aw-radio:";
/// the engine opens an address that ends with this as an endless live stream
use aw_engine::sources::LIVE_MARK;
const UA: &str = "AnyaWave/1.0";
const SEARCH_PREFIXES: [&str; 2] = ["radiosearch:", "rbsearch:"];
const SERVER_LIST_URL: &str = "https://all.api.radio-browser.info/json/servers";
const FALLBACK_SERVERS: [&str; 4] = [
    "https://de1.api.radio-browser.info", "https://de2.api.radio-browser.info",
    "https://nl1.api.radio-browser.info", "https://at1.api.radio-browser.info",
];
const SERVER_TTL: Duration = Duration::from_secs(3600);
/// how many servers one request may try
const MAX_SERVERS_TRIED: usize = 3;
/// a playlist file (.pls / .m3u) is read up to this size
const MAX_PLAYLIST: u64 = 64 * 1024;

// ------------------------------------------------------------------ names and links
fn is_radio_browser_link(id: &str) -> bool {
    let h = sc::host_of(id).unwrap_or_default().split(':').next().unwrap_or("").to_string();
    h == "radio-browser.info" || h == "www.radio-browser.info"
}

fn search_query(id: &str) -> Option<&str> {
    SEARCH_PREFIXES.iter().find_map(|p| id.strip_prefix(p))
}

/// 8-4-4-4-12 hexadecimal digits
fn uuid_ok(s: &str) -> bool {
    s.len() == 36 && s.char_indices().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() })
}

/// the station uuid of `radio:<uuid>` or of a radio-browser.info history link
fn uuid_of(id: &str) -> Option<String> {
    let cand = if let Some(rest) = id.strip_prefix("radio:") {
        rest.trim().to_string()
    } else if is_radio_browser_link(id) {
        let segs = super::util::path_segments(id);
        let i = segs.iter().position(|s| s == "history" || s == "station" || s == "stations")?;
        segs.get(i + 1)?.clone()
    } else {
        return None;
    };
    let cand = cand.to_ascii_lowercase();
    if uuid_ok(&cand) { Some(cand) } else { None }
}

// ------------------------------------------------------------------ search words
#[derive(Debug, Default, PartialEq)]
struct Query {
    name: String,
    country: Option<String>,
    countrycode: Option<String>,
    tag: Option<String>,
    language: Option<String>,
    codec: Option<String>,
    min_bitrate: Option<u32>,
}

/// "jazz country:TH min:96" -> name "jazz", countrycode "TH", min_bitrate 96. A word with an unknown or empty
/// `key:` is part of the name ("radio 1: hits" stays a name search).
fn parse_query(q: &str) -> Query {
    let mut out = Query::default();
    let mut name: Vec<&str> = Vec::new();
    for w in q.split_whitespace() {
        let kv = w.split_once(':').filter(|(k, v)| !k.is_empty() && !v.is_empty());
        let Some((k, v)) = kv else { name.push(w); continue };
        let val = v.replace('_', " ");
        match k.to_ascii_lowercase().as_str() {
            "country" => out.country = Some(val),
            "cc" | "countrycode" => {
                if val.len() == 2 && val.chars().all(|c| c.is_ascii_alphabetic()) { out.countrycode = Some(val.to_ascii_uppercase()); } else { name.push(w); }
            }
            "tag" => out.tag = Some(val),
            "lang" | "language" => out.language = Some(val),
            "codec" => out.codec = Some(val.to_ascii_lowercase()),
            "min" | "bitrate" => match v.parse::<u32>() { Ok(n) if n <= 2000 => out.min_bitrate = Some(n), _ => name.push(w) },
            _ => name.push(w),
        }
    }
    out.name = name.join(" ");
    out
}

impl Query {
    fn is_empty(&self) -> bool { *self == Query::default() }

    /// the query string of `/json/stations/search`
    fn to_params(&self, limit: usize) -> String {
        let mut p: Vec<String> = Vec::new();
        if !self.name.is_empty() { p.push(format!("name={}", sc::enc(&self.name))); }
        if let Some(c) = &self.country { p.push(format!("country={}", sc::enc(c))); p.push("countryExact=false".to_string()); }
        if let Some(c) = &self.countrycode { p.push(format!("countrycode={}", sc::enc(c))); }
        if let Some(t) = &self.tag { p.push(format!("tag={}", sc::enc(t))); }
        if let Some(l) = &self.language { p.push(format!("language={}", sc::enc(l))); }
        if let Some(c) = &self.codec { p.push(format!("codec={}", sc::enc(c))); }
        if let Some(b) = self.min_bitrate { p.push(format!("bitrateMin={b}")); }
        p.push("hidebroken=true".to_string());
        p.push("order=clickcount".to_string());
        p.push("reverse=true".to_string());
        p.push(format!("limit={limit}"));
        p.join("&")
    }
}

fn result_limit() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("AW_RADIO_RESULTS").ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|n| (1..=30).contains(n)).unwrap_or(15))
}

// ------------------------------------------------------------------ stations
fn nonblank(s: Option<&str>) -> Option<&str> { s.map(str::trim).filter(|x| !x.is_empty()) }

fn http_url(s: Option<&str>) -> Option<String> {
    nonblank(s).filter(|u| (u.starts_with("http://") || u.starts_with("https://")) && u.len() < 2000 && !u.contains(char::is_whitespace)).map(|u| u.to_string())
}

/// Codecs the engine can decode. Radio Browser writes "MP3", "AAC", "AAC+", "OGG", "FLAC", "UNKNOWN" ...
/// Anything with a video part ("AAC,H.264") or an unknown format (WMA, Real) is out.
fn codec_ok(codec: &str) -> bool {
    let c = codec.trim().to_ascii_lowercase();
    if c.contains("h.26") || c.contains("h26") || c.contains("vp") || c.contains("video") { return false; }
    matches!(c.as_str(), "" | "unknown" | "mp3" | "mp2" | "aac" | "aac+" | "aacp" | "he-aac" | "ogg" | "vorbis" | "opus" | "flac")
}

/// can this station be played here?
fn playable(s: &Value) -> bool {
    if s["lastcheckok"].as_i64() == Some(0) { return false; }
    if s["hls"].as_i64() == Some(1) { return false; }
    if !codec_ok(s["codec"].as_str().unwrap_or("")) { return false; }
    let Some(url) = http_url(s["url_resolved"].as_str()).or_else(|| http_url(s["url"].as_str())) else { return false };
    // the directory's own check could not verify the certificate
    if url.starts_with("https://") && s["ssl_error"].as_i64() == Some(1) { return false; }
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    !path.ends_with(".m3u8")
}

fn author_of(s: &Value) -> String {
    let tags: Vec<&str> = s["tags"].as_str().unwrap_or("").split(',').map(str::trim).filter(|t| !t.is_empty()).take(3).collect();
    let country = nonblank(s["country"].as_str());
    match (country, tags.is_empty()) {
        (Some(c), false) => format!("{c} • {}", tags.join(", ")),
        (Some(c), true) => c.to_string(),
        (None, false) => tags.join(", "),
        (None, true) => "Radio".to_string(),
    }
}

/// Lavalink track of a station. None when the station is not usable.
fn build_track(s: &Value) -> Option<Value> {
    let uuid = s["stationuuid"].as_str().map(str::to_ascii_lowercase).filter(|u| uuid_ok(u))?;
    let name = nonblank(s["name"].as_str())?;
    if !playable(s) { return None; }
    let uri = http_url(s["homepage"].as_str()).unwrap_or_else(|| format!("https://www.radio-browser.info/history/{uuid}"));
    // length 0 = unknown: the engine plans no crossfade for a track without a length
    let info = json!({
        "identifier": uuid, "isSeekable": false, "author": author_of(s), "length": 0u64,
        "isStream": true, "position": 0, "title": name, "uri": uri,
        "artworkUrl": http_url(s["favicon"].as_str()), "isrc": null, "sourceName": SRC,
        "aw": {"src": SRC, "play": format!("{PREFIX}{uuid}"), "via": "radio"}
    });
    Some(crate::make_track(info, json!({})))
}

// ------------------------------------------------------------------ Radio Browser servers
fn agent() -> ureq::Agent {
    static A: OnceLock<ureq::Agent> = OnceLock::new();
    A.get_or_init(|| ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(8)).timeout_read(Duration::from_secs(15)).user_agent(UA).redirects(5).resolver(aw_engine::sources::net::resolve).build()).clone()
}

fn json_of(r: ureq::Response) -> Result<Value, String> {
    let mut text = String::new();
    r.into_reader().take(8 * 1024 * 1024).read_to_string(&mut text).map_err(|e| e.to_string())?;
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

fn fixed_server() -> Option<String> {
    let v = std::env::var("AW_RADIO_SERVER").ok()?;
    let v = v.trim().trim_end_matches('/').to_string();
    if v.starts_with("https://") && !v.contains(char::is_whitespace) && v.len() < 200 { Some(v) } else { None }
}

/// {"name": "de1.api.radio-browser.info", "ip": "..."} rows -> https base URLs
fn servers_from(list: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for row in list.as_array().into_iter().flatten() {
        let Some(n) = row["name"].as_str().map(|n| n.trim().to_ascii_lowercase()) else { continue };
        if n.ends_with(".api.radio-browser.info") && n.len() < 80 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
            let u = format!("https://{n}");
            if !out.contains(&u) { out.push(u); }
        }
    }
    out
}

fn server_list() -> Vec<String> {
    static CACHE: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);
    if let Ok(g) = CACHE.lock() {
        if let Some((at, list)) = g.as_ref() { if at.elapsed() < SERVER_TTL { return list.clone(); } }
    }
    let found = agent().get(SERVER_LIST_URL).call().ok().and_then(|r| json_of(r).ok()).map(|v| servers_from(&v)).unwrap_or_default();
    // keep the fixed fallbacks behind the discovered servers
    let mut list = found;
    for f in FALLBACK_SERVERS { if !list.iter().any(|s| s == f) { list.push(f.to_string()); } }
    if let Ok(mut g) = CACHE.lock() { *g = Some((Instant::now(), list.clone())); }
    list
}

/// servers in the order to try: the fixed one, or the list rotated by a random start (load is spread over the mirrors)
fn servers_to_try() -> Vec<String> {
    if let Some(s) = fixed_server() { return vec![s]; }
    let mut list = server_list();
    if list.is_empty() { return vec![]; }
    let start = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos() as usize).unwrap_or(0) % list.len();
    list.rotate_left(start);
    list.truncate(MAX_SERVERS_TRIED);
    list
}

/// GET <server><path_and_query> as JSON, trying up to three servers
fn api(path_and_query: &str) -> Result<Value, String> {
    let mut last = "radio: no Radio Browser server answered".to_string();
    for base in servers_to_try() {
        match agent().get(&format!("{base}{path_and_query}")).call() {
            Ok(r) => match json_of(r) {
                Ok(v) => return Ok(v),
                Err(e) => last = format!("radio: unreadable answer from {base} ({e})"),
            },
            Err(ureq::Error::Status(c, _)) => last = format!("radio: {base} answered HTTP {c}"),
            Err(ureq::Error::Transport(t)) => last = format!("radio: {base} could not be reached ({})", t.kind()),
        }
    }
    Err(last)
}

// ------------------------------------------------------------------ search and links
fn search(q: &str) -> Result<Loaded, String> {
    let query = parse_query(q.trim());
    if query.is_empty() { return Ok(Loaded::Empty); }
    let want = result_limit();
    // ask for more than needed: the stations that cannot be played here are dropped afterwards
    let v = api(&format!("/json/stations/search?{}", query.to_params((want * 4).min(100))))?;
    let mut seen: Vec<String> = Vec::new();
    let mut tracks = Vec::new();
    for s in v.as_array().into_iter().flatten() {
        let Some(t) = build_track(s) else { continue };
        let id = t["info"]["identifier"].as_str().unwrap_or("").to_string();
        if seen.contains(&id) { continue; }
        seen.push(id);
        tracks.push(t);
        if tracks.len() >= want { break; }
    }
    Ok(Loaded::Search(tracks))
}

fn station(uuid: &str) -> Result<Loaded, String> {
    let v = api(&format!("/json/stations/byuuid?uuids={uuid}"))?;
    let s = v.as_array().and_then(|a| a.first()).ok_or("radio: station not found")?;
    if !playable(s) { return Err("radio: this station cannot be played here (offline, HLS or an unsupported format)".to_string()); }
    build_track(s).map(Loaded::Track).ok_or_else(|| "radio: the station has no usable data".to_string())
}

// ------------------------------------------------------------------ play time
/// The first stream address inside a .pls ("File1=http://...") or .m3u ("http://..." line) playlist.
fn first_stream_in_playlist(text: &str) -> Option<String> {
    for line in text.lines() {
        let l = line.trim();
        let cand = if l.get(..4).is_some_and(|k| k.eq_ignore_ascii_case("file")) && l.contains('=') { l.split_once('=').map(|(_, v)| v.trim()) } else { Some(l) };
        if let Some(u) = cand.and_then(|c| http_url(Some(c))) { return Some(u); }
    }
    None
}

/// the address to hand to the engine: playlists are opened, HLS is refused, the live mark is added
fn finish_address(a: &ureq::Agent, url: &str) -> Result<String, String> {
    let url = http_url(Some(url)).ok_or("radio: the station has no usable stream address")?;
    let path = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    if path.ends_with(".m3u8") { return Err("radio: this station is HLS (a live .m3u8 playlist), which is not supported yet".to_string()); }
    if path.ends_with(".pls") || path.ends_with(".m3u") {
        let r = a.get(&url).call().map_err(|e| match e {
            ureq::Error::Status(c, _) => format!("radio: the station's playlist answered HTTP {c}"),
            ureq::Error::Transport(t) => format!("radio: the station's playlist could not be opened ({})", t.kind()),
        })?;
        // the names in it may be in any encoding, only the address is needed
        let mut text = Vec::new();
        r.into_reader().take(MAX_PLAYLIST).read_to_end(&mut text).map_err(|e| format!("radio: the station's playlist broke off ({e})"))?;
        let inner = first_stream_in_playlist(&String::from_utf8_lossy(&text)).ok_or("radio: the station's playlist has no stream address")?;
        let ipath = inner.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
        if ipath.ends_with(".m3u8") { return Err("radio: this station is HLS (a live .m3u8 playlist), which is not supported yet".to_string()); }
        return Ok(format!("{inner}{LIVE_MARK}"));
    }
    Ok(format!("{url}{LIVE_MARK}"))
}

/// Engine hook: Some(..) when `u` is one of our tokens, None for every other URL. Blocking (network).
pub fn resolve_play(u: &str) -> Option<Result<String, String>> {
    let uuid = u.strip_prefix(PREFIX)?;
    Some(resolve_uuid(uuid))
}

fn resolve_uuid(uuid: &str) -> Result<String, String> {
    // tokens live inside `encoded` tracks that a client could forge: only a real uuid goes into a request
    if !uuid_ok(uuid) { return Err("radio: the play token has no valid station id".to_string()); }
    // `/json/url/<uuid>` gives the current stream address and counts one click for the station
    let from_click = api(&format!("/json/url/{uuid}")).ok().and_then(|v| http_url(v["url"].as_str()));
    let url = match from_click {
        Some(u) => u,
        None => {
            let v = api(&format!("/json/stations/byuuid?uuids={uuid}"))?;
            let s = v.as_array().and_then(|a| a.first()).ok_or("radio: station not found (it may have been removed)")?;
            http_url(s["url_resolved"].as_str()).or_else(|| http_url(s["url"].as_str())).ok_or("radio: the station has no stream address")?
        }
    };
    finish_address(&agent(), &url)
}

impl Plugin for Radio {
    fn name(&self) -> &'static str { SRC }
    fn describes(&self) -> &'static str { "50,000+ live radio stations from Radio Browser (radiosearch:, radio:<uuid>), no DRM, played from the station itself" }
    fn source_name(&self) -> &'static str { SRC }
    fn handles(&self, id: &str) -> bool {
        search_query(id).is_some() || id.starts_with("radio:") || (is_radio_browser_link(id) && uuid_of(id).is_some())
    }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        if let Some(q) = search_query(id) { return search(q); }
        let uuid = uuid_of(id).ok_or("radio: unsupported address (use radiosearch:<words>, radio:<station uuid> or a radio-browser.info station link)")?;
        station(&uuid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_playlist_may_have_names_in_any_language() {
        for t in ["เพลงไทย\nhttp://s.example/live\n", "ไฟล์1=x\nFile1=http://s.example/live", "é\nhttp://s.example/live"] {
            assert_eq!(first_stream_in_playlist(t).as_deref(), Some("http://s.example/live"), "{t}");
        }
        assert_eq!(first_stream_in_playlist(&String::from_utf8_lossy(b"#EXTINF:-1,Caf\xe9\nhttp://s.example/live")).as_deref(), Some("http://s.example/live"));
    }

    const UUID: &str = "960e57c5-0601-11e8-ae97-52543be04c81";

    fn info_of(track: &Value) -> Value {
        let raw = track["encoded"].as_str().unwrap();
        crate::codec::decode(raw).unwrap()
    }

    fn station_json() -> Value {
        json!({"stationuuid": UUID, "name": "  Jazz FM  ", "url": "http://stream.example/jazz", "url_resolved": "http://stream.example/jazz.mp3",
               "homepage": "https://jazz.example/", "favicon": "https://jazz.example/logo.png", "tags": "jazz, smooth jazz,lounge,extra",
               "country": "Thailand", "countrycode": "TH", "codec": "MP3", "bitrate": 128, "hls": 0, "lastcheckok": 1, "ssl_error": 0})
    }

    #[test]
    fn uuids_are_checked() {
        assert!(uuid_ok(UUID));
        assert!(uuid_ok(&UUID.to_ascii_uppercase()));
        assert!(!uuid_ok("960e57c5060111e8ae9752543be04c81"));
        assert!(!uuid_ok("960e57c5-0601-11e8-ae97-52543be04c8z"));
        assert!(!uuid_ok(""));
        assert!(!uuid_ok("../../etc/passwd-aaaaaaaaaaaaaaaaaaaaa"));
    }

    #[test]
    fn links_and_prefixes_are_handled() {
        let p = Radio;
        assert!(p.handles("radiosearch:jazz"));
        assert!(p.handles("rbsearch:jazz"));
        assert!(p.handles(&format!("radio:{UUID}")));
        assert!(p.handles(&format!("https://www.radio-browser.info/history/{UUID}")));
        assert!(!p.handles("https://www.radio-browser.info/search?name=jazz"));
        assert!(!p.handles("https://radio-browser.info.evil.example/history/960e57c5-0601-11e8-ae97-52543be04c81"));
        assert!(!p.handles("https://www.radio-browser.info@evil.example/history/960e57c5-0601-11e8-ae97-52543be04c81"));
        assert!(!p.handles("https://example.com/radio"));
        assert_eq!(uuid_of(&format!("radio:{UUID}")), Some(UUID.to_string()));
        assert_eq!(uuid_of(&format!("https://www.radio-browser.info/history/{}", UUID.to_ascii_uppercase())), Some(UUID.to_string()));
        assert_eq!(uuid_of("radio:not-a-uuid"), None);
    }

    #[test]
    fn search_words_are_split_into_filters() {
        assert_eq!(parse_query("jazz"), Query { name: "jazz".into(), ..Default::default() });
        let q = parse_query("smooth jazz country:TH min:96 tag:lounge lang:thai codec:AAC");
        assert_eq!(q.name, "smooth jazz");
        assert_eq!((q.country.as_deref(), q.tag.as_deref(), q.language.as_deref(), q.codec.as_deref(), q.min_bitrate), (Some("TH"), Some("lounge"), Some("thai"), Some("aac"), Some(96)));
        let cc = parse_query("cc:th");
        assert_eq!(cc.countrycode.as_deref(), Some("TH"));
        assert_eq!(parse_query("country:United_States").country.as_deref(), Some("United States"));
        // things that only look like filters stay in the name
        assert_eq!(parse_query("radio 1: hits").name, "radio 1: hits");
        assert_eq!(parse_query("cc:thai").name, "cc:thai");
        assert_eq!(parse_query("min:abc").name, "min:abc");
        assert_eq!(parse_query("foo:bar").name, "foo:bar");
        assert!(parse_query("   ").is_empty());
    }

    #[test]
    fn search_parameters_are_encoded() {
        let q = parse_query("rock & roll country:Côte_d'Ivoire min:64");
        let p = q.to_params(40);
        assert!(p.contains("name=rock%20%26%20roll"), "{p}");
        assert!(p.contains("country=C%C3%B4te%20d%27Ivoire") || p.contains("country=C%C3%B4te%20d'Ivoire"), "{p}");
        assert!(p.contains("bitrateMin=64"));
        assert!(p.ends_with("hidebroken=true&order=clickcount&reverse=true&limit=40"), "{p}");
        assert!(!p.contains("name=&"));
        assert!(!parse_query("country:Thailand").to_params(10).contains("name="));
    }

    #[test]
    fn codecs_are_checked() {
        for ok in ["MP3", "AAC", "AAC+", "OGG", "FLAC", "UNKNOWN", "", "mp3 "] { assert!(codec_ok(ok), "{ok}"); }
        for bad in ["AAC,H.264", "MP3,H.264", "WMA", "REAL", "VP9"] { assert!(!codec_ok(bad), "{bad}"); }
    }

    #[test]
    fn only_playable_stations_make_tracks() {
        assert!(build_track(&station_json()).is_some());
        for (k, v) in [("hls", json!(1)), ("lastcheckok", json!(0)), ("codec", json!("WMA")), ("ssl_error", json!(1))] {
            let mut s = station_json();
            if k == "ssl_error" { s["url_resolved"] = json!("https://secure.example/live"); }
            s[k] = v;
            assert!(build_track(&s).is_none(), "{k}");
        }
        // an http stream is fine even when the (unused) ssl flag is set
        let mut s = station_json();
        s["ssl_error"] = json!(1);
        assert!(build_track(&s).is_some());
        let mut hls = station_json();
        hls["url_resolved"] = json!("https://x.example/live/index.m3u8?token=1");
        assert!(build_track(&hls).is_none());
        let mut nourl = station_json();
        nourl["url_resolved"] = json!("");
        nourl["url"] = json!("ftp://x.example/s");
        assert!(build_track(&nourl).is_none());
        let mut noname = station_json();
        noname["name"] = json!("   ");
        assert!(build_track(&noname).is_none());
        let mut baduuid = station_json();
        baduuid["stationuuid"] = json!("nope");
        assert!(build_track(&baduuid).is_none());
    }

    #[test]
    fn a_station_becomes_a_live_track_that_plays_from_the_station() {
        let t = build_track(&station_json()).unwrap();
        assert_eq!(t["info"]["title"], "Jazz FM");
        assert_eq!(t["info"]["author"], "Thailand • jazz, smooth jazz, lounge");
        assert_eq!(t["info"]["isStream"], true);
        assert_eq!(t["info"]["isSeekable"], false);
        assert_eq!(t["info"]["length"], 0);
        assert_eq!(t["info"]["uri"], "https://jazz.example/");
        assert_eq!(t["info"]["artworkUrl"], "https://jazz.example/logo.png");
        assert_eq!(t["info"]["identifier"], UUID);
        assert_eq!(t["info"]["sourceName"], "radio");
        assert!(t["info"].get("aw").is_none());
        let info = info_of(&t);
        assert_eq!(info["aw"]["play"], format!("{PREFIX}{UUID}"));
        assert_eq!(info["aw"]["via"], "radio");
        assert_eq!(t["pluginInfo"]["source"], "radio");
    }

    #[test]
    fn missing_details_get_sensible_defaults() {
        let mut s = station_json();
        s["homepage"] = json!("");
        s["favicon"] = json!("javascript:alert(1)");
        s["tags"] = json!("");
        s["country"] = json!("");
        let t = build_track(&s).unwrap();
        assert_eq!(t["info"]["uri"], format!("https://www.radio-browser.info/history/{UUID}"));
        assert!(t["info"]["artworkUrl"].is_null());
        assert_eq!(t["info"]["author"], "Radio");
        s["country"] = json!("Japan");
        assert_eq!(author_of(&s), "Japan");
        s["country"] = json!("");
        s["tags"] = json!("news, talk");
        assert_eq!(author_of(&s), "news, talk");
    }

    #[test]
    fn playlists_give_their_first_stream() {
        let pls = "[playlist]\nNumberOfEntries=2\nFile1=http://s1.example:8000/live\nTitle1=Jazz\nFile2=http://s2.example/live\nVersion=2\n";
        assert_eq!(first_stream_in_playlist(pls).as_deref(), Some("http://s1.example:8000/live"));
        let m3u = "#EXTM3U\n#EXTINF:-1,Jazz\nhttps://s.example/live.aac\n";
        assert_eq!(first_stream_in_playlist(m3u).as_deref(), Some("https://s.example/live.aac"));
        assert_eq!(first_stream_in_playlist("file1=ftp://x\nnothing here"), None);
        assert_eq!(first_stream_in_playlist(""), None);
    }

    #[test]
    fn the_play_address_gets_the_live_mark_and_hls_is_refused() {
        let a = agent();
        assert_eq!(finish_address(&a, "http://stream.example/jazz.mp3?x=1").unwrap(), format!("http://stream.example/jazz.mp3?x=1{LIVE_MARK}"));
        assert!(finish_address(&a, "https://x.example/live/index.m3u8").unwrap_err().contains("HLS"));
        assert!(finish_address(&a, "ftp://x.example/s").unwrap_err().contains("no usable"));
        assert!(finish_address(&a, "").is_err());
    }

    #[test]
    fn play_tokens_only_take_real_uuids() {
        assert!(resolve_play("https://example.com/a.mp3").is_none(), "other URLs are not ours");
        let e = resolve_play("aw-radio:../../x").unwrap().unwrap_err();
        assert!(e.contains("valid station id"), "{e}");
        let e = resolve_play("aw-radio:").unwrap().unwrap_err();
        assert!(e.contains("valid station id"), "{e}");
    }

    #[test]
    fn server_lists_are_read_safely() {
        let v = json!([{"name": "de1.api.radio-browser.info", "ip": "1.2.3.4"}, {"name": "DE1.api.radio-browser.info"}, {"name": "evil.example"},
                       {"name": "a b.api.radio-browser.info"}, {"ip": "x"}, {"name": "fi1.api.radio-browser.info"}]);
        assert_eq!(servers_from(&v), vec!["https://de1.api.radio-browser.info", "https://fi1.api.radio-browser.info"]);
        assert!(servers_from(&json!({})).is_empty());
    }

    #[test]
    fn the_result_limit_has_a_default() {
        assert!((1..=30).contains(&result_limit()));
    }
}
