//! YouTube: metadata only (title, channel, length, thumbnail). Audio is matched on SoundCloud.
//! Reads the public YouTube pages (no API key). Unofficial: it can break when YouTube changes its pages,
//! and a datacenter IP may be asked to prove it is not a bot (then the oEmbed fallback gives title + channel).
//! Pages are fetched with `get_follow`: it follows redirects itself and keeps cookies, so the cookie-consent
//! redirect that some regions/IPs get can no longer end in "Too Many Redirects", and a failure names the hosts it
//! passed. If `ytsearch:` still cannot be served, SoundCloud answers the same query (AW_YT_SEARCH_FALLBACK=off
//! turns that off), so a search never ends in an error just because YouTube refused this server.
//! music.youtube.com and `ytmsearch:` are taken by youtubemusic.rs; they only come here when that plugin is off.
use aw_engine::{cpushare, say};
use super::util::{clock_ms, collect_key, get, get_follow, json_after, meta_track, path_segments, query_param, text_of, Meta};
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub struct YouTube;

const LANG: [(&str, &str); 1] = [("Accept-Language", "en-US,en;q=0.9")];
/// cookie sets tried in order; the second one is what a browser keeps after pressing "Accept all"
const COOKIE_SETS: [&str; 2] = [
    "CONSENT=YES+1; SOCS=CAI",
    "CONSENT=YES+cb.20210328-17-p0.en+FX+634; SOCS=CAESEwgDEgk0ODE3Nzk3MjQaAmVuIAEaBgiA_LyaBg",
];

/// what one playlist page holds
const PAGE: usize = 100;

/// AW_YOUTUBE_MAX_TRACKS: the most tracks taken from one playlist (default 200, at most 1000 = a full queue)
pub(super) fn max_tracks() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("AW_YOUTUBE_MAX_TRACKS").ok().and_then(|v| v.trim().parse().ok()).filter(|n| *n > 0).unwrap_or(200).min(1000))
}

/// A video link that also names a playlist (`watch?v=..&list=..`) opens the playlist with that video selected, as
/// Lavalink does. AW_YOUTUBE_LINK_LIST=off gives only the video.
pub(super) fn open_list_of_video() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !std::env::var("AW_YOUTUBE_LINK_LIST").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no")))
}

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
        [kind, id, ..] if matches!(kind.as_str(), "shorts" | "embed" | "live" | "v") && id != "videoseries" => Some(id.clone()),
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

/// Whether YouTube asks this server to prove that it is not a bot, and since when that is known. When it does, it asks at
/// every video, for hours or days: the page of a video is most of a second for nothing then.
static BOT_CHECK: Mutex<Option<(bool, Instant)>> = Mutex::new(None);
/// after this time it is looked at again
const CHECK_LASTS: Duration = Duration::from_secs(600);

/// None: not known (the server has just started, or the last check is long ago)
fn asks_for_check() -> Option<bool> {
    let g = BOT_CHECK.lock().unwrap_or_else(|p| p.into_inner());
    g.filter(|(asks, at)| !asks || at.elapsed() < CHECK_LASTS).map(|(asks, _)| asks)
}

/// why the page of a video did not say what it is
enum NoPage { Video(String), Server(String) }

fn video(id: &str) -> Result<Meta, String> { soonest(id, asks_for_check(), from_page, named_elsewhere) }

fn soonest(id: &str, asks_for_check: Option<bool>, from_page: fn(&str) -> Result<Meta, NoPage>, elsewhere: fn(&str) -> Result<Meta, String>) -> Result<Meta, String> {
    // (page, elsewhere). Both ways at the same time while it is not known which one works.
    let first = match asks_for_check { Some(false) => (true, false), Some(true) => (false, true), None => (true, true) };
    let mut page = None;
    let mut named = None;
    for (want_page, want_named) in [first, (true, true)] {
        let (tx, rx) = mpsc::channel();
        let quiet = cpushare::is_background();
        let ask = |is_page: bool| {
            let (tx, id) = (tx.clone(), id.to_string());
            let run = move || {
                if quiet { cpushare::set_background(); }
                let _ = tx.send(if is_page { Answer::Page(from_page(&id)) } else { Answer::Named(elsewhere(&id)) });
            };
            let _ = std::thread::Builder::new().name("aw-youtube".into()).stack_size(1 << 20).spawn(run);
        };
        if want_page && page.is_none() { ask(true); }
        if want_named && named.is_none() { ask(false); }
        drop(tx);
        // the first good answer is taken, the other one is not waited for
        for answer in rx {
            match answer {
                Answer::Page(Ok(m)) => return Ok(m),
                Answer::Page(Err(NoPage::Video(why))) => return Err(why),
                Answer::Page(Err(NoPage::Server(why))) => page = Some(why),
                // without a length it may be live, and what is wrong with a video only its page says
                Answer::Named(Ok(m)) if m.length_ms > 0 => return Ok(m),
                Answer::Named(r) => named = Some(r),
            }
        }
    }
    let page = page.unwrap_or_default();
    named.unwrap_or_else(|| Err("no answer".into())).map_err(|e| if page.is_empty() { format!("youtube: video unavailable ({e})") } else { format!("youtube: video unavailable ({page}; oEmbed: {e})") })
}

enum Answer { Page(Result<Meta, NoPage>), Named(Result<Meta, String>) }

fn from_page(id: &str) -> Result<Meta, NoPage> {
    let html = fetch_page(&format!("https://www.youtube.com/watch?v={id}&hl=en"), "ytInitialPlayerResponse = ").map_err(NoPage::Server)?;
    let pr = json_after(&html, "ytInitialPlayerResponse = ").ok_or_else(|| NoPage::Server(String::new()))?;
    let known = |asks| *BOT_CHECK.lock().unwrap_or_else(|p| p.into_inner()) = Some((asks, Instant::now()));
    let d = &pr["videoDetails"];
    if let Some(title) = d["title"].as_str() {
        known(false);
        if d["isLive"].as_bool().unwrap_or(false) { return Err(NoPage::Video("youtube: live streams are not supported".into())); }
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
    // "prove you are not a bot" is about this server, not the video: it can still be named elsewhere
    match pr["playabilityStatus"]["reason"].as_str() {
        Some(reason) if is_bot_check(reason) => { known(true); Err(NoPage::Server(String::new())) }
        Some(reason) => Err(NoPage::Video(format!("youtube: {reason}"))),
        None => Err(NoPage::Server(String::new())),
    }
}

/// The video without its page: named by oEmbed (which does not go through the consent page), its length from the search page.
fn named_elsewhere(id: &str) -> Result<Meta, String> {
    let a = &sc::agent();
    let (o, length_ms) = std::thread::scope(|s| {
        let quiet = cpushare::is_background();
        let length = s.spawn(move || { if quiet { cpushare::set_background(); } length_from_search(id) });
        let o = get(a, &format!("https://www.youtube.com/oembed?url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3D{id}&format=json"), &[]);
        (o, length.join().ok().flatten().unwrap_or(0))
    });
    let j: Value = serde_json::from_str(&o?).map_err(|e| format!("unreadable: {e}"))?;
    let title = j["title"].as_str().ok_or("video not found or private")?;
    Ok(Meta {
        identifier: id.into(), title: title.into(),
        author: j["author_name"].as_str().unwrap_or("Unknown").into(),
        length_ms, uri: watch_url(id), artwork: j["thumbnail_url"].as_str().map(|s| s.to_string()), isrc: None,
    })
}

/// the length of a video from the search page, which still answers when the video page asks for a login
fn length_from_search(id: &str) -> Option<u64> {
    let html = fetch_page(&format!("https://www.youtube.com/results?search_query=%22{id}%22&hl=en"), "ytInitialData = ").ok()?;
    let data = json_after(&html, "ytInitialData = ")?;
    let mut items = Vec::new();
    collect_key(&data, "videoRenderer", &mut items, 10);
    items.iter().find(|v| v["videoId"] == id).map(|v| clock_ms(&text_of(&v["lengthText"]))).filter(|ms| *ms > 0)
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

/// `owner`: the author when an entry names none (a channel's own page)
fn playlist_items(data: &Value, owner: &str) -> Vec<Meta> {
    let mut items = Vec::new();
    collect_key(data, "lockupViewModel", &mut items, PAGE);
    let mut found: Vec<_> = items.iter().filter_map(lockup_item).collect();
    if found.is_empty() {
        items.clear();
        collect_key(data, "playlistVideoRenderer", &mut items, PAGE);
        found = items.iter().filter_map(renderer_item).collect();
    }
    found.into_iter()
        .filter(|(id, title, _, ms)| valid_id(id) && !title.is_empty() && *ms > 0)
        .map(|(id, title, author, ms)| Meta {
            uri: watch_url(&id), artwork: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")),
            author: if author.is_empty() { owner.into() } else { author },
            identifier: id, title, length_ms: ms, isrc: None,
        })
        .collect()
}

/// Token of the page after this one. The first one belongs to the track list; later ones load recommendations.
pub(super) fn next_token(data: &Value) -> Option<String> {
    for (key, path) in [("continuationItemViewModel", "/continuationCommand/innertubeCommand/continuationCommand/token"),
                        ("continuationItemRenderer", "/continuationEndpoint/continuationCommand/token")] {
        let mut found = Vec::new();
        collect_key(data, key, &mut found, 1);
        if let Some(t) = found.first().and_then(|c| c.pointer(path)).and_then(Value::as_str) { return Some(t.to_string()); }
    }
    None
}

fn next_page(token: &str, version: &str) -> Result<Value, String> {
    let body = json!({"context": {"client": {"clientName": "WEB", "clientVersion": version, "hl": "en"}}, "continuation": token});
    let text = sc::new_agent(20).post("https://www.youtube.com/youtubei/v1/browse?prettyPrint=false")
        .set("Content-Type", "application/json").send_string(&body.to_string())
        .map_err(|e| match e { ureq::Error::Status(c, _) => format!("HTTP {c}"), ureq::Error::Transport(t) => t.kind().to_string() })?
        .into_string().map_err(|e| e.to_string())?;
    let mut v: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    // the answer also repeats the page's frame: only this part is the next entries
    Ok(v["onResponseReceivedActions"].take())
}

/// "INNERTUBE_CLIENT_VERSION":"2.2026..." -> 2.2026...
fn client_version(html: &str) -> Option<&str> {
    html.split_once("\"INNERTUBE_CLIENT_VERSION\":\"")?.1.split('"').next()
}

fn as_playlist(name: String, items: &[Meta]) -> Result<Loaded, String> {
    if items.is_empty() { return Err("youtube: empty or unavailable playlist".into()); }
    Ok(Loaded::Playlist { name, tracks: items.iter().map(|m| meta_track("youtube", m)).collect() })
}

fn playlist(list: &str) -> Result<Loaded, String> {
    if is_mix(list) { return mix(list.get(list.len().saturating_sub(11)..).unwrap_or(""), list); }
    let html = fetch_page(&format!("https://www.youtube.com/playlist?list={list}&hl=en"), "ytInitialData = ")?;
    let data = json_after(&html, "ytInitialData = ").ok_or("youtube: playlist page not readable (private list or layout changed)")?;
    let mut items = playlist_items(&data, "Unknown");
    let mut token = next_token(&data);
    let mut page_size = items.len();
    // a page can hold a few entries that are not playable (live, removed), so it need not be exactly full
    while let Some(t) = token.take().filter(|_| page_size >= PAGE - 20 && items.len() < max_tracks()) {
        match next_page(&t, client_version(&html).unwrap_or("2.20261222.00.00")) {
            Ok(v) => {
                let more = playlist_items(&v, "Unknown");
                page_size = more.len();
                items.extend(more);
                token = next_token(&v);
            }
            // the tracks read so far are still a good answer
            Err(e) => tracing::warn!(easy = %say!(en: "Only the first {n} songs of this list could be read: {why}", th: "อ่านรายการเพลงนี้ได้แค่ {n} เพลงแรก: {why}", es: "Solo se pudieron leer las primeras {n} canciones de esta lista: {why}", n = items.len(), why = say::why(&e.to_string())), "youtube: playlist {list}: stopped after {} tracks ({e})", items.len()),
        }
    }
    items.truncate(max_tracks());
    let name = data["metadata"]["playlistMetadataRenderer"]["title"].as_str().unwrap_or("YouTube playlist").to_string();
    as_playlist(name, &items)
}

/// Mixes ("RD" + video id) are made for each visitor and have no playlist page: they only come with a video.
/// `RDCLAK...` lists are ordinary YouTube Music playlists.
fn is_mix(list: &str) -> bool { list.starts_with("RD") && !list.starts_with("RDCLAK") }

fn mix(video: &str, list: &str) -> Result<Loaded, String> {
    if video.len() != 11 { return Err("youtube: this mix needs a link that also names a video".into()); }
    let html = fetch_page(&format!("https://www.youtube.com/watch?v={video}&list={list}&hl=en"), "ytInitialData = ")?;
    let data = json_after(&html, "ytInitialData = ").ok_or("youtube: mix page not readable (layout changed)")?;
    let panel = &data["contents"]["twoColumnWatchNextResults"]["playlist"]["playlist"];
    as_playlist(panel["title"].as_str().unwrap_or("YouTube mix").to_string(), &mix_items(panel))
}

fn mix_items(panel: &Value) -> Vec<Meta> {
    panel["contents"].as_array().into_iter().flatten().filter_map(|c| {
        let v = &c["playlistPanelVideoRenderer"];
        let id = v["videoId"].as_str().filter(|i| valid_id(i))?;
        let (title, author, ms) = (text_of(&v["title"]), text_of(&v["longBylineText"]), clock_ms(&text_of(&v["lengthText"])));
        if title.is_empty() || ms == 0 { return None; }
        Some(Meta { identifier: id.into(), title, author: if author.is_empty() { "Unknown".into() } else { author }, length_ms: ms,
                    uri: watch_url(id), artwork: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")), isrc: None })
    }).collect()
}

/// path of a channel's page: "@handle", "channel/UC...", "c/name" or "user/name"
fn channel_path(url: &str) -> Option<String> {
    let safe = |s: &str| !s.is_empty() && s.len() <= 200 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '%'));
    match path_segments(url).as_slice() {
        [h, ..] if h.strip_prefix('@').is_some_and(safe) => Some(h.clone()),
        [kind, name, ..] if matches!(kind.as_str(), "channel" | "c" | "user") && safe(name) => Some(format!("{kind}/{name}")),
        _ => None,
    }
}

/// the newest uploads of a channel (one page, about 30)
fn channel(path: &str) -> Result<Loaded, String> {
    let html = fetch_page(&format!("https://www.youtube.com/{path}/videos?hl=en"), "ytInitialData = ")?;
    let data = json_after(&html, "ytInitialData = ").ok_or("youtube: channel page not readable (layout changed)")?;
    let who = data["metadata"]["channelMetadataRenderer"]["title"].as_str().unwrap_or("Unknown");
    let items = playlist_items(&data, who);
    if items.is_empty() { return Err("youtube: this channel has no videos to list".into()); }
    as_playlist(format!("{who} - latest videos"), &items)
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
    Ok(found.iter().take(15).map(super::soundcloud::sc_track).collect())
}

/// YouTube first; when it errors or finds nothing, SoundCloud answers the same query
pub(super) fn search_with_fallback(q: &str) -> Result<Loaded, String> {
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
    tracing::warn!(easy = %say!(en: "YouTube search does not work, searching SoundCloud for \"{q}\" instead", th: "ค้นใน YouTube ไม่ได้ จะค้น \"{q}\" ใน SoundCloud แทน", es: "La búsqueda de YouTube no funciona, se busca \"{q}\" en SoundCloud"), "ytsearch \"{q}\": {why}; using SoundCloud instead");
    match soundcloud_search(&q) {
        Ok(v) if !v.is_empty() => Ok(Loaded::Search(v)),
        Ok(_) => if was_error { Err(why) } else { Ok(Loaded::Empty) },
        Err(e2) => Err(format!("{why}; SoundCloud fallback: {e2}")),
    }
}

/// place of the video a link names in the playlist it opened, -1 when there is none
pub(super) fn selected(p: &Loaded, id: &str) -> i64 {
    let (Loaded::Playlist { tracks, .. }, Some(v)) = (p, video_id(id)) else { return -1 };
    tracks.iter().position(|t| t["info"]["identifier"] == v).map_or(-1, |i| i as i64)
}

impl Plugin for YouTube {
    fn name(&self) -> &'static str { "youtube" }
    fn describes(&self) -> &'static str { "metadata only (videos, playlists, mixes, channels, ytsearch:), audio from SoundCloud" }
    fn source_name(&self) -> &'static str { "youtube" }
    fn handles(&self, id: &str) -> bool { id.starts_with("ytsearch:") || id.starts_with("ytmsearch:") || is_yt(id) }
    fn selected(&self, id: &str, p: &Loaded) -> i64 { if is_yt(id) { selected(p, id) } else { -1 } }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        if let Some(q) = id.strip_prefix("ytsearch:").or_else(|| id.strip_prefix("ytmsearch:")) {
            return search_with_fallback(q.trim());
        }
        let list = query_param(id, "list").filter(|l| valid_id(l));
        if let Some(v) = video_id(id).filter(|v| valid_id(v)) {
            if let Some(l) = list.filter(|_| open_list_of_video()) {
                let found = if is_mix(&l) { mix(&v, &l) } else { playlist(&l) };
                match found {
                    // the video can be missing from its list (removed from it, or past AW_YOUTUBE_MAX_TRACKS)
                    Ok(p) if selected(&p, id) >= 0 => return Ok(p),
                    Ok(_) => tracing::debug!("youtube: {v} is not in the part of list {l} that was read"),
                    Err(e) => tracing::debug!("youtube: list {l} of {v}: {e}"),
                }
            }
            return video(&v).map(|m| Loaded::Track(meta_track("youtube", &m)));
        }
        if let Some(l) = list { return playlist(&l); }
        if let Some(c) = channel_path(id) { return channel(&c); }
        Err("youtube: unsupported link (videos, playlists, mixes, channels and ytsearch: are supported)".into())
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
        assert_eq!(video_id("https://www.youtube.com/embed/videoseries?list=PLabc12345"), None, "a playlist in a page");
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
    fn a_video_is_named_by_whoever_answers_first() {
        fn meta(author: &str, length_ms: u64) -> Meta { Meta { identifier: "x".into(), title: "T".into(), author: author.into(), length_ms, uri: String::new(), artwork: None, isrc: None } }
        fn wait(ms: u64) { std::thread::sleep(Duration::from_millis(ms)); }
        type Page = fn(&str) -> Result<Meta, NoPage>;
        type Named = fn(&str) -> Result<Meta, String>;
        let page: Page = |_| { wait(150); Ok(meta("page", 1000)) };
        let check: Page = |_| { wait(150); Err(NoPage::Server(String::new())) };
        let gone: Page = |_| Err(NoPage::Video("youtube: Video unavailable".into()));
        let named: Named = |_| { wait(20); Ok(meta("named", 1000)) };
        let slow: Named = |_| { wait(600); Ok(meta("named", 1000)) };
        let no_length: Named = |_| Ok(meta("named", 0));
        let nothing: Named = |_| Err("HTTP 404".into());
        let never: Page = |_| panic!("not asked for");
        let who = |known, p, n| { let t = Instant::now(); (soonest("x", known, p, n).map(|m| m.author), t.elapsed().as_millis()) };
        // not known yet: the first good answer, without waiting for the other
        let (r, ms) = who(None, page, slow);
        assert!(r == Ok("page".into()) && ms < 500, "{r:?} {ms}");
        let (r, ms) = who(None, check, named);
        assert!(r == Ok("named".into()) && ms < 140, "{r:?} {ms}");
        // it is known that the page only asks for a check: it is left alone, unless the length is missing
        assert_eq!(who(Some(true), never, named).0, Ok("named".into()));
        assert_eq!(who(Some(true), page, no_length).0, Ok("page".into()));
        assert_eq!(who(Some(true), check, no_length).0, Ok("named".into()));
        // the page works; when it stops to, the other way is taken
        assert_eq!(who(Some(false), page, |_| panic!("not asked for")).0, Ok("page".into()));
        assert_eq!(who(Some(false), check, named).0, Ok("named".into()));
        // what is wrong with a video only its page says
        assert_eq!(who(None, gone, nothing).0, Err("youtube: Video unavailable".into()));
        assert_eq!(who(Some(true), gone, nothing).0, Err("youtube: Video unavailable".into()));
        assert_eq!(who(None, check, nothing).0, Err("youtube: video unavailable (HTTP 404)".into()));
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
        let got = playlist_items(&new, "Unknown");
        assert_eq!(got.len(), 2, "a live entry is left out");
        assert_eq!((got[0].author.as_str(), got[0].length_ms), ("Channel", 3_723_000));
        assert_eq!(got[1].author, "Unknown");
        assert_eq!(playlist_items(&new, "Owner")[1].author, "Owner", "a channel page names its author once");
        let old = json!({"playlistVideoRenderer": {"videoId": "abcde12345", "title": {"runs": [{"text": "Old"}]},
                         "lengthSeconds": "90", "shortBylineText": {"simpleText": "Channel"}}});
        let got = playlist_items(&old, "Unknown");
        assert_eq!((got.len(), got[0].title.as_str(), got[0].length_ms), (1, "Old", 90_000));
    }

    #[test]
    fn the_next_page_token_is_the_track_lists_own() {
        let view = |t: &str| json!({"continuationItemViewModel": {"continuationCommand": {"innertubeCommand": {"continuationCommand": {"token": t}}}}});
        let page = json!({"contents": [{"items": [{"lockupViewModel": {}}, view("tracks")]}, view("recommendations")]});
        assert_eq!(next_token(&page).as_deref(), Some("tracks"));
        let old = json!([{"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "old"}}}}]);
        assert_eq!(next_token(&old).as_deref(), Some("old"));
        assert_eq!(next_token(&json!({"contents": []})), None);
        assert_eq!(client_version("x\"INNERTUBE_CLIENT_VERSION\":\"2.1.0\",y"), Some("2.1.0"));
    }

    #[test]
    fn mixes_are_read_from_the_watch_page() {
        assert!(is_mix("RDdQw4w9WgXcQ") && !is_mix("RDCLAK5uy_abc") && !is_mix("PLabc12345"));
        let panel = json!({"title": "Mix", "contents": [
            {"playlistPanelVideoRenderer": {"videoId": "abcde123456", "title": {"simpleText": "One"}, "longBylineText": {"runs": [{"text": "A"}]}, "lengthText": {"simpleText": "3:34"}}},
            {"playlistPanelVideoRenderer": {"videoId": "abcde123457", "title": {"simpleText": "Live"}}},
            {"automixPreviewVideoRenderer": {}}]});
        let got = mix_items(&panel);
        assert_eq!((got.len(), got[0].author.as_str(), got[0].length_ms), (1, "A", 214_000));
    }

    #[test]
    fn channel_links_are_told_apart_from_other_pages() {
        assert_eq!(channel_path("https://www.youtube.com/@RickAstleyYT/videos").as_deref(), Some("@RickAstleyYT"));
        assert_eq!(channel_path("https://www.youtube.com/channel/UCuAXFkgsw1L7xaCfnd5JJOw").as_deref(), Some("channel/UCuAXFkgsw1L7xaCfnd5JJOw"));
        assert_eq!(channel_path("https://www.youtube.com/feed/trending"), None);
        assert_eq!(channel_path("https://www.youtube.com/@a@b"), None);
    }

    #[test]
    fn the_linked_video_is_selected_in_its_playlist() {
        let m = |id: &str| Meta { identifier: id.into(), title: "T".into(), author: "A".into(), length_ms: 1000, uri: watch_url(id), artwork: None, isrc: None };
        let p = as_playlist("L".into(), &[m("abcde123456"), m("abcde123457")]).ok().unwrap();
        assert_eq!(YouTube.selected("https://www.youtube.com/watch?v=abcde123457&list=PLabc12345", &p), 1);
        assert_eq!(YouTube.selected("https://youtu.be/zzzzz123457?list=PLabc12345", &p), -1);
        assert_eq!(YouTube.selected("https://www.youtube.com/playlist?list=PLabc12345", &p), -1);
    }
}
