//! YouTube: metadata only (title, channel, length, thumbnail). Audio is matched on SoundCloud.
//! Reads the public YouTube pages (no API key). Unofficial: it can break when YouTube changes its pages,
//! and a datacenter IP may be asked to prove it is not a bot (then the oEmbed fallback gives title + channel).
//! Pages are fetched with `get_follow`: it follows redirects itself and keeps cookies, so the cookie-consent
//! redirect that some regions/IPs get can no longer end in "Too Many Redirects", and a failure names the hosts it
//! passed. If `ytsearch:` still cannot be served, SoundCloud answers the same query (AW_YT_SEARCH_FALLBACK=off
//! turns that off), so a search never ends in an error just because YouTube refused this server.
use super::util::{clock_ms, collect_key, get, get_follow, json_after, meta_track, path_segments, query_param, text_of, Meta};
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};
use std::sync::OnceLock;

pub struct YouTube;

const LANG: [(&str, &str); 1] = [("Accept-Language", "en-US,en;q=0.9")];
/// cookie sets tried in order; the second one is what a browser keeps after pressing "Accept all"
const COOKIE_SETS: [&str; 2] = [
    "CONSENT=YES+1; SOCS=CAI",
    "CONSENT=YES+cb.20210328-17-p0.en+FX+634; SOCS=CAESEwgDEgk0ODE3Nzk3MjQaAmVuIAEaBgiA_LyaBg",
];

/// AW_YT_SEARCH_FALLBACK=off | none | 0 | false | no turns the SoundCloud fallback for ytsearch: off (default: on)
fn fallback_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("AW_YT_SEARCH_FALLBACK") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "none" | "0" | "false" | "no"),
        Err(_) => true,
    })
}

fn is_yt(id: &str) -> bool {
    match sc::host_of(id) {
        Some(h) => h == "youtu.be" || h == "youtube.com" || h.ends_with(".youtube.com"),
        None => false,
    }
}

fn valid_id(s: &str) -> bool {
    s.len() >= 5 && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn video_id(url: &str) -> Option<String> {
    let host = sc::host_of(url)?;
    let segs = path_segments(url);
    if host == "youtu.be" { return segs.first().cloned(); }
    if let Some(v) = query_param(url, "v") { return Some(v); }
    match segs.as_slice() {
        [kind, id, ..] if matches!(kind.as_str(), "shorts" | "embed" | "live" | "v") => Some(id.clone()),
        _ => None,
    }
}

fn watch_url(id: &str) -> String { format!("https://www.youtube.com/watch?v={id}") }

/// A page that must contain `marker` (the embedded JSON). Tries each cookie set; when all fail the error lists
/// what went wrong, including the redirect trail.
fn fetch_page(url: &str, marker: &str) -> Result<String, String> {
    let mut errs: Vec<String> = Vec::new();
    for cookies in COOKIE_SETS {
        let e = match get_follow(url, cookies, &LANG) {
            Ok(h) if h.contains(marker) => return Ok(h),
            Ok(_) => "page came back without data (blocked, consent page or layout changed)".to_string(),
            Err(e) => e,
        };
        if !errs.contains(&e) { errs.push(e); }
    }
    Err(format!("youtube: {}", errs.join(" | ")))
}

fn is_bot_check(reason: &str) -> bool { reason.to_ascii_lowercase().contains("not a bot") }

fn video(a: &ureq::Agent, id: &str) -> Result<Meta, String> {
    let page = fetch_page(&format!("https://www.youtube.com/watch?v={id}&hl=en"), "ytInitialPlayerResponse = ");
    if let Ok(h) = &page {
        if let Some(pr) = json_after(h, "ytInitialPlayerResponse = ") {
            let d = &pr["videoDetails"];
            if let Some(title) = d["title"].as_str() {
                if d["isLive"].as_bool().unwrap_or(false) { return Err("youtube: live streams are not supported".into()); }
                let secs = d["lengthSeconds"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let art = d["thumbnail"]["thumbnails"].as_array()
                    .and_then(|t| t.last())
                    .and_then(|t| t["url"].as_str())
                    .map(|s| s.split('?').next().unwrap_or(s).to_string())
                    .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"));
                return Ok(Meta {
                    identifier: id.into(), title: title.into(),
                    author: d["author"].as_str().unwrap_or("Unknown").into(),
                    length_ms: secs * 1000, uri: watch_url(id), artwork: Some(art), isrc: None,
                });
            }
            // "prove you are not a bot" is about this server, not the video: oEmbed below can still name it
            if let Some(reason) = pr["playabilityStatus"]["reason"].as_str().filter(|r| !is_bot_check(r)) { return Err(format!("youtube: {reason}")); }
        }
    }
    // fallback: oEmbed (no length). It does not go through the consent page.
    let o = get(a, &format!("https://www.youtube.com/oembed?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{id}&format=json"), &[])
        .map_err(|e| match &page {
            Err(p) => format!("youtube: video unavailable ({p}; oEmbed: {e})"),
            Ok(_) => format!("youtube: video unavailable ({e})"),
        })?;
    let j: Value = serde_json::from_str(&o).map_err(|e| format!("youtube: oEmbed unreadable ({e})"))?;
    let title = j["title"].as_str().ok_or_else(|| "youtube: video not found or private".to_string())?;
    Ok(Meta {
        identifier: id.into(), title: title.into(),
        author: j["author_name"].as_str().unwrap_or("Unknown").into(),
        length_ms: 0, uri: watch_url(id), artwork: j["thumbnail_url"].as_str().map(|s| s.to_string()), isrc: None,
    })
}

/// One entry of a playlist page in the layout YouTube uses now (`lockupViewModel`)
fn lockup_item(v: &Value) -> Option<(String, String, String, u64)> {
    if v["contentType"].as_str() != Some("LOCKUP_CONTENT_TYPE_VIDEO") { return None; }
    let id = v["contentId"].as_str()?.to_string();
    let meta = &v["metadata"]["lockupMetadataViewModel"];
    let title = meta["title"]["content"].as_str()?.to_string();
    // the length is one of the labels drawn on the thumbnail (live and upcoming videos have none)
    let mut badges = Vec::new();
    collect_key(&v["contentImage"], "thumbnailBadgeViewModel", &mut badges, 8);
    let ms = badges.iter().filter_map(|b| b["text"].as_str()).map(clock_ms).find(|ms| *ms > 0)?;
    // first row is the channel; view counts and dates carry an accessibility label or an icon
    let part = &meta["metadata"]["contentMetadataViewModel"]["metadataRows"][0]["metadataParts"][0];
    let author = match part["text"]["content"].as_str() {
        Some(a) if part.get("accessibilityLabel").is_none() && part.get("leadingIcon").is_none() => a.to_string(),
        _ => String::new(),
    };
    Some((id, title, author, ms))
}

/// the older layout (`playlistVideoRenderer`), still handled in case YouTube serves it
fn renderer_item(v: &Value) -> Option<(String, String, String, u64)> {
    let id = v["videoId"].as_str()?.to_string();
    let title = text_of(&v["title"]);
    let secs = v["lengthSeconds"].as_str()?.parse::<u64>().ok()?;
    Some((id, title, text_of(&v["shortBylineText"]), secs * 1000))
}

fn playlist_items(data: &Value) -> Vec<Meta> {
    let mut items = Vec::new();
    collect_key(data, "lockupViewModel", &mut items, 100);
    let mut found: Vec<_> = items.iter().filter_map(lockup_item).collect();
    if found.is_empty() {
        items.clear();
        collect_key(data, "playlistVideoRenderer", &mut items, 100);
        found = items.iter().filter_map(renderer_item).collect();
    }
    found.into_iter()
        .filter(|(id, title, _, ms)| valid_id(id) && !title.is_empty() && *ms > 0)
        .map(|(id, title, author, ms)| Meta {
            uri: watch_url(&id), artwork: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")),
            author: if author.is_empty() { "Unknown".into() } else { author },
            identifier: id, title, length_ms: ms, isrc: None,
        })
        .collect()
}

fn playlist(list: &str) -> Result<Loaded, String> {
    let html = fetch_page(&format!("https://www.youtube.com/playlist?list={list}&hl=en"), "ytInitialData = ")?;
    let data = json_after(&html, "ytInitialData = ").ok_or("youtube: playlist page not readable (private list or layout changed)")?;
    let tracks: Vec<Value> = playlist_items(&data).iter().map(|m| meta_track("youtube", m)).collect();
    if tracks.is_empty() { return Err("youtube: empty or unavailable playlist".into()); }
    let name = data["metadata"]["playlistMetadataRenderer"]["title"].as_str().unwrap_or("YouTube playlist").to_string();
    Ok(Loaded::Playlist { name, tracks })
}

fn search(q: &str) -> Result<Loaded, String> {
    if q.is_empty() { return Ok(Loaded::Empty); }
    let html = fetch_page(&format!("https://www.youtube.com/results?search_query={}&sp=EgIQAQ%253D%253D&hl=en", sc::enc(q)), "ytInitialData = ")?;
    let data = json_after(&html, "ytInitialData = ").ok_or("youtube: search page not readable (blocked or layout changed)")?;
    let mut items = Vec::new();
    collect_key(&data, "videoRenderer", &mut items, 30);
    let mut out: Vec<Value> = Vec::new();
    for it in &items {
        let Some(id) = it["videoId"].as_str() else { continue };
        if !valid_id(id) { continue; }
        let title = text_of(&it["title"]);
        let ms = clock_ms(&text_of(&it["lengthText"]));
        if title.is_empty() || ms == 0 { continue; }
        let mut author = text_of(&it["ownerText"]);
        if author.is_empty() { author = text_of(&it["longBylineText"]); }
        out.push(meta_track("youtube", &Meta {
            identifier: id.into(), title, author: if author.is_empty() { "Unknown".into() } else { author },
            length_ms: ms, uri: watch_url(id),
            artwork: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")), isrc: None,
        }));
        if out.len() >= 15 { break; }
    }
    Ok(Loaded::Search(out))
}

/// the same query on SoundCloud: only tracks that can really be played
fn soundcloud_search(q: &str) -> Result<Vec<Value>, String> {
    let found = sc::search_streamable(q, 25)?;
    Ok(found.iter().take(15).map(|t| {
        let title = if t.preview_only { format!("{} (30 s preview)", t.title) } else { t.title.clone() };
        let info = json!({"identifier": t.id.to_string(), "isSeekable": true, "author": t.author, "length": t.duration_ms,
            "isStream": false, "position": 0, "title": title, "uri": t.permalink, "artworkUrl": t.artwork,
            "isrc": null, "sourceName": "soundcloud"});
        crate::make_track(info, json!({}))
    }).collect())
}

/// YouTube first; when it errors or finds nothing, SoundCloud answers the same query
fn search_with_fallback(q: &str) -> Result<Loaded, String> {
    if q.is_empty() { return Ok(Loaded::Empty); }
    let q: String = q.chars().take(300).collect();
    let (why, was_error) = match search(&q) {
        Ok(Loaded::Search(v)) if !v.is_empty() => return Ok(Loaded::Search(v)),
        Ok(_) => ("YouTube returned no results".to_string(), false),
        Err(e) => (e, true),
    };
    if !fallback_on() {
        return if was_error { Err(why) } else { Ok(Loaded::Empty) };
    }
    tracing::warn!("ytsearch \"{q}\": {why}; using SoundCloud instead");
    match soundcloud_search(&q) {
        Ok(v) if !v.is_empty() => Ok(Loaded::Search(v)),
        Ok(_) => if was_error { Err(why) } else { Ok(Loaded::Empty) },
        Err(e2) => Err(format!("{why}; SoundCloud fallback: {e2}")),
    }
}

impl Plugin for YouTube {
    fn name(&self) -> &'static str { "youtube" }
    fn describes(&self) -> &'static str { "metadata only (videos, playlists, ytsearch:), audio from SoundCloud" }
    fn source_name(&self) -> &'static str { "youtube" }
    fn handles(&self, id: &str) -> bool { id.starts_with("ytsearch:") || id.starts_with("ytmsearch:") || is_yt(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        if let Some(q) = id.strip_prefix("ytsearch:").or_else(|| id.strip_prefix("ytmsearch:")) {
            return search_with_fallback(q.trim());
        }
        let a = sc::agent();
        if let Some(v) = video_id(id).filter(|v| valid_id(v)) {
            return video(&a, &v).map(|m| Loaded::Track(meta_track("youtube", &m)));
        }
        if let Some(l) = query_param(id, "list").filter(|l| valid_id(l)) {
            return playlist(&l);
        }
        Err("youtube: unsupported link (videos, playlists and ytsearch: are supported)".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_ids_are_found_in_the_usual_links() {
        assert_eq!(video_id("https://youtu.be/dQw4w9WgXcQ").as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(video_id("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=5").as_deref(), Some("dQw4w9WgXcQ"));
        assert_eq!(video_id("https://www.youtube.com/shorts/abcDEF12345").as_deref(), Some("abcDEF12345"));
        assert_eq!(video_id("https://www.youtube.com/playlist?list=PLabc12345"), None);
    }

    #[test]
    fn only_youtube_hosts_are_handled() {
        let p = YouTube;
        assert!(p.handles("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(p.handles("ytsearch:something"));
        assert!(!p.handles("https://www.youtube.com@evil.example/watch?v=dQw4w9WgXcQ"));
        assert!(!p.handles("https://notyoutube.com/watch?v=dQw4w9WgXcQ"));
    }

    #[test]
    fn ids_with_odd_characters_are_refused() {
        assert!(valid_id("dQw4w9WgXcQ"));
        assert!(!valid_id("abc/../x"));
        assert!(!valid_id("a b c d e"));
        assert!(!valid_id("abc"));
    }

    #[test]
    fn a_bot_check_is_told_apart_from_a_missing_video() {
        assert!(is_bot_check("Sign in to confirm you\u{2019}re not a bot"));
        assert!(!is_bot_check("Video unavailable"));
    }

    #[test]
    fn empty_search_is_empty_not_an_error() {
        assert!(matches!(search_with_fallback(""), Ok(Loaded::Empty)));
    }

    #[test]
    fn playlist_pages_are_read_in_both_layouts() {
        let lockup = |id: &str, length: &str, row: Value| json!({"lockupViewModel": {
            "contentId": id, "contentType": "LOCKUP_CONTENT_TYPE_VIDEO",
            "contentImage": {"thumbnailViewModel": {"overlays": [{"thumbnailBottomOverlayViewModel": {"badges": [{"thumbnailBadgeViewModel": {"text": length}}]}}]}},
            "metadata": {"lockupMetadataViewModel": {"title": {"content": "Song"}, "metadata": {"contentMetadataViewModel": {"metadataRows": [{"metadataParts": [row]}]}}}}}});
        let new = json!({"contents": [lockup("abcde12345", "1:02:03", json!({"text":{"content":"Channel"}})),
                                      lockup("abcde12346", "0:30", json!({"text":{"content":"2.6M"},"accessibilityLabel":"2.6 million views"})),
                                      lockup("abcde12347", "LIVE", json!({"text":{"content":"Channel"}}))]});
        let got = playlist_items(&new);
        assert_eq!(got.len(), 2, "a live entry is left out");
        assert_eq!((got[0].author.as_str(), got[0].length_ms), ("Channel", 3_723_000));
        assert_eq!(got[1].author, "Unknown");
        let old = json!({"playlistVideoRenderer": {"videoId": "abcde12345", "title": {"runs": [{"text": "Old"}]},
                         "lengthSeconds": "90", "shortBylineText": {"simpleText": "Channel"}}});
        let got = playlist_items(&old);
        assert_eq!((got.len(), got[0].title.as_str(), got[0].length_ms), (1, "Old", 90_000));
    }
}
