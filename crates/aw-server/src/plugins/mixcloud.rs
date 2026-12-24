//! Mixcloud: DJ mixes and radio shows. Titles, search and lists come from Mixcloud's public API (no key).
//! Links: a show, a playlist, a user (their uploads). Search: `mcsearch:` (also `mixcloudsearch:`).
//! Audio: the API gives no audio, so it is read through yt-dlp when a track starts, and only when
//! AW_MIXCLOUD_AUDIO=1 (program: AW_YTDLP, default "yt-dlp"). There is no SoundCloud matching: another upload would
//! not be the same mix. Mixcloud's terms only allow playing in its own players, and this can get the server's address
//! blocked. Shows for paying subscribers cannot be played. A list shows at most 100 shows.
use super::util::{get_json, path_segments};
use super::ytdirect::run_with_limit;
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};
use std::{process::Command, time::Duration};

pub struct Mixcloud;

const SRC: &str = "mixcloud";
const API: &str = "https://api.mixcloud.com";
const PREFIX: &str = "aw-mixcloud:";
const SEARCH_PREFIXES: [&str; 2] = ["mcsearch:", "mixcloudsearch:"];
const DEADLINE: Duration = Duration::from_secs(20);

fn audio_enabled() -> bool {
    std::env::var("AW_MIXCLOUD_AUDIO").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"))
}

/// one path part of a Mixcloud link: it goes into an API path and a command line, so nothing unusual passes
fn safe_part(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && s != "." && s != ".." && s.chars().all(|c| c.is_alphanumeric() || "-_.%~!'(),+".contains(c))
}

#[derive(Debug, PartialEq)]
enum Link { Show(String), List(String) }

/// the API path ("/user/show/") of a mixcloud.com link
fn parse_link(url: &str) -> Option<Link> {
    let parts = path_segments(url);
    let p: Vec<&str> = parts.iter().map(|s| s.as_str()).collect();
    if !p.iter().all(|s| safe_part(s)) { return None; }
    // pages of the site that look like a user name
    if matches!(p.first(), Some(&("discover" | "genres" | "live" | "search" | "upload" | "settings"))) { return None; }
    match p[..] {
        [user] | [user, "uploads"] => Some(Link::List(format!("/{user}/cloudcasts/"))),
        [user, "playlists", list] => Some(Link::List(format!("/{user}/playlists/{list}/cloudcasts/"))),
        [_, "favorites" | "listens" | "stream" | "followers" | "following" | "playlists"] => None,
        [user, show] => Some(Link::Show(format!("/{user}/{show}/"))),
        _ => None,
    }
}

fn is_mixcloud(id: &str) -> bool {
    let h = sc::host_of(id).unwrap_or_default();
    matches!(h.split(':').next(), Some("mixcloud.com" | "www.mixcloud.com" | "m.mixcloud.com"))
}

/// a show's "key" is "/user/show/"
fn valid_key(key: &str) -> bool {
    let p: Vec<&str> = key.split('/').collect();
    p.len() == 4 && p[0].is_empty() && p[3].is_empty() && safe_part(p[1]) && safe_part(p[2])
}

fn build_track(show: &Value) -> Option<Value> {
    let key = show["key"].as_str().filter(|k| valid_key(k))?;
    let title = show["name"].as_str().map(str::trim).filter(|s| !s.is_empty())?;
    let author = show["user"]["name"].as_str().filter(|s| !s.is_empty()).unwrap_or("Unknown");
    let info = json!({
        "identifier": key.trim_matches('/'), "isSeekable": true, "author": author,
        "length": show["audio_length"].as_u64().unwrap_or(0).saturating_mul(1000),
        "isStream": false, "position": 0, "title": title, "uri": format!("https://www.mixcloud.com{key}"),
        "artworkUrl": show["pictures"]["extra_large"].as_str().or_else(|| show["pictures"]["large"].as_str()),
        "isrc": null, "sourceName": SRC,
        "aw": {"src": SRC, "play": format!("{PREFIX}{key}"), "via": SRC}
    });
    Some(crate::make_track(info, json!({})))
}

fn tracks_of(v: &Value) -> Vec<Value> {
    v["data"].as_array().into_iter().flatten().filter_map(build_track).take(100).collect()
}

fn api(a: &ureq::Agent, path: &str) -> Result<Value, String> {
    get_json(a, &format!("{API}{path}")).map_err(|e| {
        if e.contains("HTTP 404") { "mixcloud: not found".to_string() } else { format!("mixcloud: {e}") }
    })
}

impl Plugin for Mixcloud {
    fn name(&self) -> &'static str { SRC }
    fn describes(&self) -> &'static str { "shows, playlists, users, mcsearch:; audio through yt-dlp with AW_MIXCLOUD_AUDIO=1" }
    fn source_name(&self) -> &'static str { SRC }
    fn handles(&self, id: &str) -> bool { SEARCH_PREFIXES.iter().any(|p| id.starts_with(p)) || is_mixcloud(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        let a = sc::agent();
        if let Some(q) = SEARCH_PREFIXES.iter().find_map(|p| id.strip_prefix(p)) {
            let q = q.trim();
            if q.is_empty() { return Ok(Loaded::Empty); }
            return Ok(Loaded::Search(tracks_of(&api(&a, &format!("/search/?type=cloudcast&limit=20&q={}", sc::enc(q)))?)));
        }
        match parse_link(id).ok_or("mixcloud: unsupported link (a show, a playlist or a user)")? {
            Link::Show(path) => build_track(&api(&a, &path)?).map(Loaded::Track).ok_or_else(|| "mixcloud: not a show".to_string()),
            Link::List(path) => {
                let v = api(&a, &format!("{path}?limit=100"))?;
                let tracks = tracks_of(&v);
                if tracks.is_empty() { return Err("mixcloud: no shows found".into()); }
                let name = v["name"].as_str().unwrap_or("Mixcloud").to_string();
                Ok(Loaded::Playlist { name, tracks })
            }
        }
    }
}

/// ask yt-dlp for the address of the show's audio file
fn audio_url(key: &str) -> Result<String, String> {
    let mut command = Command::new(std::env::var("AW_YTDLP").unwrap_or_else(|_| "yt-dlp".into()));
    command.args(["--ignore-config", "--no-playlist", "--no-warnings", "--no-progress",
        "-f", "http/bestaudio[protocol=https]", "--print", "urls", "--"])
        .arg(format!("https://www.mixcloud.com{key}"));
    let (status, out, err) = run_with_limit(command, DEADLINE)?;
    if !status.success() { return Err(err.lines().last().unwrap_or("yt-dlp failed").chars().take(200).collect()); }
    out.lines().find(|l| l.starts_with("https://")).map(str::to_string).ok_or_else(|| "yt-dlp gave no address".into())
}

/// engine hook: Some(..) for our tokens, None for every other URL
pub fn resolve_play(u: &str) -> Option<Result<String, String>> {
    let key = u.strip_prefix(PREFIX)?;
    Some(if !audio_enabled() {
        Err("mixcloud: playing is off, set AW_MIXCLOUD_AUDIO=1 (needs yt-dlp)".into())
    } else if !valid_key(key) {
        Err("mixcloud: bad track".into())
    } else {
        audio_url(key).map_err(|e| format!("mixcloud: {e}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_told_apart() {
        let show = |u| parse_link(u);
        assert_eq!(show("https://www.mixcloud.com/spartacus/party-time/?x=1"), Some(Link::Show("/spartacus/party-time/".into())));
        assert_eq!(show("https://mixcloud.com/spartacus/"), Some(Link::List("/spartacus/cloudcasts/".into())));
        assert_eq!(show("https://www.mixcloud.com/spartacus/playlists/jazz/"), Some(Link::List("/spartacus/playlists/jazz/cloudcasts/".into())));
        for bad in ["https://www.mixcloud.com/", "https://www.mixcloud.com/discover/house/", "https://www.mixcloud.com/a/favorites/", "https://www.mixcloud.com/a/b/c/d/"] {
            assert_eq!(parse_link(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_mixcloud_is_handled() {
        assert!(Mixcloud.handles("mcsearch:house"));
        assert!(Mixcloud.handles("https://m.mixcloud.com/a/b/"));
        assert!(!Mixcloud.handles("https://mixcloud.com.evil.example/a/b/"));
        assert!(!Mixcloud.handles("https://mixcloud.com@evil.example/a/b/"));
    }

    #[test]
    fn only_clean_show_keys_reach_the_program() {
        assert!(valid_key("/spartacus/party-time/"));
        for bad in ["", "/a/", "/a/b", "/../b/", "/a/b c/", "/a/b?x/", "//b/", "/a/b/c/"] { assert!(!valid_key(bad), "{bad}"); }
    }

    #[test]
    fn a_show_becomes_a_track() {
        let t = build_track(&json!({"key":"/dj/mix/","name":"Mix","audio_length":3361,"user":{"name":"DJ"},
            "pictures":{"extra_large":"https://i.example/x.jpg"}})).unwrap();
        assert_eq!(t["info"]["length"], 3_361_000);
        assert_eq!(t["info"]["author"], "DJ");
        assert_eq!(t["info"]["uri"], "https://www.mixcloud.com/dj/mix/");
        let info = crate::codec::decode(t["encoded"].as_str().unwrap()).unwrap();
        assert_eq!(info["aw"]["play"], "aw-mixcloud:/dj/mix/");
        assert!(build_track(&json!({"key":"/x/","name":"n"})).is_none());
        assert!(resolve_play("https://example.com/a.mp3").is_none());
    }
}
