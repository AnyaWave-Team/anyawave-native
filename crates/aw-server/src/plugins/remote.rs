//! Remote plugins (protocol `aw-plugin/1`): separate programs that talk to the server over HTTP + JSON.
//! They can be written in any language and never run inside the server process, so a crash, a hang or a bug in a
//! plugin cannot stop the server. Full description: docs/plugin-protocol.md.
//!
//! A plugin is described by a manifest (a JSON file in AW_PLUGIN_DIR, default "plugins.d", and/or the AW_REMOTE_PLUGINS
//! environment variable). Three things can be used, each one optional:
//!   events    the server POSTs every selected player event to {url}/events (fire and forget, never blocks the server)
//!   sources   identifiers that start with one of `prefixes` (or links on one of `hosts`) are loaded by POSTing
//!             them to {url}/load; the answer lists tracks (with their own audio URL, or metadata only)
//!   rest      GET/POST/... /v4/plugins/{name}/{path} (with the server password) is forwarded to {url}/rest/{path}
//! The plugin's own token is sent as the Authorization header; the server password is NEVER sent to a plugin.
use aw_engine::say;
use super::{resolve, Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};
use std::{
    io::Read,
    sync::{mpsc::{sync_channel, Receiver, SyncSender}, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const PROTOCOL: &str = "aw-plugin/1";
/// names that belong to the built-in plugins
const RESERVED: [&str; 16] = ["soundcloud", "youtube", "youtubemusic", "spotify", "applemusic", "deezer", "tidal", "audius", "bandcamp",
    "qqmusic", "joox", "amazonmusic", "radio", "mixcloud", "http", "remote"];
const MAX_PLUGINS: usize = 20;
/// events waiting for one plugin; when it is full new events for that plugin are dropped (the server never waits)
const QUEUE: usize = 256;
const MAX_REPLY: u64 = 2_000_000;

#[derive(Clone, Debug)]
pub struct Manifest {
    pub name: &'static str,
    pub desc: &'static str,
    /// base URL without a trailing slash
    pub url: String,
    pub token: String,
    pub prefixes: Vec<String>,
    pub hosts: Vec<String>,
    pub events: Vec<String>,
    pub timeout: Duration,
}

fn leak(s: &str) -> &'static str { Box::leak(s.to_string().into_boxed_str()) }

fn now_ms() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0) }

fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 32 && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

fn strings(v: &Value, key: &str) -> Vec<String> {
    v[key].as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
        .unwrap_or_default()
}

pub fn parse_manifest(v: &Value) -> Result<Manifest, String> {
    let name = v["name"].as_str().ok_or("missing \"name\"")?.trim();
    if !valid_name(name) { return Err(format!("bad name '{name}' (1-32 characters: a-z 0-9 - _)")); }
    if RESERVED.contains(&name) { return Err(format!("the name '{name}' is reserved for a built-in plugin")); }
    if let Some(p) = v["protocol"].as_str() {
        if p != PROTOCOL { return Err(format!("plugin '{name}' uses protocol '{p}', this server speaks {PROTOCOL}")); }
    }
    let url = v["url"].as_str().ok_or_else(|| format!("plugin '{name}': missing \"url\""))?.trim().trim_end_matches('/').to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!("plugin '{name}': \"url\" must start with http:// or https://"));
    }
    let prefixes = strings(v, "prefixes");
    let hosts: Vec<String> = strings(v, "hosts").into_iter().map(|h| h.to_ascii_lowercase()).collect();
    let events = strings(v, "events");
    if prefixes.len() > 20 || hosts.len() > 20 || events.len() > 20 {
        return Err(format!("plugin '{name}': at most 20 prefixes, hosts and events each"));
    }
    let timeout_ms = v["timeoutMs"].as_u64().unwrap_or(8000).clamp(500, 30_000);
    let desc: String = v["description"].as_str().unwrap_or("remote plugin").chars().take(120).collect();
    Ok(Manifest {
        name: leak(name),
        desc: leak(&desc),
        url,
        token: v["token"].as_str().unwrap_or("").to_string(),
        prefixes,
        hosts,
        events,
        timeout: Duration::from_millis(timeout_ms),
    })
}

fn add_value(origin: &str, v: &Value, out: &mut Vec<Manifest>, warns: &mut Vec<String>) {
    if out.len() >= MAX_PLUGINS {
        warns.push(format!("{origin}: more than {MAX_PLUGINS} remote plugins, the rest is ignored"));
        return;
    }
    match parse_manifest(v) {
        Ok(m) => {
            if out.iter().any(|x| x.name == m.name) {
                warns.push(format!("{origin}: plugin '{}' is defined twice, the second one is ignored", m.name));
            } else {
                out.push(m);
            }
        }
        Err(e) => warns.push(format!("{origin}: {e}")),
    }
}

/// Manifests from AW_PLUGIN_DIR (*.json, default "plugins.d") and from AW_REMOTE_PLUGINS (one object or an array),
/// plus a list of problems to print at start-up. A missing default directory is not a problem.
pub fn load_manifests() -> (Vec<Manifest>, Vec<String>) {
    let mut out: Vec<Manifest> = Vec::new();
    let mut warns: Vec<String> = Vec::new();

    let dir_set = std::env::var("AW_PLUGIN_DIR").ok();
    let dir = dir_set.clone().unwrap_or_else(|| "plugins.d".to_string());
    match std::fs::read_dir(&dir) {
        Ok(rd) => {
            let mut files: Vec<std::path::PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path())
                .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json")).collect();
            files.sort();
            for f in files {
                let origin = f.display().to_string();
                match std::fs::read_to_string(&f) {
                    Ok(t) => match serde_json::from_str::<Value>(&t) {
                        Ok(v) => add_value(&origin, &v, &mut out, &mut warns),
                        Err(e) => warns.push(format!("{origin}: not valid JSON ({e})")),
                    },
                    Err(e) => warns.push(format!("{origin}: cannot be read ({e})")),
                }
            }
        }
        Err(e) => {
            if dir_set.is_some() { warns.push(format!("AW_PLUGIN_DIR '{dir}': {e}")); }
        }
    }

    if let Ok(t) = std::env::var("AW_REMOTE_PLUGINS") {
        if !t.trim().is_empty() {
            match serde_json::from_str::<Value>(&t) {
                Ok(Value::Array(a)) => { for v in &a { add_value("AW_REMOTE_PLUGINS", v, &mut out, &mut warns); } }
                Ok(v) => add_value("AW_REMOTE_PLUGINS", &v, &mut out, &mut warns),
                Err(e) => warns.push(format!("AW_REMOTE_PLUGINS: not valid JSON ({e})")),
            }
        }
    }
    (out, warns)
}

/// one line for the start-up log; never contains the token or URL credentials
pub fn summary(m: &Manifest) -> String {
    let rest = m.url.split("://").nth(1).unwrap_or("");
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    format!("{} | sources: {} | events: {}",
        host,
        if m.prefixes.is_empty() && m.hosts.is_empty() { "none".to_string() } else { m.prefixes.iter().chain(m.hosts.iter()).cloned().collect::<Vec<_>>().join(", ") },
        if m.events.is_empty() { "none".to_string() } else { m.events.join(", ") })
}

// ------------------------------------------------------------------ state
static MANIFESTS: OnceLock<Vec<Manifest>> = OnceLock::new();
static SINKS: OnceLock<Vec<Sink>> = OnceLock::new();

struct Sink {
    events: Vec<String>,
    tx: SyncSender<String>,
}

/// Remember the manifests and start one event-delivery thread per plugin that asked for events.
pub fn start(ms: Vec<Manifest>) {
    let mut sinks: Vec<Sink> = Vec::new();
    for m in &ms {
        if m.events.is_empty() { continue; }
        let (tx, rx) = sync_channel::<String>(QUEUE);
        let mm = m.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("aw-plugin-events-{}", m.name))
            .spawn(move || event_worker(mm, rx));
        match spawned {
            Ok(_) => sinks.push(Sink { events: m.events.clone(), tx }),
            Err(e) => tracing::warn!(easy = %say!(en: "Plugin {n} gets no events ({e})", th: "ปลั๊กอิน {n} จะไม่ได้รับเหตุการณ์ ({e})", es: "El plugin {n} no recibe eventos ({e})", n = m.name), "plugin '{}': could not start the event thread: {e}", m.name),
        }
    }
    let _ = SINKS.set(sinks);
    let _ = MANIFESTS.set(ms);
}

fn describe_err(e: &ureq::Error) -> String {
    match e {
        ureq::Error::Status(c, _) => format!("HTTP {c}"),
        ureq::Error::Transport(t) => t.kind().to_string(),
    }
}

fn event_worker(m: Manifest, rx: Receiver<String>) {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(3))
        .timeout(Duration::from_secs(5))
        .build();
    let url = format!("{}/events", m.url);
    let mut last_warn: Option<Instant> = None;
    let mut failed = 0u32;
    while let Ok(body) = rx.recv() {
        let mut req = agent.post(&url).set("Content-Type", "application/json");
        if !m.token.is_empty() { req = req.set("Authorization", &m.token); }
        if let Err(e) = req.send_string(&body) {
            failed += 1;
            let due = last_warn.map(|t| t.elapsed() >= Duration::from_secs(30)).unwrap_or(true);
            if due {
                tracing::warn!(easy = %say!(en: "Plugin {n} did not take {failed} events", th: "ปลั๊กอิน {n} ไม่รับเหตุการณ์ {failed} รายการ", es: "El plugin {n} no aceptó {failed} eventos", n = m.name), "plugin '{}': {failed} event(s) could not be delivered ({})", m.name, describe_err(&e));
                last_warn = Some(Instant::now());
                failed = 0;
            }
        }
    }
}

fn wants(events: &[String], ty: &str) -> bool {
    events.iter().any(|e| e == "*" || e == ty || format!("{e}Event") == ty)
}

fn envelope(ev: &Value) -> String {
    json!({"protocol": PROTOCOL, "time": now_ms(), "event": ev}).to_string()
}

/// Called for every player event. Never blocks: a full queue drops the event for that plugin.
pub fn publish(ev: &Value) {
    let Some(sinks) = SINKS.get() else { return };
    if sinks.is_empty() { return; }
    let ty = ev["type"].as_str().unwrap_or("");
    let mut body: Option<String> = None;
    for s in sinks {
        if !wants(&s.events, ty) { continue; }
        let b = body.get_or_insert_with(|| envelope(ev)).clone();
        let _ = s.tx.try_send(b);
    }
}

/// for /v4/info "plugins"
pub fn describe() -> Vec<Value> {
    MANIFESTS.get()
        .map(|v| v.iter().map(|m| json!({"name": m.name, "version": PROTOCOL, "description": m.desc})).collect())
        .unwrap_or_default()
}

// ------------------------------------------------------------------ sources
/// Lavalink track for one track object of a plugin answer. With "audioUrl" the player opens that URL directly;
/// without it the audio is matched on SoundCloud (or Audius) from title, author and length when it is played.
pub fn to_track(src: &'static str, t: &Value) -> Option<Value> {
    let title = t["title"].as_str()?.trim();
    if title.is_empty() { return None; }
    let title: String = title.chars().take(300).collect();
    let author: String = t["author"].as_str().unwrap_or("Unknown").chars().take(200).collect();
    let length_ms = t["lengthMs"].as_u64().unwrap_or(0);
    let audio = t["audioUrl"].as_str().map(|u| u.trim()).filter(|u| u.starts_with("http://") || u.starts_with("https://"));
    let uri = t["uri"].as_str().or(audio).unwrap_or("").to_string();
    let identifier = t["identifier"].as_str().map(|s| s.to_string()).unwrap_or_else(|| uri.clone());
    let (play, via) = match audio {
        Some(u) => (u.to_string(), "direct"),
        None => (resolve::play_url(src, &title, &author, length_ms), "match"),
    };
    let info = json!({
        "identifier": identifier, "isSeekable": true, "author": author, "length": length_ms,
        "isStream": false, "position": 0, "title": title, "uri": uri,
        "artworkUrl": t["artworkUrl"].as_str(), "isrc": t["isrc"].as_str(), "sourceName": src,
        "aw": {"src": src, "play": play, "via": via}
    });
    Some(crate::make_track(info, json!({})))
}

fn tracks_of(src: &'static str, v: &Value) -> Vec<Value> {
    v.as_array().map(|a| a.iter().filter_map(|t| to_track(src, t)).take(100).collect()).unwrap_or_default()
}

/// the answer of POST {url}/load
pub fn parse_load_reply(src: &'static str, v: &Value) -> Result<Loaded, String> {
    match v["type"].as_str() {
        Some("track") => to_track(src, &v["track"]).map(Loaded::Track).ok_or_else(|| format!("{src}: the track needs a \"title\"")),
        Some("search") => Ok(Loaded::Search(tracks_of(src, &v["tracks"]))),
        Some("playlist") => {
            let tracks = tracks_of(src, &v["tracks"]);
            if tracks.is_empty() { return Err(format!("{src}: the playlist has no valid tracks")); }
            let name: String = v["name"].as_str().unwrap_or("Playlist").chars().take(200).collect();
            Ok(Loaded::Playlist { name, tracks })
        }
        Some("empty") => Ok(Loaded::Empty),
        Some("error") => {
            let msg: String = v["message"].as_str().unwrap_or("the plugin reported an error").chars().take(300).collect();
            Err(format!("{src}: {msg}"))
        }
        _ => Err(format!("{src}: the answer has no valid \"type\" (track, search, playlist, empty or error)")),
    }
}

pub struct RemoteSource {
    m: Manifest,
}

impl RemoteSource {
    pub fn new(m: Manifest) -> Self { Self { m } }
}

impl Plugin for RemoteSource {
    fn name(&self) -> &'static str { self.m.name }
    fn describes(&self) -> &'static str { self.m.desc }
    fn source_name(&self) -> &'static str { self.m.name }
    fn handles(&self, id: &str) -> bool {
        if self.m.prefixes.iter().any(|p| id.starts_with(p.as_str())) { return true; }
        if self.m.hosts.is_empty() { return false; }
        match sc::host_of(id) {
            Some(h) => {
                let h = h.split(':').next().unwrap_or("").to_string();
                self.m.hosts.iter().any(|x| h == *x || h.ends_with(&format!(".{x}")))
            }
            None => false,
        }
    }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(Duration::from_secs(3))
            .timeout(self.m.timeout)
            .build();
        let mut req = agent.post(&format!("{}/load", self.m.url)).set("Content-Type", "application/json");
        if !self.m.token.is_empty() { req = req.set("Authorization", &self.m.token); }
        let body = json!({"protocol": PROTOCOL, "identifier": id}).to_string();
        let text = match req.send_string(&body) {
            Ok(r) => r.into_string().map_err(|e| format!("{}: unreadable answer ({e})", self.m.name))?,
            Err(ureq::Error::Status(c, _)) => return Err(format!("{}: the plugin answered HTTP {c}", self.m.name)),
            Err(ureq::Error::Transport(t)) => return Err(format!("{}: the plugin is unreachable ({})", self.m.name, t.kind())),
        };
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("{}: the answer is not JSON ({e})", self.m.name))?;
        parse_load_reply(self.m.name, &v)
    }
}

// ------------------------------------------------------------------ custom REST: /v4/plugins/{name}/{path}
pub struct Reply {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

/// only plain path parts: no "..", no encoded dots or slashes, no control characters
fn safe_rest(rest: &str) -> bool {
    let low = rest.to_ascii_lowercase();
    rest.len() <= 500
        && !rest.contains("..")
        && !low.contains("%2e")
        && !low.contains("%2f")
        && !low.contains("%5c")
        && rest.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '~' | '%' | '-'))
}

fn reply_from(r: ureq::Response) -> Reply {
    let status = r.status();
    let content_type = r.header("content-type").unwrap_or("application/json").to_string();
    let mut body = Vec::new();
    let _ = r.into_reader().take(MAX_REPLY).read_to_end(&mut body);
    Reply { status, content_type, body }
}

/// Forward one request to a plugin. Err((status, message)) when it cannot even be tried or the plugin is unreachable;
/// whatever the plugin answers (including 4xx/5xx) is passed on as a Reply.
pub fn proxy(name: &str, method: &str, rest: &str, query: Option<&str>, body: &[u8], content_type: Option<&str>) -> Result<Reply, (u16, String)> {
    let m = MANIFESTS.get().and_then(|v| v.iter().find(|m| m.name == name))
        .ok_or_else(|| (404u16, format!("no plugin named '{name}'")))?;
    if !matches!(method, "GET" | "POST" | "PUT" | "PATCH" | "DELETE") {
        return Err((405, "method not allowed".to_string()));
    }
    if !safe_rest(rest) { return Err((400, "bad plugin path".to_string())); }
    let q = match query {
        Some(q) if !q.is_empty() => {
            if q.len() > 2000 || q.chars().any(|c| c.is_control()) { return Err((400, "bad query string".to_string())); }
            format!("?{q}")
        }
        _ => String::new(),
    };
    let url = format!("{}/rest/{}{}", m.url, rest, q);
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(3))
        .timeout(m.timeout)
        .build();
    let mut req = agent.request(method, &url);
    if !m.token.is_empty() { req = req.set("Authorization", &m.token); }
    if let Some(ct) = content_type {
        if !ct.chars().any(|c| c.is_control()) { req = req.set("Content-Type", ct); }
    }
    let res = if body.is_empty() { req.call() } else { req.send_bytes(body) };
    match res {
        Ok(r) => Ok(reply_from(r)),
        Err(ureq::Error::Status(_, r)) => Ok(reply_from(r)),
        Err(ureq::Error::Transport(t)) => Err((502, format!("plugin '{name}' is unreachable ({})", t.kind()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(v: Value) -> Result<Manifest, String> { parse_manifest(&v) }

    #[test]
    fn a_complete_manifest_is_read() {
        let m = manifest(json!({"name":"hello","protocol":"aw-plugin/1","url":"http://127.0.0.1:9100/","token":"t",
            "prefixes":["hello:"],"hosts":["Example.COM"],"events":["TrackEnd"],"timeoutMs":100000})).unwrap();
        assert_eq!(m.name, "hello");
        assert_eq!(m.url, "http://127.0.0.1:9100");
        assert_eq!(m.hosts, vec!["example.com".to_string()]);
        assert_eq!(m.timeout, Duration::from_millis(30_000), "timeout is clamped");
    }

    #[test]
    fn bad_manifests_are_refused_with_a_reason() {
        assert!(manifest(json!({"url":"http://x"})).unwrap_err().contains("name"));
        assert!(manifest(json!({"name":"Bad Name","url":"http://x"})).is_err());
        assert!(manifest(json!({"name":"youtube","url":"http://x"})).unwrap_err().contains("reserved"));
        assert!(manifest(json!({"name":"a","url":"ftp://x"})).unwrap_err().contains("http"));
        assert!(manifest(json!({"name":"a","url":"http://x","protocol":"aw-plugin/9"})).unwrap_err().contains("protocol"));
    }

    #[test]
    fn every_built_in_name_is_reserved() {
        // init() falls back to this list; a new built-in plugin must be added to RESERVED too
        let built_in = include_str!("mod.rs").split("_ => [").nth(1).and_then(|s| s.split(']').next()).unwrap();
        for name in built_in.split(',').map(|s| s.trim().trim_matches('"')) {
            assert!(manifest(json!({"name":name,"url":"http://x"})).unwrap_err().contains("reserved"), "{name}");
        }
    }

    #[test]
    fn events_match_with_or_without_the_event_suffix() {
        let e = vec!["TrackEnd".to_string()];
        assert!(wants(&e, "TrackEndEvent"));
        assert!(!wants(&e, "TrackStartEvent"));
        assert!(wants(&["*".to_string()], "WebSocketClosedEvent"));
        assert!(!wants(&[], "TrackEndEvent"));
    }

    #[test]
    fn a_track_with_audio_url_plays_directly() {
        let t = to_track("hello", &json!({"title":"Song","author":"A","lengthMs":1000,"audioUrl":"https://cdn.example/a.mp3"})).unwrap();
        assert_eq!(t["info"]["sourceName"], "hello");
        let enc = t["encoded"].as_str().unwrap();
        let raw = enc;
        let info: Value = crate::codec::decode(raw).unwrap();
        assert_eq!(info["aw"]["play"], "https://cdn.example/a.mp3");
        assert_eq!(info["aw"]["via"], "direct");
    }

    #[test]
    fn a_track_without_audio_url_is_matched_by_metadata() {
        let t = to_track("hello", &json!({"title":"Song","author":"A"})).unwrap();
        let enc = t["encoded"].as_str().unwrap();
        let raw = enc;
        let info: Value = crate::codec::decode(raw).unwrap();
        assert!(info["aw"]["play"].as_str().unwrap().starts_with(resolve::PREFIX));
        assert_eq!(info["aw"]["via"], "match");
        assert!(to_track("hello", &json!({"author":"A"})).is_none(), "a title is required");
        let bad = to_track("hello", &json!({"title":"S","audioUrl":"file:///etc/passwd"})).unwrap();
        let raw = bad["encoded"].as_str().unwrap();
        let info: Value = crate::codec::decode(raw).unwrap();
        assert_eq!(info["aw"]["via"], "match", "only http(s) audio URLs are accepted");
    }

    #[test]
    fn load_answers_are_checked() {
        assert!(matches!(parse_load_reply("p", &json!({"type":"empty"})), Ok(Loaded::Empty)));
        assert!(parse_load_reply("p", &json!({"type":"error","message":"nope"})).err().unwrap().contains("nope"));
        assert!(parse_load_reply("p", &json!({"type":"playlist","tracks":[]})).is_err());
        assert!(parse_load_reply("p", &json!({"foo":1})).is_err());
        match parse_load_reply("p", &json!({"type":"search","tracks":[{"title":"A"},{"title":""},{"x":1}]})) {
            Ok(Loaded::Search(v)) => assert_eq!(v.len(), 1),
            _ => panic!("expected one search result"),
        }
    }

    #[test]
    fn proxy_paths_are_checked() {
        assert!(safe_rest("ping"));
        assert!(safe_rest("a/b-c_d.json"));
        assert!(!safe_rest("../etc/passwd"));
        assert!(!safe_rest("a/%2e%2e/b"));
        assert!(!safe_rest("a b"));
        assert!(!safe_rest(&"a".repeat(501)));
    }

    #[test]
    fn the_summary_hides_credentials() {
        let m = manifest(json!({"name":"x","url":"https://user:pw@plugin.example/base","token":"secret","prefixes":["x:"]})).unwrap();
        let s = summary(&m);
        assert!(s.contains("plugin.example"));
        assert!(!s.contains("pw") && !s.contains("secret"), "{s}");
    }
}
