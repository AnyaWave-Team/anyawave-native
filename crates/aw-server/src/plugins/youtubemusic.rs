//! YouTube Music: songs, albums, playlists, artists (their top songs) and radios, plus `ytmsearch:`.
//! Metadata only, from the site's own public interface (no key, unofficial: it can break when the site changes).
//! It names the artist and the song apart and knows the real length, where YouTube only has a video's title, so the
//! audio is matched better. Whatever it cannot answer is handed to the YouTube plugin.
//! Tracks say `sourceName: youtube`, as Lavalink's YouTube source does: they are the same videos.
//!
//! A music video is longer or shorter than its song. The song's own length is looked up when the audio is matched
//! (`song_of`), so that the scenes around it are not taken for a part of it.
use aw_engine::say;
use super::util::{clock_ms, collect_key, match_track, path_segments, query_param, text_of, Meta};
use super::{resolve::{self, Cand}, youtube, Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

pub struct YouTubeMusic;

const API: &str = "https://music.youtube.com/youtubei/v1";
/// the site still accepts versions that are years old
const CLIENT_VERSION: &str = "1.20261201.01.00";
/// search filter: songs only (no videos, albums, artists)
const SONGS: &str = "EgWKAQIIAWoKEAkQBRAKEAMQBA==";
const ROW: &str = "musicResponsiveListItemRenderer";
const SEARCH_RESULTS: usize = 20;
/// a page holds 100 rows
const PAGE: usize = 100;
/// `src` of a play token whose length is a music video's
pub const VIDEO: &str = "ytmvideo";

fn is_ytm(id: &str) -> bool { sc::host_of(id).is_some_and(|h| h == "music.youtube.com") }

fn ask(endpoint: &str, body: Value, only: Option<&str>) -> Result<Value, String> {
    let mut body = body;
    body["context"] = json!({"client": {"clientName": "WEB_REMIX", "clientVersion": CLIENT_VERSION, "hl": "en"}});
    let body = body.to_string();
    let agent = sc::agent_waiting(10);
    #[allow(clippy::result_large_err)]   // the error of ureq is that large
    let send = || {
        let mut r = agent.post(&format!("{API}/{endpoint}?prettyPrint=false"))
            .set("Content-Type", "application/json").set("Origin", "https://music.youtube.com");
        if let Some(fields) = only { r = r.set("X-Goog-FieldMask", fields); }
        r.send_string(&body)
    };
    let answer = match send() {
        Err(ureq::Error::Status(c, _)) if c == 429 || c >= 500 => { std::thread::sleep(Duration::from_millis(400)); send() }
        // a kept connection that was closed meanwhile, a lost packet
        Err(ureq::Error::Transport(t)) if t.kind() != ureq::ErrorKind::Dns => send(),
        r => r,
    };
    // the answers of long lists pass ureq's limit for `into_string`
    let answer = answer.map_err(|e| match e {
        ureq::Error::Status(c, _) => format!("youtube music: HTTP {c}"),
        ureq::Error::Transport(t) => format!("youtube music: {}", t.kind()),
    })?;
    serde_json::from_reader(std::io::Read::take(answer.into_reader(), 32 << 20)).map_err(|e| format!("youtube music: answer not readable ({e})"))
}

// ------------------------------------------------------------------ links
#[derive(Debug, PartialEq)]
enum Link {
    Video(String, Option<String>),
    List(String),
    /// an album's page
    Album(String),
    Artist(String),
    /// "@name": the site has to say whose it is
    Handle(String),
}

fn valid(s: &str) -> bool {
    (5..=80).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn parse_link(url: &str) -> Option<Link> {
    let list = query_param(url, "list").filter(|l| valid(l));
    let segs = path_segments(url);
    let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
    match segs[..] {
        ["watch"] => match query_param(url, "v").filter(|v| valid(v)) {
            Some(v) => Some(Link::Video(v, list)),
            None => list.map(Link::List),
        },
        ["playlist"] => list.map(Link::List),
        ["browse", id] | ["channel", id] if valid(id) => {
            if id.starts_with("MPREb_") { Some(Link::Album(id.into())) }
            else if id.starts_with("UC") { Some(Link::Artist(id.into())) }
            else { id.strip_prefix("VL").map(|l| Link::List(l.into())) }
        }
        [h] if h.len() <= 200 && h.strip_prefix('@').is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || "-_.%".contains(c))) => Some(Link::Handle(h.into())),
        _ => None,
    }
}

// ------------------------------------------------------------------ reading the answers
struct Item {
    meta: Meta,
    /// "MUSIC_VIDEO_TYPE_ATV" = the song itself, "_OMV" = the official video, others = any upload
    kind: String,
    album: Option<String>,
}

impl Item {
    fn track(&self) -> Value {
        let matched_as = match self.kind.as_str() {
            "MUSIC_VIDEO_TYPE_ATV" => "youtubemusic",
            "MUSIC_VIDEO_TYPE_OMV" => VIDEO,
            // somebody's upload: its title may be "Artist - Song", as on YouTube
            _ => "youtube",
        };
        match_track("youtube", matched_as, &self.meta, None)
    }
}

fn first(v: &Value, key: &str) -> Value {
    let mut out = Vec::new();
    collect_key(v, key, &mut out, 1);
    out.pop().unwrap_or(Value::Null)
}

/// "The Weeknd • Starboy • 3:51" -> its parts
fn parts(text: &str) -> Vec<&str> { text.split(" \u{2022} ").map(str::trim).collect() }

fn artwork(v: &Value, id: &str) -> String {
    let url = first(v, "thumbnails").as_array().and_then(|t| t.last()?["url"].as_str().map(str::to_string)).unwrap_or_default();
    match url.rsplit_once("=w") {
        // album covers come in any size that is asked for
        Some((cover, _)) if sc::host_of(&url).is_some_and(|h| h.ends_with(".googleusercontent.com")) => format!("{cover}=w544-h544-l90-rj"),
        _ => format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
    }
}

fn item(id: &str, title: String, author: &str, length_ms: u64, v: &Value, album: Option<String>) -> Option<Item> {
    if !valid(id) || title.is_empty() || length_ms == 0 { return None; }
    Some(Item {
        meta: Meta {
            identifier: id.into(), title, author: if author.is_empty() { "Unknown".into() } else { author.into() }, length_ms,
            uri: format!("https://music.youtube.com/watch?v={id}"), artwork: Some(artwork(&v["thumbnail"], id)), isrc: None,
        },
        kind: first(v, "musicVideoType").as_str().unwrap_or_default().to_string(),
        album,
    })
}

/// a line of a search, a playlist or an album. None: it cannot be played (greyed out, no length)
fn row(v: &Value) -> Option<Item> {
    let columns: Vec<&Value> = v["flexColumns"].as_array()?.iter().map(|c| &c["musicResponsiveListItemFlexColumnRenderer"]["text"]).collect();
    let byline = text_of(columns.get(1)?);
    let byline = parts(&byline);
    // lists have a column for it, searches end the second line with it
    let length = match &v["fixedColumns"][0]["musicResponsiveListItemFixedColumnRenderer"]["text"] {
        Value::Null => clock_ms(byline.last()?),
        t => clock_ms(&text_of(t)),
    };
    let album = columns.iter().flat_map(|c| c["runs"].as_array().into_iter().flatten())
        .find(|r| r["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str().is_some_and(|b| b.starts_with("MPREb_")))
        .and_then(|r| r["text"].as_str()).map(str::to_string);
    item(v["playlistItemData"]["videoId"].as_str()?, text_of(columns[0]), byline[0], length, v, album)
}

fn rows(v: &Value, limit: usize) -> Vec<Item> {
    let mut found = Vec::new();
    collect_key(v, ROW, &mut found, limit);
    found.iter().filter_map(row).collect()
}

/// a line of the "up next" list
fn panel_item(v: &Value) -> Option<Item> {
    let byline = text_of(&v["longBylineText"]);
    item(v["videoId"].as_str()?, text_of(&v["title"]), parts(&byline)[0], clock_ms(&text_of(&v["lengthText"])), v, None)
}

fn panel(v: &Value) -> Vec<Item> {
    let mut found = Vec::new();
    collect_key(v, "playlistPanelVideoRenderer", &mut found, PAGE);
    found.iter().filter_map(panel_item).collect()
}

fn as_playlist(name: String, items: &[Item]) -> Result<Loaded, String> {
    if items.is_empty() { return Err("youtube music: empty, private or unavailable list".into()); }
    Ok(Loaded::Playlist { name, tracks: items.iter().map(Item::track).collect() })
}

// ------------------------------------------------------------------ loading
fn video(id: &str) -> Result<Loaded, String> {
    let v = ask("next", json!({"videoId": id}), None)?;
    panel(&v).iter().find(|i| i.meta.identifier == id).map(|i| Loaded::Track(i.track())).ok_or_else(|| "youtube music: video unavailable".into())
}

/// Radios are made for each visitor and have no page of their own, only an "up next" list (its first 50).
fn radio(list: &str, video: Option<&str>) -> Result<Loaded, String> {
    let mut body = json!({"playlistId": list});
    if let Some(id) = video { body["videoId"] = json!(id); }
    let v = ask("next", body, None)?;
    let name = text_of(&first(&v, "musicQueueHeaderRenderer")["subtitle"]);
    as_playlist(if name.is_empty() { "YouTube Music radio".into() } else { name }, &panel(&v))
}

fn is_radio(list: &str) -> bool { list.starts_with("RD") && !list.starts_with("RDCLAK") }

/// `name`: what to call it when the page does not say
fn list(list: &str, video: Option<&str>, name: Option<String>) -> Result<Loaded, String> {
    if is_radio(list) { return radio(list, video); }
    let page = ask("browse", json!({"browseId": format!("VL{list}")}), None)?;
    let shelf = first(&page, "musicPlaylistShelfRenderer");
    let mut items = rows(&shelf, PAGE);
    let mut token = youtube::next_token(&shelf);
    while let Some(t) = token.take().filter(|_| items.len() < youtube::max_tracks()) {
        match ask("browse", json!({"continuation": t}), None) {
            Ok(v) => {
                let more = rows(&v, PAGE);
                if more.is_empty() { break; }
                items.extend(more);
                token = youtube::next_token(&v).filter(|new| *new != t);
            }
            // the tracks read so far are still a good answer
            Err(e) => tracing::warn!(easy = %say!(en: "Only the first {n} songs of this list could be read: {why}", th: "อ่านรายการเพลงนี้ได้แค่ {n} เพลงแรก: {why}", es: "Solo se pudieron leer las primeras {n} canciones de esta lista: {why}", n = items.len(), why = say::why(&e.to_string())), "youtube music: list {list}: stopped after {} tracks ({e})", items.len()),
        }
    }
    items.truncate(youtube::max_tracks());
    let title = text_of(&first(&page, "musicResponsiveHeaderRenderer")["title"]);
    let name = name.or_else(|| Some(title).filter(|t| !t.is_empty()))
        // an album opened by its list has no heading, but every row names it
        .or_else(|| items.first()?.album.clone().filter(|_| list.starts_with("OLAK5uy_")))
        .unwrap_or_else(|| "YouTube Music playlist".into());
    as_playlist(name, &items)
}

/// The page's own rows are the music videos; the list it belongs to has the songs.
fn album(id: &str) -> Result<Loaded, String> {
    let page = ask("browse", json!({"browseId": id}), Some("microformat"))?;
    let url = first(&page, "urlCanonical");
    let l = url.as_str().and_then(|u| query_param(u, "list")).filter(|l| valid(l)).ok_or("youtube music: album not found")?;
    list(&l, None, first(&page, "title").as_str().map(str::to_string))
}

fn artist(id: &str) -> Result<Loaded, String> {
    let page = ask("browse", json!({"browseId": id}), None)?;
    let who = page["microformat"]["microformatDataRenderer"]["title"].as_str().unwrap_or("Artist").to_string();
    let shelf = first(&page, "musicShelfRenderer");
    let l = first(&shelf["title"], "browseId");
    let l = l.as_str().and_then(|b| b.strip_prefix("VL")).filter(|l| valid(l)).ok_or("youtube music: this channel has no songs")?;
    list(l, None, Some(format!("{who} - top songs")))
}

fn handle(h: &str) -> Result<Loaded, String> {
    let v = ask("navigation/resolve_url", json!({"url": format!("https://music.youtube.com/{h}")}), None)?;
    // an unknown name leads to the home page
    let id = v["endpoint"]["browseEndpoint"]["browseId"].as_str().filter(|b| b.starts_with("UC") && valid(b)).ok_or("youtube music: no such artist")?;
    artist(id)
}

fn open(link: &Link) -> Result<Loaded, String> {
    match link {
        Link::Video(v, Some(l)) if youtube::open_list_of_video() => match list(l, Some(v), None) {
            Ok(p) if holds(&p, v) => Ok(p),
            // the song can be missing from its list (removed from it, or past the most that is read)
            Ok(_) => video(v),
            Err(e) => { tracing::debug!("youtube music: list {l} of {v}: {e}"); video(v) }
        },
        Link::Video(v, _) => video(v),
        Link::List(l) => list(l, None, None),
        Link::Album(a) => album(a),
        Link::Artist(a) => artist(a),
        Link::Handle(h) => handle(h),
    }
}

fn holds(p: &Loaded, video: &str) -> bool {
    matches!(p, Loaded::Playlist { tracks, .. } if tracks.iter().any(|t| t["info"]["identifier"] == video))
}

/// the same thing on YouTube, for what this site does not answer
fn on_youtube(link: &Link, id: &str) -> Option<String> {
    match link {
        Link::Album(_) => None,
        Link::Artist(a) => Some(format!("https://www.youtube.com/channel/{a}")),
        Link::List(l) => Some(format!("https://www.youtube.com/playlist?list={l}")),
        _ => Some(id.to_string()),
    }
}

fn search(q: &str) -> Result<Vec<Value>, String> {
    let v = ask("search", json!({"query": q, "params": SONGS}), None)?;
    // the filter leaves the kind out: these are all songs
    Ok(rows(&v, SEARCH_RESULTS).into_iter().map(|mut i| { i.kind = "MUSIC_VIDEO_TYPE_ATV".into(); i.track() }).collect())
}

impl Plugin for YouTubeMusic {
    fn name(&self) -> &'static str { "youtubemusic" }
    fn describes(&self) -> &'static str { "metadata only (songs, albums, playlists, artists, radios, ytmsearch:), audio from SoundCloud/Audius" }
    fn source_name(&self) -> &'static str { "youtube" }
    fn handles(&self, id: &str) -> bool { id.starts_with("ytmsearch:") || is_ytm(id) }
    fn selected(&self, id: &str, p: &Loaded) -> i64 { if is_ytm(id) { youtube::selected(p, id) } else { -1 } }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        if let Some(q) = id.strip_prefix("ytmsearch:") {
            let q: String = q.trim().chars().take(300).collect();
            if q.is_empty() { return Ok(Loaded::Empty); }
            match search(&q) {
                Ok(v) if !v.is_empty() => return Ok(Loaded::Search(v)),
                Ok(_) => tracing::debug!("ytmsearch \"{q}\": no songs, asking YouTube"),
                Err(e) => tracing::warn!(easy = %say!(en: "YouTube Music search does not work, searching YouTube for \"{q}\" instead", th: "ค้นใน YouTube Music ไม่ได้ จะค้น \"{q}\" ใน YouTube แทน", es: "La búsqueda de YouTube Music no funciona, se busca \"{q}\" en YouTube"), "ytmsearch \"{q}\": {e}; asking YouTube"),
            }
            return youtube::search_with_fallback(&q);
        }
        let link = parse_link(id).ok_or("youtube music: unsupported link (songs, albums, playlists, artists and radios are supported)")?;
        open(&link).or_else(|e| {
            let Some(other) = on_youtube(&link, id) else { return Err(e) };
            tracing::debug!("{e}; asking YouTube");
            youtube::YouTube.load(&other).map_err(|e2| format!("{e}; {e2}"))
        })
    }
}

// ------------------------------------------------------------------ the song of a music video
#[derive(Clone, Debug, PartialEq)]
pub struct Song { pub title: String, pub author: String, pub len_ms: u64 }

type Lookup = Arc<OnceLock<Result<Option<Song>, ()>>>;
static SONGS_OF: Mutex<Option<HashMap<String, Lookup>>> = Mutex::new(None);
const SONGS_MAX: usize = 2000;

/// only what `find_song` reads: 9 KB instead of 200
const SONG_FIELDS: &str = "contents.tabbedSearchResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicShelfRenderer.contents.musicResponsiveListItemRenderer.flexColumns.musicResponsiveListItemFlexColumnRenderer.text.runs.text,contents.tabbedSearchResultsRenderer.tabs.tabRenderer.content.sectionListRenderer.contents.musicShelfRenderer.contents.musicResponsiveListItemRenderer.playlistItemData";

/// The song a music video belongs to. None: there is none, or it could not be asked for. Blocking; asked once per video.
pub fn song_of(title: &str, author: &str) -> Option<Song> {
    let key = format!("{title}\n{author}");
    let cell = {
        let mut g = SONGS_OF.lock().ok()?;
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() >= SONGS_MAX { m.clear(); }
        m.entry(key.clone()).or_default().clone()
    };
    let answer = cell.get_or_init(|| {
        let v = ask("search", json!({"query": format!("{author} {title}"), "params": SONGS}), Some(SONG_FIELDS))
            .map_err(|e| tracing::debug!("{e}: \"{title}\" keeps the length of its video"))?;
        Ok(find_song(&rows(&v, 5), title, author))
    });
    match answer {
        Ok(s) => s.clone(),
        // ask again next time
        Err(()) => { if let Ok(mut g) = SONGS_OF.lock() { if let Some(m) = g.as_mut() { m.remove(&key); } } None }
    }
}

fn find_song(found: &[Item], title: &str, author: &str) -> Option<Song> {
    let cands: Vec<Cand> = found.iter().map(|i| Cand {
        title: i.meta.title.clone(), author: i.meta.author.clone(), duration_ms: i.meta.length_ms, preview_only: false, url: String::new(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false
    }).collect();
    let c = resolve::same_song(&cands, title, author)?;
    Some(Song { title: c.title.clone(), author: c.author.clone(), len_ms: c.duration_ms })
}

// ------------------------------------------------------------------ the own audio of a song
/// YouTube Music tells whole seconds
const SAME_LENGTH_MS: u64 = 2_000;

/// The video that holds the audio of this very song: same name, artist, version and length. Ok(None): it is not there.
/// Blocking.
pub fn audio_of(title: &str, author: &str, pairs: &[(String, String)], full: &str, len_ms: u64) -> Result<Option<String>, String> {
    let v = ask("search", json!({"query": format!("{author} {title}"), "params": SONGS}), Some(SONG_FIELDS))?;
    Ok(find_audio(&rows(&v, SEARCH_RESULTS), pairs, full, len_ms))
}

fn find_audio(found: &[Item], pairs: &[(String, String)], full: &str, len_ms: u64) -> Option<String> {
    let cands: Vec<Cand> = found.iter().filter(|i| i.meta.length_ms.abs_diff(len_ms) <= SAME_LENGTH_MS).map(|i| Cand {
        title: i.meta.title.clone(), author: i.meta.author.clone(), duration_ms: i.meta.length_ms, preview_only: false, url: i.meta.identifier.clone(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false
    }).collect();
    resolve::surely(&cands, pairs, full, len_ms).map(|c| c.url.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(runs: &[&str]) -> Value { json!({"text": {"runs": runs.iter().map(|t| json!({"text": t})).collect::<Vec<_>>()}}) }
    fn line(id: &str, flex: &[&[&str]], length: Option<&str>) -> Value {
        let mut v = json!({"playlistItemData": {"videoId": id},
            "thumbnail": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [{"url": "https://yt3.googleusercontent.com/abc=w60-h60-l90-rj"}, {"url": "https://yt3.googleusercontent.com/abc=w120-h120-l90-rj"}]}}},
            "flexColumns": flex.iter().map(|r| json!({"musicResponsiveListItemFlexColumnRenderer": text(r)})).collect::<Vec<_>>()});
        if let Some(l) = length { v["fixedColumns"] = json!([{"musicResponsiveListItemFixedColumnRenderer": text(&[l])}]); }
        json!({ROW: v})
    }

    #[test]
    fn links_are_told_apart() {
        let p = |u: &str| parse_link(&format!("https://music.youtube.com/{u}"));
        assert_eq!(p("watch?v=dQw4w9WgXcQ&si=x"), Some(Link::Video("dQw4w9WgXcQ".into(), None)));
        assert_eq!(p("watch?v=dQw4w9WgXcQ&list=RDAMVMdQw4w9WgXcQ"), Some(Link::Video("dQw4w9WgXcQ".into(), Some("RDAMVMdQw4w9WgXcQ".into()))));
        assert_eq!(p("playlist?list=OLAK5uy_abc"), Some(Link::List("OLAK5uy_abc".into())));
        assert_eq!(p("browse/VLPLabc12345"), Some(Link::List("PLabc12345".into())));
        assert_eq!(p("browse/MPREb_abc"), Some(Link::Album("MPREb_abc".into())));
        assert_eq!(p("channel/UCabc123"), Some(Link::Artist("UCabc123".into())));
        assert_eq!(p("@TheWeeknd"), Some(Link::Handle("@TheWeeknd".into())));
        for u in ["", "explore", "browse/FEmusic_home", "watch?v=a/../b", "playlist?list=a%20b%20c", "@", "@a/b"] { assert_eq!(p(u), None, "{u}"); }
    }

    #[test]
    fn only_its_own_host_is_handled() {
        let h = |u: &str| YouTubeMusic.handles(u);
        assert!(h("https://music.youtube.com/watch?v=dQw4w9WgXcQ") && h("ytmsearch:a"));
        for u in ["https://www.youtube.com/watch?v=dQw4w9WgXcQ", "ytsearch:a", "https://music.youtube.com@evil.example/", "https://music.youtube.com.evil.example/"] { assert!(!h(u), "{u}"); }
    }

    #[test]
    fn rows_of_searches_and_lists_are_read() {
        let v = json!([line("abcde123456", &[&["Song"], &["A", " & ", "B", " \u{2022} ", "Album", " \u{2022} ", "3:51"], &["1M plays"]], None),
            line("abcde123457", &[&["Other"], &["C"], &[]], Some("1:02:03")),
            line("abcde123458", &[&["No length"], &["C"], &[]], None)]);
        let got = rows(&v, 100);
        assert_eq!(got.len(), 2);
        let m = &got[0].meta;
        assert_eq!((m.title.as_str(), m.author.as_str(), m.length_ms), ("Song", "A & B", 231_000));
        assert_eq!(m.artwork.as_deref(), Some("https://yt3.googleusercontent.com/abc=w544-h544-l90-rj"));
        assert_eq!((got[1].meta.author.as_str(), got[1].meta.length_ms), ("C", 3_723_000));
    }

    #[test]
    fn the_up_next_list_is_read() {
        let v = json!([{"playlistPanelVideoRenderer": {"videoId": "abcde123456", "title": text(&["Song (Official Video)"])["text"], "longBylineText": text(&["A", " \u{2022} ", "2B views"])["text"],
            "lengthText": text(&["4:34"])["text"], "navigationEndpoint": {"musicVideoType": "MUSIC_VIDEO_TYPE_OMV"}}}, {"automixPreviewVideoRenderer": {}}]);
        let got = panel(&v);
        assert_eq!((got.len(), got[0].meta.author.as_str(), got[0].meta.length_ms, got[0].kind.as_str()), (1, "A", 274_000, "MUSIC_VIDEO_TYPE_OMV"));
        assert_eq!(got[0].track()["info"]["sourceName"], "youtube");
    }

    #[test]
    fn a_video_gets_the_length_of_its_song_and_no_other() {
        let songs = |t: &[(&str, &str)]| rows(&t.iter().map(|(t, by)| line("abcde123456", &[&[t], &[by]], None)).collect(), 5);
        let found = songs(&[("Starboy (Kygo Remix)", "The Weeknd \u{2022} X \u{2022} 3:10"), ("Starboy (feat. Daft Punk)", "The Weeknd \u{2022} Starboy \u{2022} 3:51"), ("Starboy", "Ayo Stylezz \u{2022} Starboy \u{2022} 3:16")]);
        assert_eq!(find_song(&found, "Starboy ft. Daft Punk (Official Video)", "The Weeknd").unwrap().len_ms, 231_000);
        assert_eq!(find_song(&found, "Starboy (Live)", "The Weeknd"), None, "a concert is not the song");
        assert_eq!(find_song(&found, "Blinding Lights", "The Weeknd"), None);
        assert_eq!(find_song(&found, "Starboy", "Somebody Else"), None);
    }

    #[test]
    fn the_audio_of_a_song_has_its_artist_version_and_length() {
        // as YouTube Music answered on 2026-12-27
        let v: Vec<Value> = [("LkTLCCEqwV4", "hate that i made you love me x One Of The Girls (Sped Up)", "Ecra \u{2022} hate that i made you love me x One Of The Girls \u{2022} 3:21"),
            ("VpnlNE7MkGo", "hate that i made you love me x One Of The Girls (Dark Pop)", "Ecra \u{2022} hate that i made you love me x One Of The Girls \u{2022} 3:37"),
            ("ZN2hwjrltRs", "hate that i made you love me x One of the Girls (Sped Up)", "Farizki \u{2022} hate that i made you love me x One of the Girls \u{2022} 3:18"),
            ("gi8538K6Utw", "Danza Kuduro (From \"Fast & Furious 5\")", "Boricua Boys \u{2022} Furious and Fast (Soundtrack Inspired by the Franchise) \u{2022} 3:18"),
            ("LszrNDvIivU", "Danza Kuduro (Version MTO) (feat. Don Omar)", "Lucenzo \u{2022} Emigrante Del Mundo \u{2022} 3:37"),
            ("EKjdR-5XKYs", "Danza Kuduro (feat. Don Omar)", "Lucenzo \u{2022} Danza Kuduro 2019 (Luigi Ramirez Remix) \u{2022} 3:17")]
            .iter().map(|(id, t, by)| line(id, &[&[t], &[by]], None)).collect();
        let found = rows(&json!(v), 20);
        assert_eq!(found.len(), 6);
        let id = |title: &str, author: &str, len: u64| { let (p, f) = resolve::names_of("spotify", title, author); find_audio(&found, &p, &f, len) };
        assert_eq!(id("hate that i made you love me x One Of The Girls - Sped Up", "Ecra", 200_071).as_deref(), Some("LkTLCCEqwV4"));
        assert_eq!(id("Danza Kuduro (From \"Fast & Furious 5\")", "Boricua Boys", 198_000).as_deref(), Some("gi8538K6Utw"));
        assert_eq!(id("Danza Kuduro - Version MTO", "Lucenzo, Don Omar", 216_352).as_deref(), Some("LszrNDvIivU"));
        // another singer, another length
        assert_eq!(id("Danza Kuduro", "Los Brothers", 198_000), None);
        assert_eq!(id("Danza Kuduro (From \"Fast & Furious 5\")", "Boricua Boys", 240_000), None);
    }
}
