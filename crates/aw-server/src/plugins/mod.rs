//! Plugin system. A plugin turns an identifier (link or "prefix:query") into Lavalink tracks.
//!
//!   soundcloud   stream + metadata   (always on: it is the audio source for the other plugins)
//!   youtube      metadata            (video / playlist links, ytsearch:)   -> audio is matched on SoundCloud
//!   youtubemusic metadata            (song / album / playlist / artist / radio links, ytmsearch:) -> audio is matched on SoundCloud
//!   spotify      metadata            (track / album / playlist / artist links) -> audio is matched on SoundCloud
//!   applemusic   metadata            (song / album / playlist links, amsearch:) -> audio is matched on SoundCloud
//!   deezer       metadata            (track / album / playlist / artist links, dzsearch:) -> audio is matched on SoundCloud
//!   tidal        metadata            (official TIDAL API, needs AW_TIDAL_CLIENT_ID / _SECRET; links, tidalsearch:) -> audio is matched on SoundCloud
//!   audius       stream + metadata   (track / playlist / album / artist links, ausearch:) -> played from Audius itself
//!   bandcamp     stream + metadata   (track / album pages, bcsearch:) -> played from Bandcamp itself (free MP3 stream)
//!   qqmusic      metadata            (song / album / playlist / toplist / singer links, qqsearch:) -> audio is matched on SoundCloud
//!   joox         metadata            (song / album / artist links, jooxsearch:) -> audio is matched on SoundCloud
//!   amazonmusic  metadata            (track / album / playlist / artist links, no search) -> audio is matched on SoundCloud
//!   radio        live streams        (50,000+ stations from Radio Browser, radiosearch:, radio:<uuid>) -> played from the station itself
//!   mixcloud     DJ mixes / shows      (show / playlist / user links, mcsearch:) -> audio through yt-dlp, AW_MIXCLOUD_AUDIO=1
//!
//! Metadata-only plugins never download audio from their own service (audius and bandcamp are different: they play
//! their own streams; bandcamp stores a hidden `aw-bandcamp:` token and reads the real MP3 URL when the track starts). Each track keeps the ORIGINAL title, artist,
//! cover art and link, and carries a hidden "play" URL (`aw-resolve:...`). When the player opens the track, the engine
//! calls `resolve::resolve_play_url`, which finds the best audio match at that moment (so nothing expires):
//! by name on SoundCloud first, then Audius (resolve.rs), and by sound on both (soundcheck.rs).
//!
//! Remote plugins (any language, separate process, no recompiling): see remote.rs and docs/plugin-protocol.md.
//!
//! Add a plugin: create `plugins/<name>.rs` with a struct that implements `Plugin`, add `mod <name>;` below and one
//! line in `init()`. Nothing else in the server changes.
//!
//! Settings: AW_PLUGINS=youtube,youtubemusic,spotify,applemusic,deezer,tidal,audius,bandcamp,qqmusic,joox,amazonmusic
//!           ,radio,mixcloud (default: all thirteen; soundcloud is always on).
//!           AW_PLUGIN_CACHE_SECONDS=300 (how long a successful load is reused; 0 = off)
//!           AW_AUDIO_FALLBACK=off (turn the Audius fallback off), AW_ARCHIVE=off (do not look in the Internet Archive)
//!           AW_SOUND_CHECK=on (compare uploads with the official 30 s preview; off, or strict = never play another version)
//!           AW_MATCH_FILE=aw-matches.json (matches found so far, reused after a restart; off = in memory only)
//!           AW_PREFETCH=16 (searches at once when a playlist is loaded, to have its audio ready; 0 = off)
//!           AW_PLUGIN_TIMEOUT_SECONDS=30 (a load that takes longer gives an error; 0 = no deadline)
//!           AW_PLUGIN_MAX_PARALLEL=16 (loads running at the same time; more get "busy"; 0 = no limit)
//! A plugin whose service stops answering is paused for a minute at a time (health.rs, `GET /v5/plugins`).
//! Plugin code must not panic: the load runs on its own thread, so a panic only ends that load, but the caller then
//! gets no useful message.
use aw_engine::say;
use crate::bootlog;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{atomic::{AtomicUsize, Ordering}, mpsc::RecvTimeoutError, Mutex, OnceLock},
    time::{Duration, Instant},
};

mod amazonmusic;
mod applemusic;
mod archive;
mod audius;
mod bandcamp;
mod contest;
mod deezer;
mod far;
mod health;
mod joox;
mod matchfile;
mod mixcloud;
mod qqmusic;
mod radio;
mod remote;
mod resolve;
mod soundcheck;
mod soundcloud;
mod spotify;
mod tidal;
mod util;
mod youtube;
mod youtubemusic;
mod ytdirect;

pub enum Loaded {
    Track(Value),
    Playlist { name: String, tracks: Vec<Value> },
    Search(Vec<Value>),
    Empty,
}

pub trait Plugin: Send + Sync {
    fn name(&self) -> &'static str;
    fn describes(&self) -> &'static str;
    /// value of `info.sourceName` for its tracks
    fn source_name(&self) -> &'static str;
    /// cheap check, no network
    fn handles(&self, id: &str) -> bool;
    /// blocking (network): runs on the blocking pool
    fn load(&self, id: &str) -> Result<Loaded, String>;
    /// place of the track that link `id` points at inside the playlist it opened, -1 = none
    fn selected(&self, _id: &str, _p: &Loaded) -> i64 { -1 }
}

static REG: OnceLock<Vec<Box<dyn Plugin>>> = OnceLock::new();

fn registry() -> &'static [Box<dyn Plugin>] {
    REG.get().map(|v| v.as_slice()).unwrap_or(&[])
}

// ------------------------------------------------------------------ load cache
// The same link or search is often asked many times in a row (several servers, retries, queue refills).
// Only successful answers are kept; errors and "empty" are never cached.
static CACHE: Mutex<Option<HashMap<String, (Instant, Value)>>> = Mutex::new(None);
const CACHE_DEFAULT_SECS: u64 = 300;
const CACHE_MAX: usize = 200;

/// Err(raw value) when AW_PLUGIN_CACHE_SECONDS is set but is not a number
fn cache_ttl_from_env() -> Result<Duration, String> {
    match std::env::var("AW_PLUGIN_CACHE_SECONDS") {
        Err(_) => Ok(Duration::from_secs(CACHE_DEFAULT_SECS)),
        Ok(v) => v.trim().parse::<u64>().map(Duration::from_secs).map_err(|_| v),
    }
}

fn cache_ttl() -> Duration {
    static TTL: OnceLock<Duration> = OnceLock::new();
    *TTL.get_or_init(|| cache_ttl_from_env().unwrap_or(Duration::from_secs(CACHE_DEFAULT_SECS)))
}

fn cache_get(id: &str) -> Option<Value> {
    let ttl = cache_ttl();
    if ttl.is_zero() { return None; }
    let g = CACHE.lock().ok()?;
    let (t, v) = g.as_ref()?.get(id)?;
    if t.elapsed() < ttl { Some(v.clone()) } else { None }
}

fn cache_put(id: &str, v: &Value) {
    let ttl = cache_ttl();
    if ttl.is_zero() { return; }
    if let Ok(mut g) = CACHE.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() >= CACHE_MAX { m.retain(|_, (t, _)| t.elapsed() < ttl); }
        if m.len() >= CACHE_MAX { m.clear(); }
        m.insert(id.to_string(), (Instant::now(), v.clone()));
    }
}

// ------------------------------------------------------------------ stability: input check, deadline, parallel cap
fn env_u64(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Err(_) => Ok(default),
        Ok(v) => v.trim().parse::<u64>().map_err(|_| v),
    }
}

const TIMEOUT_DEFAULT_SECS: u64 = 30;
const PARALLEL_DEFAULT: u64 = 16;

struct Limits {
    timeout: Duration,
    max_parallel: usize,
}

fn limits() -> &'static Limits {
    static L: OnceLock<Limits> = OnceLock::new();
    L.get_or_init(|| Limits {
        timeout: Duration::from_secs(env_u64("AW_PLUGIN_TIMEOUT_SECONDS", TIMEOUT_DEFAULT_SECS).unwrap_or(TIMEOUT_DEFAULT_SECS)),
        max_parallel: env_u64("AW_PLUGIN_MAX_PARALLEL", PARALLEL_DEFAULT).unwrap_or(PARALLEL_DEFAULT) as usize,
    })
}

static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

/// One running plugin load. It is given back when the worker thread ends, even if the caller stopped waiting
/// long ago, so slow loads can never pile up without limit.
struct Slot;

impl Slot {
    fn take(max: usize) -> Option<Slot> {
        let before = IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        if max > 0 && before >= max {
            IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
            None
        } else {
            Some(Slot)
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Some(reason) when the identifier must not reach a plugin at all
fn bad_identifier(id: &str) -> Option<&'static str> {
    if id.len() > 2000 { return Some("identifier is too long (2000 characters at most)"); }
    if id.chars().any(|c| c.is_control()) { return Some("identifier contains control characters"); }
    None
}

/// Runs `f` on its own thread and waits at most `d` for the answer (`d` = 0: run it right here, no deadline).
/// A job that overruns keeps running in the background until its own HTTP timeouts end it.
fn run_with_deadline<T: Send + 'static>(d: Duration, f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    if d.is_zero() { return Ok(f()); }
    let (tx, rx) = std::sync::mpsc::channel::<T>();
    let spawned = std::thread::Builder::new().name("aw-plugin-load".to_string()).spawn(move || { let _ = tx.send(f()); });
    if spawned.is_err() { return Err("could not start a worker thread".to_string()); }
    match rx.recv_timeout(d) {
        Ok(v) => Ok(v),
        Err(RecvTimeoutError::Timeout) => Err(format!("took longer than {} s, try again", d.as_secs())),
        Err(RecvTimeoutError::Disconnected) => Err("worker stopped unexpectedly".to_string()),
    }
}

/// the server stops: keep what was found
pub fn shutdown() { resolve::save_now(); }

/// Build the plugin list, print it, and install the audio resolver hook into the engine.
pub fn init() {
    let want: Vec<String> = match std::env::var("AW_PLUGINS") {
        Ok(v) if !v.trim().is_empty() => v.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect(),
        _ => ["youtube", "youtubemusic", "spotify", "applemusic", "deezer", "tidal", "audius", "bandcamp", "qqmusic", "joox", "amazonmusic", "radio", "mixcloud"].iter().map(|s| s.to_string()).collect(),
    };
    let mut reg: Vec<Box<dyn Plugin>> = vec![Box::new(soundcloud::SoundCloud)];
    let mut seen: Vec<String> = Vec::new();
    for w in &want {
        if seen.contains(w) { continue; }
        seen.push(w.clone());
        match w.as_str() {
            "youtube" => reg.push(Box::new(youtube::YouTube)),
            // ahead of "youtube", which takes the links of every YouTube host
            "youtubemusic" | "ytmusic" | "ytm" | "youtube-music" => reg.insert(1, Box::new(youtubemusic::YouTubeMusic)),
            "spotify" => reg.push(Box::new(spotify::Spotify)),
            "applemusic" | "apple" | "apple-music" => reg.push(Box::new(applemusic::AppleMusic)),
            "deezer" => reg.push(Box::new(deezer::Deezer)),
            "tidal" => {
                reg.push(Box::new(tidal::Tidal));
                // the official TIDAL API needs a free developer app; say so at start-up instead of failing later
                if let Some(problem) = tidal::config_problem() { bootlog::warn("Plugin: tidal", &problem, &say!(en: "TIDAL links do not work yet: set AW_TIDAL_CLIENT_ID and AW_TIDAL_CLIENT_SECRET (free, developer.tidal.com)", th: "ลิงก์ TIDAL ยังใช้ไม่ได้: ต้องตั้ง AW_TIDAL_CLIENT_ID กับ AW_TIDAL_CLIENT_SECRET (ฟรีที่ developer.tidal.com)", es: "Los enlaces de TIDAL aún no funcionan: configura AW_TIDAL_CLIENT_ID y AW_TIDAL_CLIENT_SECRET (gratis, developer.tidal.com)")); }
            }
            "audius" => reg.push(Box::new(audius::Audius)),
            "bandcamp" => reg.push(Box::new(bandcamp::Bandcamp)),
            "qqmusic" | "qq" | "qq-music" => reg.push(Box::new(qqmusic::QqMusic)),
            "joox" => reg.push(Box::new(joox::Joox)),
            "amazonmusic" | "amazon" | "amazon-music" => reg.push(Box::new(amazonmusic::AmazonMusic)),
            "radio" | "radiobrowser" | "radio-browser" => reg.push(Box::new(radio::Radio)),
            "mixcloud" => reg.push(Box::new(mixcloud::Mixcloud)),
            "soundcloud" => {}
            other => bootlog::warn("Plugin (AW_PLUGINS)", &format!("unknown plugin '{other}' ignored"), &say!(en: "There is no music source called '{other}' (AW_PLUGINS)", th: "ไม่มีแหล่งเพลงชื่อ '{other}' (AW_PLUGINS)", es: "No existe ninguna fuente de música '{other}' (AW_PLUGINS)")),
        }
    }
    for p in &reg {
        bootlog::ok(&format!("Plugin: {}", p.name()), p.describes());
    }
    if crate::logging::easy() {
        let names = reg.iter().map(|p| p.name()).collect::<Vec<_>>().join(", ");
        bootlog::ok_say("", "", &say!(en: "{n} music sources: {names}", th: "แหล่งเพลง {n} แห่ง: {names}", es: "{n} fuentes de música: {names}", n = reg.len()));
    }
    // remote plugins (protocol aw-plugin/1): built-in plugins come first, so a remote plugin can never take over
    // links that a built-in plugin handles
    let (remote_plugins, remote_warnings) = remote::load_manifests();
    for w in &remote_warnings {
        bootlog::warn("Remote plugin", w, &say!(en: "Plugin problem: {w}", th: "ปลั๊กอินมีปัญหา: {w}", es: "Problema con un plugin: {w}"));
    }
    for m in &remote_plugins {
        bootlog::ok_say(&format!("Remote plugin: {}", m.name), &remote::summary(m), &say!(en: "Plugin {n} loaded", th: "โหลดปลั๊กอิน {n} แล้ว", es: "Plugin {n} cargado", n = m.name));
        if !m.prefixes.is_empty() || !m.hosts.is_empty() {
            reg.push(Box::new(remote::RemoteSource::new(m.clone())));
        }
    }
    remote::start(remote_plugins);
    bootlog::ok("Audio matching", &resolve::describe());
    match resolve::open_file() {
        Ok(t) => bootlog::ok("Known matches (AW_MATCH_FILE)", &t),
        Err(t) => bootlog::warn("Known matches (AW_MATCH_FILE)", &t, &say!(en: "The list of songs found before cannot be used: {t}", th: "ใช้รายการเพลงที่เคยหาเจอไม่ได้: {t}", es: "No se puede usar la lista de canciones ya encontradas: {t}")),
    }
    if let Some((fine, text)) = ytdirect::describe() {
        let name = "YouTube direct audio (AW_YOUTUBE_DIRECT)";
        if fine { bootlog::ok_say(name, &text, &say!(en: "Songs that are nowhere else play straight from YouTube", th: "เพลงที่หาที่อื่นไม่เจอจะเล่นจาก YouTube โดยตรง", es: "Las canciones que no están en otro sitio suenan directamente de YouTube")); }
        else { bootlog::warn(name, &text, &say!(en: "Playing straight from YouTube has a problem: {text}", th: "การเล่นจาก YouTube โดยตรงมีปัญหา: {text}", es: "Hay un problema para reproducir directamente de YouTube: {text}")); }
    }
    match cache_ttl_from_env() {
        Ok(d) if d.is_zero() => bootlog::ok("Load cache (AW_PLUGIN_CACHE_SECONDS)", "off"),
        Ok(d) => bootlog::ok("Load cache (AW_PLUGIN_CACHE_SECONDS)", &format!("{} s", d.as_secs())),
        Err(v) => bootlog::warn("Load cache (AW_PLUGIN_CACHE_SECONDS)", &format!("invalid value '{v}', using default: {CACHE_DEFAULT_SECS} s"), &bootlog::bad_value("AW_PLUGIN_CACHE_SECONDS", &v)),
    }
    match far::keep_for() {
        Ok(d) if d.is_zero() => bootlog::ok("Far services (AW_KEEP_WARM_MIN)", "their connections are not kept"),
        Ok(d) => bootlog::ok("Far services (AW_KEEP_WARM_MIN)", &format!("their connections are kept for {} min after the last link", d.as_secs() / 60)),
        Err(v) => bootlog::warn("Far services (AW_KEEP_WARM_MIN)", &format!("invalid value '{v}': their connections are not kept"), &bootlog::bad_value("AW_KEEP_WARM_MIN", &v)),
    }
    for p in &reg {
        match p.name() { "qqmusic" => qqmusic::NEAR.open(), "joox" => joox::NEAR.open(), _ => {} }
    }
    match env_u64("AW_PLUGIN_TIMEOUT_SECONDS", TIMEOUT_DEFAULT_SECS) {
        Ok(0) => bootlog::ok("Plugin deadline (AW_PLUGIN_TIMEOUT_SECONDS)", "off"),
        Ok(n) => bootlog::ok("Plugin deadline (AW_PLUGIN_TIMEOUT_SECONDS)", &format!("{n} s")),
        Err(v) => bootlog::warn("Plugin deadline (AW_PLUGIN_TIMEOUT_SECONDS)", &format!("invalid value '{v}', using default: {TIMEOUT_DEFAULT_SECS} s"), &bootlog::bad_value("AW_PLUGIN_TIMEOUT_SECONDS", &v)),
    }
    match env_u64("AW_PLUGIN_MAX_PARALLEL", PARALLEL_DEFAULT) {
        Ok(0) => bootlog::ok("Plugin parallel loads (AW_PLUGIN_MAX_PARALLEL)", "no limit"),
        Ok(n) => bootlog::ok("Plugin parallel loads (AW_PLUGIN_MAX_PARALLEL)", &format!("{n} at once")),
        Err(v) => bootlog::warn("Plugin parallel loads (AW_PLUGIN_MAX_PARALLEL)", &format!("invalid value '{v}', using default: {PARALLEL_DEFAULT} at once"), &bootlog::bad_value("AW_PLUGIN_MAX_PARALLEL", &v)),
    }
    let _ = REG.set(reg);
    aw_engine::sources::set_url_resolver(resolve_any);
    aw_engine::sources::set_open_failed(resolve::forget);
    aw_engine::sources::set_song_key(song_key);
    aw_engine::sources::set_original(archive::original);
    bootlog::ok("Songs in memory (AW_SONG_CACHE_MB)", &aw_engine::songs::describe());
}

/// Which songs rooms may share: `asked` is the hidden play URL of a track, `real` what it was resolved to. A match is
/// known by the upload that is played (it can change, and it can be a preview); a Bandcamp link is signed anew every
/// time, its token is not. What any web address delivers can be different the next time: never shared.
fn song_key(asked: &str, real: &str) -> Option<String> {
    let host = aw_engine::sources::soundcloud::host_of(real)?;
    if aw_engine::sources::soundcloud::is_soundcloud(real) || host == "api.audius.co" || real.starts_with(archive::FILES) { return Some(real.to_string()); }
    asked.starts_with(bandcamp::PREFIX).then(|| asked.to_string())
}

/// The one engine hook: Bandcamp tokens first (their MP3 URL is read from the page at play time), then radio
/// stations (their current stream address is asked from Radio Browser), then the audio matching of the
/// metadata-only plugins (resolve.rs). Every other URL: None, the engine opens it as it is.
fn resolve_any(u: &str) -> Option<Result<String, String>> {
    bandcamp::resolve_play(u).or_else(|| radio::resolve_play(u)).or_else(|| ytdirect::resolve_play(u)).or_else(|| mixcloud::resolve_play(u)).or_else(|| resolve::resolve_play_url(u))
}

/// Lavalink loadtracks answer for `id`, or None when no plugin handles it (the old code path then runs).
pub fn load(id: &str) -> Option<Value> {
    let p = registry().iter().find(|p| p.handles(id))?;
    if let Some(hit) = cache_get(id) { return Some(hit); }
    if let Some(why) = bad_identifier(id) { return Some(crate::load_error(why.to_string())); }
    if let Some(left) = health::paused(p.name()) {
        return Some(crate::load_error(format!("{}: the service is not answering, next try in {} s", p.name(), left.as_secs() + 1)));
    }
    let lim = limits();
    let Some(slot) = Slot::take(lim.max_parallel) else {
        return Some(crate::load_error("plugins are busy, try again in a moment".to_string()));
    };
    let plugin: &'static dyn Plugin = &**p;
    let owned = id.to_string();
    let t0 = Instant::now();
    let result = match run_with_deadline(lim.timeout, move || { let _slot = slot; plugin.load(&owned) }) {
        Ok(r) => r,
        Err(why) => Err(format!("{}: {why}", p.name())),
    };
    health::record(p.name(), t0.elapsed(), result.as_ref().err().map(String::as_str));
    let selected = result.as_ref().map_or(-1, |r| p.selected(id, r));
    let out = match result {
        Ok(Loaded::Track(t)) => json!({"loadType":"track","data":t}),
        Ok(Loaded::Playlist { name, tracks }) => json!({"loadType":"playlist","data":{
            "info":{"name":name,"selectedTrack":selected},"pluginInfo":{},"tracks":tracks}}),
        Ok(Loaded::Search(v)) if !v.is_empty() => json!({"loadType":"search","data":v}),
        Ok(_) => crate::load_empty(),
        Err(e) => crate::load_error(e),
    };
    if matches!(out["loadType"].as_str(), Some("track") | Some("playlist") | Some("search")) { cache_put(id, &out); }
    // find the audio of a whole playlist now, so that each track starts without a search
    if let Some(tracks) = out["data"]["tracks"].as_array() {
        let urls: Vec<String> = tracks.iter().map(play_url_of_track).collect();
        resolve::prepare_list(&urls);
        resolve::prefetch(urls);
    } else if out["loadType"] == "track" {
        resolve::prepare(&play_url_of_track(&out["data"]));
    } else if let Some(first) = out["data"].as_array().and_then(|a| a.first()) {
        resolve::guess(&play_url_of_track(first));
    }
    Some(out)
}

/// for /v4/info "plugins"
pub fn describe() -> Value {
    let mut v: Vec<Value> = registry().iter()
        .filter(|p| !remote::describe().iter().any(|r| r["name"] == p.name()))
        .map(|p| json!({"name":p.name(),"version":env!("CARGO_PKG_VERSION"),"description":p.describes()}))
        .collect();
    v.extend(remote::describe());
    Value::Array(v)
}

/// for GET /v5/plugins
pub fn status() -> Value {
    registry().iter().map(|p| {
        let mut v = health::view(p.name());
        v["name"] = json!(p.name());
        v["description"] = json!(p.describes());
        v["sourceName"] = json!(p.source_name());
        v
    }).collect()
}

/// A player event (TrackStartEvent, TrackEndEvent, ...) for the remote plugins that asked for it. Never blocks.
pub fn publish_event(ev: &Value) {
    remote::publish(ev);
}

/// Forward a request of /v4/plugins/{name}/{path} to a remote plugin.
pub use remote::proxy;

/// for /v4/info "sourceManagers"
pub fn source_managers() -> Value {
    let mut v: Vec<&str> = vec!["http"];
    for p in registry() {
        let s = p.source_name();
        if !v.contains(&s) { v.push(s); }
    }
    json!(v)
}

/// The URL the engine should really open for a decoded track `info` (hidden `aw.play`, else the public `uri`).
pub fn play_url(info: &Value) -> String {
    info["aw"]["play"].as_str().or_else(|| info["uri"].as_str()).unwrap_or("").to_string()
}

/// Same, from a track object that has `encoded` (the hidden part only lives inside `encoded`).
pub fn play_url_of_track(track: &Value) -> String {
    let info = track["encoded"].as_str().and_then(crate::codec::decode);
    match info {
        Some(i) => play_url(&i),
        None => track["info"]["uri"].as_str().unwrap_or("").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_songs_with_a_lasting_address_are_shared() {
        let sc = "https://soundcloud.com/a/b#aw-skip=4000";
        assert_eq!(song_key("aw-match:x", sc).as_deref(), Some(sc));
        assert_eq!(song_key(sc, sc).as_deref(), Some(sc));
        assert!(song_key("aw-match:x", "https://archive.org/download/a/b.mp3").is_some());
        assert_eq!(song_key("aw-bandcamp:x", "https://t4.bcbits.com/stream/1?token=2").as_deref(), Some("aw-bandcamp:x"));
        // a preview that stands in for a song, a file on the web, a radio station
        assert_eq!(song_key("aw-match:x", "https://cdn-preview.dzcdn.net/p.mp3?hdnea=1"), None);
        assert_eq!(song_key("https://a.b/c.mp3", "https://a.b/c.mp3"), None);
        assert_eq!(song_key("aw-radio:1", "https://a.b/live#aw-live"), None);
    }

    #[test]
    fn identifiers_are_checked() {
        assert!(bad_identifier("https://open.spotify.com/track/abc").is_none());
        assert!(bad_identifier(&"a".repeat(2001)).is_some());
        assert!(bad_identifier("scsearch:one\ntwo").is_some());
    }

    #[test]
    fn fast_job_returns_its_value() {
        assert_eq!(run_with_deadline(Duration::from_secs(5), || 7).unwrap(), 7);
    }

    #[test]
    fn slow_job_is_given_up_on() {
        let r = run_with_deadline(Duration::from_millis(50), || { std::thread::sleep(Duration::from_millis(400)); 1 });
        assert!(r.is_err());
    }

    #[test]
    fn zero_deadline_runs_the_job_directly() {
        assert_eq!(run_with_deadline(Duration::ZERO, || 3).unwrap(), 3);
    }

    #[test]
    fn slots_are_counted_and_given_back() {
        let a = Slot::take(2).expect("first");
        let _b = Slot::take(2).expect("second");
        assert!(Slot::take(2).is_none(), "third must be refused");
        drop(a);
        assert!(Slot::take(2).is_some(), "a freed slot can be used again");
    }
}
