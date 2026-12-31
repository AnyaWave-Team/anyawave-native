//! SoundCloud via the public web API (api-v2) with a client_id scraped from the site's own scripts.
//! Unofficial: it can break whenever SoundCloud changes its site. Streams are resolved at play time (URLs expire).
//! Short links (on.soundcloud.com, m.soundcloud.com) are followed to the canonical page first.
//! Playable streams: MP3 (progressive or HLS) and, since most tracks only offer it, AAC in fragmented MP4 over HLS.
//! DRM streams (`*-encrypted-hls`) are never played.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";
static CID: Mutex<Option<(String, Instant)>> = Mutex::new(None);

pub fn agent() -> ureq::Agent { agent_waiting(20) }

/// an agent nobody asked for this long is replaced, and one older than this: servers close idle connections
const AGENT_IDLE: Duration = Duration::from_secs(20);
const AGENT_AGE: Duration = Duration::from_secs(60);

/// The same, giving up on a silent server after `read_s` seconds. Callers share it, and with it the open connections:
/// a TLS handshake costs more CPU time than the rest of a search.
pub fn agent_waiting(read_s: u64) -> ureq::Agent {
    struct Shared { read_s: u64, agent: ureq::Agent, born: Instant, used: Instant }
    static AGENTS: Mutex<Vec<Shared>> = Mutex::new(Vec::new());
    let mut g = AGENTS.lock().unwrap_or_else(|e| e.into_inner());
    g.retain(|s| s.used.elapsed() < AGENT_IDLE && s.born.elapsed() < AGENT_AGE);
    let now = Instant::now();
    if let Some(s) = g.iter_mut().find(|s| s.read_s == read_s) { s.used = now; return s.agent.clone(); }
    let agent = new_agent(read_s);
    g.push(Shared { read_s, agent: agent.clone(), born: now, used: now });
    agent
}

/// For audio: how long a silent server is waited for, by how often that was in vain. A server that sends a song never
/// pauses for seconds, but a connection can die without a word: with 20 s the room was silent for as long.
const PATIENCE_S: [u64; 3] = [5, 10, 20];
pub(super) fn patient(tries: usize) -> ureq::Agent { agent_waiting(PATIENCE_S[tries.min(PATIENCE_S.len() - 1)]) }

/// An agent of its own, for requests that must not meet a connection the server has just closed: ureq repeats a GET
/// then, but not a POST.
pub fn new_agent(read_s: u64) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10.min(read_s)))
        .timeout_read(Duration::from_secs(read_s))
        .user_agent(UA)
        .redirects(5)
        .resolver(super::net::resolve)
        // ten uploads are compared at once, and six pieces of each fetched
        .max_idle_connections(96)
        .max_idle_connections_per_host(64)
        .build()
}

fn normalize(u: &str) -> String {
    let s = u.trim();
    if s.starts_with("http://") || s.starts_with("https://") { s.to_string() } else { format!("https://{s}") }
}

fn strip_query(u: &str) -> String {
    u.split(['?', '#']).next().unwrap_or(u).to_string()
}

/// lowercase host of a URL, with or without scheme
pub fn host_of(u: &str) -> Option<String> {
    let s = u.trim();
    let s = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let host = s.split(['/', '?', '#']).next()?;
    Some(host.to_ascii_lowercase())
}

/// true for soundcloud.com and any of its subdomains (on., m., www.), with or without https://
pub fn is_soundcloud(u: &str) -> bool {
    host_of(u).map(|h| h == "soundcloud.com" || h.ends_with(".soundcloud.com")).unwrap_or(false)
}

/// Short links redirect to the real track/playlist page. Follow the redirect and keep scheme+host+path only.
pub fn canonical(a: &ureq::Agent, url: &str) -> Result<String, String> {
    let u = normalize(url);
    let host = host_of(&u).unwrap_or_default();
    if host == "soundcloud.com" { return Ok(strip_query(&u)); }
    let r = a.get(&u).call().map_err(|e| format!("short link: {e}"))?;
    let fin = strip_query(r.get_url());
    if host_of(&fin).map(|h| h == "soundcloud.com").unwrap_or(false) {
        Ok(fin)
    } else {
        Err(format!("short link resolved to a non-SoundCloud page: {fin}"))
    }
}

pub fn enc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { o.push(b as char); } else { o.push_str(&format!("%{:02X}", b)); }
    }
    o
}

/// The body as text. `ureq::Response::into_string` does the same, but looks at the bytes one character at a time.
pub fn body_text(r: ureq::Response) -> Result<String, String> {
    const MAX: u64 = 10 << 20;
    let mut b = Vec::with_capacity(64 * 1024);
    r.into_reader().take(MAX + 1).read_to_end(&mut b).map_err(|e| e.to_string())?;
    if b.len() as u64 > MAX { return Err("the answer is too large".into()); }
    crate::cpushare::pace();
    Ok(String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

fn get_text(a: &ureq::Agent, url: &str) -> Result<String, String> {
    match ask(a, url) {
        Ok(text) => text,
        Err(e) => Err(format!("GET {url}: {e}")),
    }
}

/// SoundCloud answers within half a second. When it has not after this time, the same is asked again beside it.
const ASK_AGAIN: Duration = Duration::from_millis(1500);

/// The text of an answer. Now and then one never comes, or only after many seconds, while the next request is answered at
/// once: the first good answer of two is taken.
#[allow(clippy::result_large_err)]   // the error of ureq is that large
pub(super) fn ask(a: &ureq::Agent, url: &str) -> Result<Result<String, String>, ureq::Error> {
    use std::sync::mpsc::{channel, RecvTimeoutError};
    let (tx, rx) = channel();
    let send = |agent: ureq::Agent| {
        let (url, tx) = (url.to_string(), tx.clone());
        std::thread::Builder::new().name("aw-ask".into()).stack_size(512 * 1024).spawn(move || { let _ = tx.send(agent.get(&url).call().map(body_text)); }).is_ok()
    };
    // no thread to be had: without a second try
    if !send(a.clone()) { return a.get(url).call().map(body_text); }
    let good = |r: &Result<Result<String, String>, ureq::Error>| matches!(r, Ok(Ok(_)) | Err(ureq::Error::Status(..)));
    let first = rx.recv_timeout(ASK_AGAIN);
    // it answered, or the connection broke: that is worth a second try too
    if let Ok(r) = first { if good(&r) { return r; } }
    else if matches!(first, Err(RecvTimeoutError::Timeout)) { tracing::debug!("soundcloud: no answer from {} after {} ms, asking again", endpoint_label(url), ASK_AGAIN.as_millis()); }
    // on a connection of its own
    let again = send(patient(0));
    drop(tx);
    let mut last = None;
    while let Ok(r) = rx.recv() {
        if good(&r) { return r; }
        last = Some(r);
    }
    match last { Some(r) if again => r, _ => a.get(url).call().map(body_text) }
}

/// finds `client_id` followed by a quote/colon/equals and an alphanumeric token (tolerates `client_id:"x"`, `client_id: "x"`, `client_id="x"`)
fn find_cid(js: &str) -> Option<String> {
    let b = js.as_bytes();
    let mut from = 0;
    while let Some(i) = js[from..].find("client_id") {
        let mut p = from + i + "client_id".len();
        while p < b.len() && matches!(b[p], b'"' | b'\'' | b':' | b' ' | b'=') { p += 1; }
        let id: String = js[p..].chars().take_while(|c| c.is_ascii_alphanumeric()).collect();
        if (18..=64).contains(&id.len()) { return Some(id); }
        from = p;
    }
    None
}

/// script URLs referenced by the homepage (src="...sndcdn.com...js"), with a fallback scan of absolute URLs
fn script_urls(html: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("src=\"") {
        let after = &rest[i + 5..];
        let end = after.find('"').unwrap_or(after.len());
        let u = &after[..end];
        if u.contains("sndcdn.com") && u.contains(".js") && !out.iter().any(|x| x == u) { out.push(u.to_string()); }
        rest = &after[end..];
    }
    if out.is_empty() {
        let mut r = html;
        while let Some(i) = r.find("https://") {
            let t = &r[i..];
            let end = t.find(|c: char| c == '"' || c == '\'' || c.is_whitespace()).unwrap_or(t.len());
            let u = &t[..end];
            if u.contains("sndcdn.com") && u.contains(".js") && !out.iter().any(|x| x == u) { out.push(u.to_string()); }
            r = &t[end..];
        }
    }
    out
}

fn fetch_client_id(a: &ureq::Agent) -> Result<String, String> {
    let html = get_text(a, "https://soundcloud.com/")?;
    let scripts = script_urls(&html);
    if scripts.is_empty() { return Err("soundcloud: no script links on the homepage (site layout changed?)".into()); }
    for s in scripts.iter().rev() {
        if let Ok(js) = get_text(a, s) { if let Some(id) = find_cid(&js) { return Ok(id); } }
    }
    Err(format!("soundcloud: client_id not found in {} scripts", scripts.len()))
}

fn client_id(a: &ureq::Agent, force: bool) -> Result<String, String> {
    if !force {
        if let Ok(g) = CID.lock() {
            if let Some((id, t)) = g.as_ref() { if t.elapsed() < Duration::from_secs(6 * 3600) { return Ok(id.clone()); } }
        }
    }
    // many searches can start together: only one of them reads the site, the others use its answer
    static FETCH: Mutex<()> = Mutex::new(());
    let _one = FETCH.lock();
    if let Ok(g) = CID.lock() {
        let fresh = Duration::from_secs(if force { 30 } else { 6 * 3600 });
        if let Some((id, t)) = g.as_ref() { if t.elapsed() < fresh { return Ok(id.clone()); } }
    }
    let id = fetch_client_id(a)?;
    if let Ok(mut g) = CID.lock() { *g = Some((id.clone(), Instant::now())); }
    Ok(id)
}

/// Short, secret-free name of a request for error messages: the API path without host or query string
/// (so neither client_id nor track_authorization can end up in a log or in an answer to a client).
/// Examples: "/resolve", "/search/tracks", "media .../stream/hls".
fn endpoint_label(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let s = no_query.strip_prefix("https://").or_else(|| no_query.strip_prefix("http://")).unwrap_or(no_query);
    let path = match s.find('/') { Some(i) => &s[i..], None => "/" };
    if path.starts_with("/media/") {
        let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
        let n = segs.len();
        if n >= 2 { return format!("media .../{}/{}", segs[n - 2], segs[n - 1]); }
    }
    path.to_string()
}

/// GET an api-v2 URL with client_id appended; refreshes the client_id once on 401/403
fn api(a: &ureq::Agent, base: &str) -> Result<Value, String> { api_with(a, base, |t| serde_json::from_str(t).map_err(|e| format!("json: {e}"))) }

/// every field that `parse_track` and `has_stream` read
const TRACK_FIELDS: [&str; 19] = ["collection", "id", "title", "policy", "user", "username", "full_duration", "duration", "permalink_url", "artwork_url",
    "media", "transcodings", "format", "protocol", "mime_type", "preset", "kind", "url", "track_authorization"];

fn api_with(a: &ureq::Agent, base: &str, parse: impl Fn(&str) -> Result<Value, String>) -> Result<Value, String> {
    let label = endpoint_label(base);
    for attempt in 0..2 {
        let cid = client_id(a, attempt == 1)?;
        let sep = if base.contains('?') { '&' } else { '?' };
        match ask(a, &format!("{base}{sep}client_id={cid}")) {
            Ok(text) => return parse(&text?),
            Err(ureq::Error::Status(c, _)) if (c == 401 || c == 403) && attempt == 0 => continue,
            Err(ureq::Error::Status(404, _)) => return Err(format!("soundcloud: not found (404 from {label})")),
            Err(ureq::Error::Status(c, _)) => return Err(format!("soundcloud: HTTP {c} from {label}")),
            Err(ureq::Error::Transport(t)) => return Err(format!("soundcloud: request to {label} failed: {}", t.kind())),
        }
    }
    Err(format!("soundcloud: request to {label} failed"))
}

#[derive(Clone, Debug)]
pub struct ScTrack {
    pub id: u64,
    pub title: String,
    pub author: String,
    /// of the whole song, also when there is only a preview of it: that tells which song it is
    pub duration_ms: u64,
    /// what can be heard: 30 s of a preview
    pub plays_ms: u64,
    pub permalink: String,
    pub artwork: Option<String>,
    pub preview_only: bool,
    /// only 96 kbit/s, most uploads have 160
    pub low: bool,
    /// where its stream address is asked for, when a search brought it
    door: Option<Door>,
}

/// What a search says about how to open an upload. With it the page of the upload need not be looked up: that is a
/// request less for each, and SoundCloud counts those (HTTP 429 after a few hundred, for all songs from then on).
#[derive(Clone, Debug)]
struct Door { url: String, auth: String, kind: Kind }

fn door_of(v: &Value) -> Option<Door> {
    let (t, kind) = choose(v).ok()?;
    Some(Door { url: t["url"].as_str()?.to_string(), auth: v["track_authorization"].as_str()?.to_string(), kind })
}

const DOOR_KEEP: Duration = Duration::from_secs(30 * 60);
const DOORS_MAX: usize = 1500;
static DOORS: Mutex<Option<HashMap<String, (Door, Instant)>>> = Mutex::new(None);

/// This search result may be opened soon.
pub fn expect(t: &ScTrack) {
    let (Some(d), Ok(mut g)) = (&t.door, DOORS.lock()) else { return };
    let m = g.get_or_insert_with(HashMap::new);
    if m.len() >= DOORS_MAX { m.retain(|_, (_, at)| at.elapsed() < DOOR_KEEP); }
    if m.len() >= DOORS_MAX { m.clear(); }
    m.insert(t.permalink.clone(), (d.clone(), Instant::now()));
}

fn door(permalink: &str) -> Option<Door> {
    DOORS.lock().ok()?.as_ref()?.get(permalink).filter(|(_, at)| at.elapsed() < DOOR_KEEP).map(|(d, _)| d.clone())
}

/// what SoundCloud lets everybody hear of a song that needs a subscription
const PREVIEW_MS: u64 = 30_000;

fn parse_track(v: &Value) -> Option<ScTrack> {
    let id = v["id"].as_u64()?;
    let title = v["title"].as_str()?.to_string();
    if v["policy"] == "BLOCK" { return None; }
    let preview_only = v["policy"] == "SNIP";
    let (whole, plays) = (v["full_duration"].as_u64().filter(|d| *d > 0), v["duration"].as_u64().filter(|d| *d > 0));
    let duration_ms = whole.or(plays).unwrap_or(0);
    Some(ScTrack {
        id,
        title,
        author: v["user"]["username"].as_str().unwrap_or("Unknown").to_string(),
        duration_ms,
        plays_ms: if preview_only { plays.filter(|d| *d < duration_ms).unwrap_or(PREVIEW_MS) } else { duration_ms },
        permalink: v["permalink_url"].as_str()?.to_string(),
        artwork: v["artwork_url"].as_str().map(|s| s.replace("-large.", "-t500x500.")),
        preview_only,
        low: is_low(v),
        door: door_of(v),
    })
}

fn proto_of(t: &Value) -> String { t["format"]["protocol"].as_str().unwrap_or("").to_string() }

/// mime type without parameters, lowercase ("audio/mp4; codecs=..." -> "audio/mp4")
fn mime_of(t: &Value) -> String {
    t["format"]["mime_type"].as_str().unwrap_or("").split(';').next().unwrap_or("").trim().to_ascii_lowercase()
}

/// plain MP3 only. `audio/mpegurl` is an HLS playlist type (SoundCloud's `abr_sq` transcoding): it contains
/// "mpeg" but its stream endpoint answers 404, so it must not be taken for an MP3 stream.
fn is_mpeg(t: &Value) -> bool { mime_of(t) == "audio/mpeg" }

/// AAC-LC in fragmented MP4 over plain (unencrypted) HLS: SoundCloud's `aac_160k` / `aac_96k` presets
fn is_aac_hls(t: &Value) -> bool {
    if proto_of(t) != "hls" || mime_of(t) != "audio/mp4" { return false; }
    let mime = t["format"]["mime_type"].as_str().unwrap_or("");
    mime.contains("mp4a.40.2") || t["preset"].as_str().unwrap_or("").starts_with("aac")
}

/// true when a track object offers a stream we can actually play: MP3 (progressive or HLS) or AAC over HLS.
/// Tracks that only offer `*-encrypted-hls` (DRM) or `audio/mpegurl` return false. If the object carries no
/// `media.transcodings` at all (playlist stubs) we cannot tell, so it is treated as playable.
pub fn has_stream(v: &Value) -> bool {
    match v["media"]["transcodings"].as_array() {
        Some(tr) => tr.iter().any(|t| (is_mpeg(t) && matches!(proto_of(t).as_str(), "progressive" | "hls")) || is_aac_hls(t)),
        None => true,
    }
}

pub fn search(q: &str, limit: usize) -> Result<Vec<ScTrack>, String> {
    let a = agent();
    let v = api_with(&a, &format!("https://api-v2.soundcloud.com/search/tracks?q={}&limit={}", enc(q), limit), |t| super::slimjson::parse(t, &TRACK_FIELDS))?;
    Ok(v["collection"].as_array().map(|c| c.iter().filter_map(parse_track).collect()).unwrap_or_default())
}

/// Like `search`, but drops results that have no playable stream (DRM-only uploads), so matching and
/// `scsearch:` never pick a track that will fail at playback.
pub fn search_streamable(q: &str, limit: usize) -> Result<Vec<ScTrack>, String> {
    let a = agent();
    let v = api_with(&a, &format!("https://api-v2.soundcloud.com/search/tracks?q={}&limit={}", enc(q), limit), |t| super::slimjson::parse(t, &TRACK_FIELDS))?;
    Ok(v["collection"].as_array()
        .map(|c| c.iter().filter(|t| has_stream(t)).filter_map(parse_track).collect())
        .unwrap_or_default())
}

pub enum Resolved { Track(ScTrack), Playlist { name: String, tracks: Vec<ScTrack> } }

pub fn resolve(url: &str) -> Result<Resolved, String> {
    let a = agent();
    let url = canonical(&a, url)?;
    let v = api(&a, &format!("https://api-v2.soundcloud.com/resolve?url={}", enc(&url)))?;
    match v["kind"].as_str() {
        Some("track") => parse_track(&v).map(Resolved::Track).ok_or_else(|| "soundcloud: track unavailable".to_string()),
        Some("playlist") | Some("system-playlist") => {
            let name = v["title"].as_str().unwrap_or("Playlist").to_string();
            let items = v["tracks"].as_array().cloned().unwrap_or_default();
            // playlist entries past the first few are stubs ({id, kind}); fetch them in chunks, keep order
            let ids: Vec<u64> = items.iter().filter_map(|t| t["id"].as_u64()).take(100).collect();
            let mut full: std::collections::HashMap<u64, ScTrack> = std::collections::HashMap::new();
            for t in items.iter().filter_map(parse_track) { full.insert(t.id, t); }
            let missing: Vec<u64> = ids.iter().copied().filter(|i| !full.contains_key(i)).collect();
            for chunk in missing.chunks(30) {
                let list = chunk.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
                if let Ok(arr) = api(&a, &format!("https://api-v2.soundcloud.com/tracks?ids={list}")) {
                    for t in arr.as_array().into_iter().flatten().filter_map(parse_track) { full.insert(t.id, t); }
                }
            }
            let tracks: Vec<ScTrack> = ids.iter().filter_map(|i| full.remove(i)).collect();
            if tracks.is_empty() { Err("soundcloud: empty playlist".into()) } else { Ok(Resolved::Playlist { name, tracks }) }
        }
        Some("user") => {
            let id = v["id"].as_u64().ok_or("soundcloud: profile without an id")?;
            let list = api(&a, &format!("https://api-v2.soundcloud.com/users/{id}/tracks?limit=50"))?;
            let tracks: Vec<ScTrack> = list["collection"].as_array().into_iter().flatten().filter(|t| has_stream(t)).filter_map(parse_track).collect();
            if tracks.is_empty() { return Err("soundcloud: this profile has no playable tracks".into()); }
            Ok(Resolved::Playlist { name: format!("{} - tracks", v["username"].as_str().unwrap_or("SoundCloud profile")), tracks })
        }
        _ => Err("soundcloud: unsupported link (only tracks, playlists and profiles)".into()),
    }
}

#[derive(Clone)]
pub enum Stream { Progressive(String), Hls { url: String, ext: &'static str } }

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind { Progressive, HlsMp3, HlsAac }

/// pick a transcoding: MP3 progressive, then MP3 HLS, then AAC HLS (160k preferred over 96k)
fn choose(v: &Value) -> Result<(Value, Kind), String> {
    let tr = v["media"]["transcodings"].as_array()
        .ok_or_else(|| "soundcloud: no transcodings (track not streamable?)".to_string())?;
    if let Some(t) = tr.iter().find(|t| proto_of(t) == "progressive" && is_mpeg(t)) { return Ok((t.clone(), Kind::Progressive)); }
    if let Some(t) = tr.iter().find(|t| proto_of(t) == "hls" && is_mpeg(t)) { return Ok((t.clone(), Kind::HlsMp3)); }
    let aac: Vec<&Value> = tr.iter().filter(|t| is_aac_hls(t)).collect();
    let best = aac.iter().find(|t| t["preset"].as_str().unwrap_or("").contains("160")).or_else(|| aac.first());
    if let Some(t) = best { return Ok(((**t).clone(), Kind::HlsAac)); }
    let avail: Vec<String> = tr.iter()
        .map(|t| format!("{}/{}", proto_of(t), t["format"]["mime_type"].as_str().unwrap_or("?")))
        .collect();
    // every offered stream is cbc-/ctr-encrypted-hls = DRM-protected; there is nothing we can play
    if !tr.is_empty() && tr.iter().all(|t| proto_of(t).contains("encrypted")) {
        return Err(format!("soundcloud: this track only has DRM-encrypted streams (not playable) (available: {})", avail.join(", ")));
    }
    Err(format!("soundcloud: no playable stream, only MP3 and AAC-over-HLS are supported (available: {})", avail.join(", ")))
}

fn is_low(v: &Value) -> bool {
    choose(v).is_ok_and(|(t, kind)| kind == Kind::HlsAac && !t["preset"].as_str().unwrap_or("").contains("160"))
}

/// Resolve a permalink to a playable media URL (done on the producer thread right before playback).
pub fn stream_for_permalink(a: &ureq::Agent, permalink: &str) -> Result<Stream, String> {
    let ask = |d: &Door| -> Result<String, String> {
        let j = api(a, &format!("{}?track_authorization={}", d.url, enc(&d.auth)))?;
        Ok(j["url"].as_str().ok_or("soundcloud: no stream url")?.to_string())
    };
    let known = door(permalink).and_then(|d| match ask(&d) {
        Ok(u) => Some((u, d.kind)),
        Err(e) => { tracing::debug!("{e}: looking the upload up again"); None }
    });
    let (u, kind) = match known {
        Some(k) => k,
        None => {
            let canon = canonical(a, permalink)?;
            let v = api(a, &format!("https://api-v2.soundcloud.com/resolve?url={}", enc(&canon)))?;
            let (t, kind) = choose(&v)?;
            let url = t["url"].as_str().ok_or("soundcloud: transcoding without url")?.to_string();
            let d = Door { url, auth: v["track_authorization"].as_str().unwrap_or("").to_string(), kind };
            (ask(&d)?, d.kind)
        }
    };
    let s = match kind {
        Kind::Progressive => Stream::Progressive(u),
        Kind::HlsMp3 => Stream::Hls { url: u, ext: "mp3" },
        Kind::HlsAac => Stream::Hls { url: u, ext: "aac" },
    };
    if let Ok(mut g) = RECENT.lock() {
        g.retain(|(p, _, t)| t.elapsed() < STREAM_KEEP && p != permalink);
        if g.len() >= STREAMS_MAX { g.remove(0); }
        g.push((permalink.to_string(), s.clone(), Instant::now()));
    }
    Ok(s)
}

/// stream addresses are signed for a while; asking for one takes two requests
const STREAM_KEEP: Duration = Duration::from_secs(120);
const STREAMS_MAX: usize = 60;
static RECENT: Mutex<Vec<(String, Stream, Instant)>> = Mutex::new(Vec::new());

/// The stream address of an upload that was asked for in the last two minutes. It is given once: when it does not work
/// any more the next caller asks again.
pub(super) fn recent_stream(permalink: &str) -> Option<Stream> {
    let mut g = RECENT.lock().ok()?;
    let i = g.iter().position(|(p, _, t)| p == permalink && t.elapsed() < STREAM_KEEP)?;
    Some(g.remove(i).1)
}

/// Step-by-step check of one link. Never returns secrets (client_id is reported by length only).
pub fn diagnose(url: &str) -> Value {
    let a = agent();
    let mut log: Vec<Value> = Vec::new();
    let fail = |log: Vec<Value>, step: &str, e: String| json!({"ok": false, "failedAt": step, "error": e, "steps": log});

    let canon = match canonical(&a, url) {
        Ok(c) => { log.push(json!({"step": "canonical", "url": c})); c }
        Err(e) => return fail(log, "canonical", e),
    };
    match client_id(&a, false) {
        Ok(id) => log.push(json!({"step": "client_id", "length": id.len()})),
        Err(e) => return fail(log, "client_id", e),
    }
    let v = match api(&a, &format!("https://api-v2.soundcloud.com/resolve?url={}", enc(&canon))) {
        Ok(v) => v,
        Err(e) => return fail(log, "resolve", e),
    };
    let trs: Vec<Value> = v["media"]["transcodings"].as_array().cloned().unwrap_or_default();
    let kinds: Vec<Value> = trs.iter().map(|t| json!({"protocol": t["format"]["protocol"], "mime": t["format"]["mime_type"], "preset": t["preset"]})).collect();
    log.push(json!({"step": "resolve", "kind": v["kind"], "title": v["title"], "policy": v["policy"], "transcodings": kinds}));

    match choose(&v) {
        Ok((t, kind)) => {
            let proto = match kind { Kind::Progressive => "progressive", Kind::HlsMp3 => "hls-mp3", Kind::HlsAac => "hls-aac" };
            log.push(json!({"step": "choose", "protocol": proto, "mime": t["format"]["mime_type"]}));
        }
        Err(e) => return fail(log, "choose", e),
    }
    match stream_for_permalink(&a, &canon) {
        Ok(Stream::Progressive(_)) => log.push(json!({"step": "stream", "type": "progressive", "ok": true})),
        Ok(Stream::Hls { ext, .. }) => log.push(json!({"step": "stream", "type": "hls", "codec": ext, "ok": true})),
        Err(e) => return fail(log, "stream", e),
    }
    json!({"ok": true, "steps": log})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tc(protocol: &str, mime: &str) -> Value { json!({"format": {"protocol": protocol, "mime_type": mime}, "url": "https://example.invalid/x"}) }
    fn aac(preset: &str) -> Value {
        json!({"preset": preset, "format": {"protocol": "hls", "mime_type": "audio/mp4; codecs=\"mp4a.40.2\""}, "url": "https://example.invalid/x"})
    }
    fn track(parts: Vec<Value>) -> Value { json!({"media": {"transcodings": parts}}) }

    #[test]
    fn a_preview_is_as_long_as_what_is_heard_of_it() {
        let t = |policy: &str, duration: u64| parse_track(&json!({"id": 1, "title": "Song", "policy": policy, "duration": duration, "full_duration": 266_800, "permalink_url": "https://soundcloud.com/a/b"})).unwrap();
        let p = t("SNIP", 30_000);
        assert_eq!((p.preview_only, p.plays_ms, p.duration_ms), (true, 30_000, 266_800));
        assert_eq!(t("SNIP", 266_800).plays_ms, 30_000, "the whole song is not what is heard");
        assert_eq!((t("ALLOW", 266_800).plays_ms, t("ALLOW", 266_800).preview_only), (266_800, false));
    }

    #[test]
    fn mpegurl_is_not_an_mp3_stream() {
        assert!(!is_mpeg(&tc("hls", "audio/mpegurl")));
        assert!(is_mpeg(&tc("progressive", "audio/mpeg")));
    }

    #[test]
    fn mpegurl_only_track_is_not_streamable_and_gives_a_clear_error() {
        let v = track(vec![tc("hls", "audio/mpegurl")]);
        assert!(!has_stream(&v));
        let e = choose(&v).expect_err("must not pick mpegurl");
        assert!(e.contains("no playable stream"), "{e}");
    }

    #[test]
    fn aac_hls_is_playable_and_160k_wins() {
        let v = track(vec![aac("aac_96k"), aac("aac_160k"), tc("hls", "audio/mpegurl")]);
        assert!(has_stream(&v));
        let (t, kind) = choose(&v).unwrap();
        assert_eq!(kind, Kind::HlsAac);
        assert_eq!(t["preset"], "aac_160k");
    }

    #[test]
    fn mp3_track_still_prefers_progressive() {
        let v = track(vec![tc("hls", "audio/mpeg"), tc("progressive", "audio/mpeg"), aac("aac_160k")]);
        assert!(has_stream(&v));
        let (t, kind) = choose(&v).unwrap();
        assert_eq!(kind, Kind::Progressive);
        assert_eq!(t["format"]["protocol"], "progressive");
    }

    #[test]
    fn drm_only_track_is_refused() {
        let v = track(vec![tc("cbc-encrypted-hls", "audio/mp4; codecs=\"mp4a.40.2\""), tc("ctr-encrypted-hls", "audio/mp4; codecs=\"mp4a.40.2\"")]);
        assert!(!has_stream(&v));
        let e = choose(&v).expect_err("drm must not be chosen");
        assert!(e.contains("DRM"), "{e}");
    }

    #[test]
    fn error_labels_carry_no_secrets() {
        assert_eq!(endpoint_label("https://api-v2.soundcloud.com/resolve?url=x&client_id=SECRET"), "/resolve");
        let l = endpoint_label("https://api-v2.soundcloud.com/media/soundcloud:tracks:1/abc/stream/hls?track_authorization=SECRET");
        assert_eq!(l, "media .../stream/hls");
    }
}
