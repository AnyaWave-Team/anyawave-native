//! Amazon Music: metadata only (title, artists, length, ISRC, cover). Audio is matched when the track is played
//! (SoundCloud first, then Audius, see resolve.rs); Amazon Music's own streams are DRM protected and never played.
//! Reads the public share pages of Amazon Music: each page carries schema.org JSON-LD (MusicRecording / MusicAlbum /
//! Playlist / MusicGroup) with everything needed. There is no key and no login.
//! Links: music.amazon.<tld>/tracks|albums|playlists|artists/<id>, `?trackAsin=<id>` (one track of an album) and
//! amazon.<tld>/dp/<id>.
//! No search: Amazon Music has no public search endpoint. The official Amazon Music Web API is a closed beta that
//! needs an approved developer account, so it is not used. Search with another service instead.
//! Unofficial: Amazon can change its pages or refuse this server (bot check); the error says so when it happens.
//! Optional: AW_AMAZON_USER_AGENT=...  the User-Agent sent to Amazon (default: the same browser User-Agent as the
//! other plugins).
use super::util::{meta_track, path_segments, query_param, Meta};
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::Value;
use std::sync::OnceLock;

pub struct AmazonMusic;

const SRC: &str = "amazonmusic";
const MAX_TRACKS: usize = 100;

fn host_without_port(id: &str) -> String {
    sc::host_of(id).unwrap_or_default().split(':').next().unwrap_or("").to_ascii_lowercase()
}

/// music.amazon.com, music.amazon.co.uk, www.amazon.de, amazon.co.jp ...: the part after "amazon." is a domain ending
fn is_amazon_host(h: &str) -> bool {
    let rest = h.strip_prefix("music.amazon.").or_else(|| h.strip_prefix("www.amazon.")).or_else(|| h.strip_prefix("amazon."));
    match rest {
        Some(r) => !r.is_empty() && r.len() <= 8 && r.chars().all(|c| c.is_ascii_lowercase() || c == '.') && !r.starts_with('.') && !r.ends_with('.'),
        None => false,
    }
}

fn is_amazon(id: &str) -> bool { is_amazon_host(&host_without_port(id)) }

/// "www.amazon.de" -> "music.amazon.de"
fn music_host(h: &str) -> String {
    let tld = h.strip_prefix("music.amazon.").or_else(|| h.strip_prefix("www.amazon.")).or_else(|| h.strip_prefix("amazon.")).unwrap_or("com");
    format!("music.amazon.{tld}")
}

fn asin_ok(s: &str) -> bool { s.len() >= 8 && s.len() <= 40 && s.chars().all(|c| c.is_ascii_alphanumeric()) }

#[derive(Debug, PartialEq)]
struct Ref {
    kind: &'static str, // "track" | "album" | "playlist" | "artist" | "dp"
    id: String,
    /// one track of an album page (?trackAsin=)
    track: Option<String>,
    host: String,
}

fn parse_ref(url: &str) -> Option<Ref> {
    let host = music_host(&host_without_port(url));
    let segs = path_segments(url);
    let i = segs.iter().position(|s| matches!(s.as_str(), "tracks" | "track" | "albums" | "album" | "playlists" | "playlist" | "artists" | "artist" | "dp"))?;
    let kind = match segs[i].as_str() {
        "tracks" | "track" => "track",
        "albums" | "album" => "album",
        "playlists" | "playlist" => "playlist",
        "artists" | "artist" => "artist",
        _ => "dp",
    };
    let id = segs.get(i + 1)?.clone();
    if !asin_ok(&id) { return None; }
    let track = query_param(url, "trackAsin").filter(|t| asin_ok(t));
    Some(Ref { kind, id, track, host })
}

// ------------------------------------------------------------------ page parsing
fn unescape(s: &str) -> String { s.replace("&quot;", "\"").replace("&amp;", "&").replace("&#39;", "'").replace("&lt;", "<").replace("&gt;", ">") }

/// every JSON-LD block of the page, parsed; blocks that are not JSON are ignored. Arrays and @graph are flattened.
fn json_ld(html: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(i) = rest.find("application/ld+json") {
        let after = &rest[i..];
        let Some(open) = after.find('>') else { break };
        let body = &after[open + 1..];
        let Some(end) = body.find("</script>") else { break };
        let raw = &body[..end];
        if let Some(v) = serde_json::from_str::<Value>(raw).ok().or_else(|| serde_json::from_str::<Value>(&unescape(raw)).ok()) {
            let mut flat = |v: &Value| {
                match v {
                    Value::Array(a) => out.extend(a.iter().cloned()),
                    Value::Object(_) => {
                        if let Some(g) = v["@graph"].as_array() { out.extend(g.iter().cloned()); } else { out.push(v.clone()); }
                    }
                    _ => {}
                }
            };
            flat(&v);
        }
        rest = &body[end..];
    }
    out
}

fn has_type(v: &Value, wanted: &[&str]) -> bool {
    match &v["@type"] {
        Value::String(s) => wanted.contains(&s.as_str()),
        Value::Array(a) => a.iter().any(|t| t.as_str().map(|s| wanted.contains(&s)).unwrap_or(false)),
        _ => false,
    }
}

/// artwork of the page: the Amazon Music header image or the og:image tag
fn page_artwork(html: &str) -> Option<String> {
    let grab = |marker: &str| -> Option<String> {
        let i = html.find(marker)? + marker.len();
        let rest = &html[i..];
        let u = &rest[..rest.find('"')?];
        let u = unescape(u);
        if u.starts_with("https://") { Some(u) } else { None }
    };
    grab("image-src=\"").or_else(|| {
        let i = html.find("property=\"og:image\"")?;
        let tag_start = html[..i].rfind('<')?;
        let tag_end = i + html[i..].find('>')?;
        let tag = &html[tag_start..tag_end];
        let c = tag.find("content=\"")? + "content=\"".len();
        let u = unescape(&tag[c..c + tag[c..].find('"')?]);
        if u.starts_with("https://") { Some(u) } else { None }
    })
}

/// "PT3M45S" -> 225000, "PT1H2M3.5S" -> 3723500
fn iso_duration_ms(d: &str) -> u64 {
    let Some(t) = d.trim().strip_prefix("PT").or_else(|| d.trim().strip_prefix("P0DT")) else { return 0 };
    let (mut total, mut num) = (0.0f64, String::new());
    for c in t.chars() {
        match c {
            '0'..='9' | '.' => num.push(c),
            'H' | 'M' | 'S' => {
                let n: f64 = num.parse().unwrap_or(0.0);
                total += n * match c { 'H' => 3600.0, 'M' => 60.0, _ => 1.0 };
                num.clear();
            }
            _ => return 0,
        }
    }
    if total.is_finite() && total > 0.0 { (total * 1000.0).round() as u64 } else { 0 }
}

fn artists_of(v: &Value) -> Option<String> {
    let list: Vec<&Value> = match &v["byArtist"] {
        Value::Array(a) => a.iter().collect(),
        Value::Null => vec![],
        o => vec![o],
    };
    let mut names: Vec<String> = Vec::new();
    for a in list {
        if let Some(n) = a["name"].as_str().map(str::trim).filter(|n| !n.is_empty()) {
            if !names.iter().any(|x| x == n) { names.push(n.to_string()); }
        }
    }
    if names.is_empty() { v["author"]["name"].as_str().map(str::trim).filter(|n| !n.is_empty()).map(|n| n.to_string()) } else { Some(names.join(", ")) }
}

/// the ASIN inside a track url: ".../tracks/B01DPROY60" or "...?trackAsin=B01DPROY60"
fn asin_of(url: &str) -> Option<String> {
    query_param(url, "trackAsin").filter(|t| asin_ok(t)).or_else(|| path_segments(url).last().cloned().filter(|s| asin_ok(s)))
}

fn amazon_url(u: Option<&str>) -> Option<String> {
    u.map(str::trim).filter(|u| (u.starts_with("https://") || u.starts_with("http://")) && is_amazon(u)).map(|u| u.to_string())
}

fn meta_of(t: &Value, fallback_artist: &str, artwork: Option<&str>, page: &str) -> Option<Meta> {
    let title = t["name"].as_str().or(t["title"].as_str()).map(str::trim).filter(|s| !s.is_empty())?;
    let uri = amazon_url(t["url"].as_str()).or_else(|| amazon_url(t["@id"].as_str())).unwrap_or_else(|| page.to_string());
    let ident = asin_of(&uri).unwrap_or_else(|| format!("am-{}", title.bytes().take(16).map(|b| format!("{b:02x}")).collect::<String>()));
    let image = t["image"].as_str().map(str::trim).filter(|u| u.starts_with("https://")).map(|u| u.to_string()).or_else(|| artwork.map(|a| a.to_string()));
    Some(Meta {
        identifier: ident, title: title.to_string(), author: artists_of(t).unwrap_or_else(|| fallback_artist.to_string()),
        length_ms: iso_duration_ms(t["duration"].as_str().unwrap_or("")), uri, artwork: image,
        isrc: t["isrcCode"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(|s| s.to_string()),
    })
}

/// What a page gives. `want_track`: this ASIN is the one track wanted (a /tracks/ link or ?trackAsin=).
fn loaded_from_page(html: &str, page: &str, want_track: Option<&str>) -> Result<Loaded, String> {
    let items = json_ld(html);
    if items.is_empty() {
        return Err("amazonmusic: the page has no track data. Amazon may have refused this server (bot check) or the link is not a public Amazon Music page".to_string());
    }
    let artwork = page_artwork(html);
    let art = artwork.as_deref();
    let collection = items.iter().find(|i| has_type(i, &["MusicAlbum", "MusicGroup", "Playlist"]));
    let recording = items.iter().find(|i| has_type(i, &["MusicRecording"]));
    let coll_artist = collection.and_then(artists_of).unwrap_or_else(|| "Unknown".to_string());
    let coll_art = collection.and_then(|c| c["image"].as_str()).filter(|u| u.starts_with("https://")).map(|u| u.to_string()).or_else(|| artwork.clone());

    let coll_tracks = |c: &Value| -> Vec<Meta> {
        c["track"].as_array().into_iter().flatten().filter_map(|t| meta_of(t, &coll_artist, coll_art.as_deref(), page)).take(MAX_TRACKS).collect()
    };

    if let Some(want) = want_track {
        // a single track: a page of the track itself, or one entry of the album page
        if let Some(r) = recording {
            if let Some(m) = meta_of(r, "Unknown", art, page) { return Ok(Loaded::Track(meta_track(SRC, &m))); }
        }
        if let Some(c) = collection {
            if let Some(m) = coll_tracks(c).into_iter().find(|m| m.identifier == want || m.uri.contains(&format!("trackAsin={want}")) || m.uri.ends_with(&format!("/{want}"))) {
                return Ok(Loaded::Track(meta_track(SRC, &m)));
            }
        }
        return Err("amazonmusic: that track was not found on the page".to_string());
    }
    if let Some(c) = collection {
        let tracks: Vec<Value> = coll_tracks(c).iter().map(|m| meta_track(SRC, m)).collect();
        if !tracks.is_empty() {
            let name = c["name"].as_str().or(c["title"].as_str()).map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Amazon Music collection");
            return Ok(Loaded::Playlist { name: name.to_string(), tracks });
        }
    }
    if let Some(m) = recording.and_then(|r| meta_of(r, "Unknown", art, page)) { return Ok(Loaded::Track(meta_track(SRC, &m))); }
    Err("amazonmusic: the page has no tracks".to_string())
}

// ------------------------------------------------------------------ requests
fn user_agent() -> Option<&'static str> {
    static UA: OnceLock<Option<String>> = OnceLock::new();
    UA.get_or_init(|| std::env::var("AW_AMAZON_USER_AGENT").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty() && v.len() < 300 && !v.chars().any(|c| c.is_control()))).as_deref()
}

fn fetch(a: &ureq::Agent, url: &str) -> Result<String, String> {
    let mut last = String::new();
    for attempt in 0..2u64 {
        let mut req = a.get(url).set("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8").set("Accept-Language", "en-US,en;q=0.9");
        if let Some(ua) = user_agent() { req = req.set("User-Agent", ua); }
        match req.call() {
            Ok(r) => {
                // redirects must stay on Amazon
                if !is_amazon(r.get_url()) { return Err("amazonmusic: the page redirected away from Amazon".to_string()); }
                return r.into_string().map_err(|e| format!("amazonmusic: {e}"));
            }
            Err(ureq::Error::Status(404, _)) => return Err("amazonmusic: not found (or not available in this country)".to_string()),
            Err(ureq::Error::Status(c, _)) => {
                last = format!("amazonmusic: Amazon answered HTTP {c} (a bot check is likely when it is 405 / 503)");
                if !(c == 429 || c >= 500) { return Err(last); }
            }
            Err(ureq::Error::Transport(t)) => last = format!("amazonmusic: the request failed ({})", t.kind()),
        }
        if attempt == 0 { std::thread::sleep(std::time::Duration::from_millis(500)); }
    }
    Err(last)
}

fn page_url(r: &Ref, kind: &str) -> String {
    let seg = match kind { "track" => "tracks", "album" => "albums", "playlist" => "playlists", _ => "artists" };
    format!("https://{}/{seg}/{}", r.host, r.id)
}

impl Plugin for AmazonMusic {
    fn name(&self) -> &'static str { SRC }
    fn describes(&self) -> &'static str { "metadata only (tracks, albums, playlists, artists; no search), audio from SoundCloud/Audius" }
    fn source_name(&self) -> &'static str { SRC }
    fn handles(&self, id: &str) -> bool { is_amazon(id) || id.starts_with("amazonsearch:") || id.starts_with("amzsearch:") }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        if id.starts_with("amazonsearch:") || id.starts_with("amzsearch:") {
            return Err("amazonmusic: Amazon Music has no public search. Paste an Amazon Music link, or search another service (scsearch:, dzsearch:, amsearch:, ...)".to_string());
        }
        let r = parse_ref(id).ok_or("amazonmusic: unsupported link (tracks, albums, playlists and artists of music.amazon.*, or amazon.*/dp/<id>)")?;
        let a = sc::agent();
        // one track of an album page
        if let Some(t) = r.track.clone() {
            let page = page_url(&Ref { kind: "album", id: r.id.clone(), track: None, host: r.host.clone() }, "album");
            let target = if r.kind == "track" { page_url(&r, "track") } else { page };
            let html = fetch(&a, &target)?;
            return loaded_from_page(&html, &format!("{target}?trackAsin={t}"), Some(&t));
        }
        if r.kind == "dp" {
            // a retail link: it can be a song or an album, try the song page first
            let track_page = page_url(&r, "track");
            if let Ok(html) = fetch(&a, &track_page) {
                if let Ok(l) = loaded_from_page(&html, &track_page, Some(&r.id)) { return Ok(l); }
            }
            let album_page = page_url(&r, "album");
            return loaded_from_page(&fetch(&a, &album_page)?, &album_page, None);
        }
        let target = page_url(&r, r.kind);
        let html = fetch(&a, &target)?;
        loaded_from_page(&html, &target, if r.kind == "track" { Some(&r.id) } else { None })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;

    fn info_of(track: &Value) -> Value {
        let raw = STANDARD.decode(track["encoded"].as_str().unwrap()).unwrap();
        serde_json::from_slice(&raw).unwrap()
    }

    fn page(blocks: &[Value], head: &str) -> String {
        let scripts: String = blocks.iter().map(|b| format!("<script type=\"application/ld+json\">{b}</script>")).collect();
        format!("<html><head>{head}{scripts}</head><body></body></html>")
    }

    fn album() -> Value {
        json!({"@context": "https://schema.org", "@type": "MusicAlbum", "name": "Random Access Memories", "byArtist": {"@type": "MusicGroup", "name": "Daft Punk"},
               "image": "https://m.media-amazon.com/images/I/album.jpg",
               "track": [
                 {"@type": "MusicRecording", "name": "Get Lucky", "url": "https://music.amazon.com/albums/B00DHM1DF4?trackAsin=B00DHM1DS6", "duration": "PT6M9S", "byArtist": [{"name": "Daft Punk"}, {"name": "Pharrell Williams"}], "isrcCode": "USQX91300108"},
                 {"@type": "MusicRecording", "name": "Instant Crush", "url": "https://music.amazon.com/tracks/B00DHM1E2Q", "duration": "PT5M37S"}]})
    }

    #[test]
    fn only_amazon_hosts_are_handled() {
        let p = AmazonMusic;
        assert!(p.handles("https://music.amazon.com/tracks/B01DPROY60"));
        assert!(p.handles("https://music.amazon.co.uk/albums/B07SYHQPPD"));
        assert!(p.handles("https://www.amazon.de/dp/B01DPROY60"));
        assert!(p.handles("https://amazon.co.jp/dp/B01DPROY60"));
        assert!(p.handles("amazonsearch:daft punk"));
        assert!(!p.handles("https://music.amazon.com@evil.example/tracks/B01DPROY60"));
        assert!(!p.handles("https://music.amazon.evil-site.example/tracks/B01DPROY60"));
        assert!(!p.handles("https://notamazon.com/dp/B01DPROY60"));
        assert!(!p.handles("https://music.amazon./tracks/x"));
    }

    #[test]
    fn links_are_read() {
        let r = parse_ref("https://music.amazon.com/albums/B00DHM1DF4?trackAsin=B00DHM1DS6").unwrap();
        assert_eq!((r.kind, r.id.as_str(), r.track.as_deref(), r.host.as_str()), ("album", "B00DHM1DF4", Some("B00DHM1DS6"), "music.amazon.com"));
        let r = parse_ref("https://music.amazon.de/en-gb/tracks/B01DPROY60").unwrap();
        assert_eq!((r.kind, r.id.as_str(), r.host.as_str()), ("track", "B01DPROY60", "music.amazon.de"));
        let r = parse_ref("https://www.amazon.co.uk/dp/B01DPROY60").unwrap();
        assert_eq!((r.kind, r.host.as_str()), ("dp", "music.amazon.co.uk"));
        assert!(parse_ref("https://music.amazon.com/playlists/B07GLQ3DR7").map(|r| r.kind) == Some("playlist"));
        assert!(parse_ref("https://music.amazon.com/artists/B000QJNEMW/daft-punk").map(|r| r.kind) == Some("artist"));
        assert!(parse_ref("https://music.amazon.com/home").is_none());
        assert!(parse_ref("https://music.amazon.com/tracks/x").is_none(), "too short for an id");
    }

    #[test]
    fn iso_durations_are_read() {
        assert_eq!(iso_duration_ms("PT3M45S"), 225_000);
        assert_eq!(iso_duration_ms("PT1H2M3S"), 3_723_000);
        assert_eq!(iso_duration_ms("PT45S"), 45_000);
        assert_eq!(iso_duration_ms("PT3M45.5S"), 225_500);
        assert_eq!(iso_duration_ms("PT0S"), 0);
        assert_eq!(iso_duration_ms("garbage"), 0);
        assert_eq!(iso_duration_ms(""), 0);
    }

    #[test]
    fn an_album_page_gives_a_playlist() {
        let html = page(&[album()], "");
        let Ok(Loaded::Playlist { name, tracks }) = loaded_from_page(&html, "https://music.amazon.com/albums/B00DHM1DF4", None) else { panic!("expected playlist") };
        assert_eq!(name, "Random Access Memories");
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0]["info"]["title"], "Get Lucky");
        assert_eq!(tracks[0]["info"]["author"], "Daft Punk, Pharrell Williams");
        assert_eq!(tracks[0]["info"]["length"], 369_000);
        assert_eq!(tracks[0]["info"]["isrc"], "USQX91300108");
        assert_eq!(tracks[0]["info"]["identifier"], "B00DHM1DS6");
        assert_eq!(tracks[1]["info"]["author"], "Daft Punk", "a track without its own artist takes the album artist");
        assert_eq!(tracks[1]["info"]["artworkUrl"], "https://m.media-amazon.com/images/I/album.jpg");
        assert_eq!(tracks[0]["info"]["sourceName"], "amazonmusic");
        // metadata only: the hidden part asks for a match, not for a direct stream
        let info = info_of(&tracks[0]);
        assert!(info["aw"]["play"].as_str().unwrap().starts_with(super::super::resolve::PREFIX));
    }

    #[test]
    fn one_track_of_an_album_is_picked_by_asin() {
        let html = page(&[album()], "");
        let Ok(Loaded::Track(t)) = loaded_from_page(&html, "https://music.amazon.com/albums/B00DHM1DF4", Some("B00DHM1E2Q")) else { panic!("expected track") };
        assert_eq!(t["info"]["title"], "Instant Crush");
        let Ok(Loaded::Track(t)) = loaded_from_page(&html, "https://music.amazon.com/albums/B00DHM1DF4", Some("B00DHM1DS6")) else { panic!("expected track") };
        assert_eq!(t["info"]["title"], "Get Lucky");
        assert!(loaded_from_page(&html, "https://music.amazon.com/albums/B00DHM1DF4", Some("B000000000")).err().unwrap().contains("not found"));
    }

    #[test]
    fn a_track_page_gives_a_track_with_header_artwork() {
        let rec = json!({"@type": "MusicRecording", "name": "Get Lucky", "duration": "PT6M9S", "byArtist": {"name": "Daft Punk"}, "isrcCode": "USQX91300108",
                         "url": "https://music.amazon.com/tracks/B00DHM1DS6"});
        let html = page(&[rec], "<music-detail-header image-src=\"https://m.media-amazon.com/images/I/head.jpg\" headline=\"x\">");
        let Ok(Loaded::Track(t)) = loaded_from_page(&html, "https://music.amazon.com/tracks/B00DHM1DS6", Some("B00DHM1DS6")) else { panic!("expected track") };
        assert_eq!(t["info"]["artworkUrl"], "https://m.media-amazon.com/images/I/head.jpg");
        assert_eq!(t["info"]["uri"], "https://music.amazon.com/tracks/B00DHM1DS6");
        assert_eq!(t["info"]["length"], 369_000);
    }

    #[test]
    fn og_image_is_the_second_choice_and_entities_are_decoded() {
        let head = "<meta data-x=\"1\" property=\"og:image\" content=\"https://m.media-amazon.com/images/I/og.jpg?a=1&amp;b=2\" />";
        assert_eq!(page_artwork(head).as_deref(), Some("https://m.media-amazon.com/images/I/og.jpg?a=1&b=2"));
        assert_eq!(page_artwork("<html></html>"), None);
        assert_eq!(page_artwork("<x image-src=\"http://insecure/x.jpg\">"), None, "only https pictures");
    }

    #[test]
    fn json_ld_in_entities_arrays_and_graphs_is_found() {
        let escaped = "<script type=\"application/ld+json\">{&quot;@type&quot;:&quot;MusicRecording&quot;,&quot;name&quot;:&quot;A &amp; B&quot;}</script>";
        let items = json_ld(escaped);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "A & B");
        let arr = "<script type=\"application/ld+json\">[{\"@type\":\"MusicRecording\",\"name\":\"X\"},{\"@type\":\"Thing\"}]</script>";
        assert_eq!(json_ld(arr).len(), 2);
        let graph = "<script type=\"application/ld+json\">{\"@graph\":[{\"@type\":[\"MusicRecording\",\"Thing\"],\"name\":\"G\"}]}</script>";
        let g = json_ld(graph);
        assert_eq!(g.len(), 1);
        assert!(has_type(&g[0], &["MusicRecording"]));
        assert!(json_ld("<script type=\"application/ld+json\">not json</script>").is_empty());
        assert!(json_ld("<html></html>").is_empty());
    }

    #[test]
    fn pages_without_data_give_a_helpful_error() {
        let e = loaded_from_page("<html>robot check</html>", "https://music.amazon.com/tracks/B01DPROY60", None).err().unwrap();
        assert!(e.contains("bot check"), "{e}");
        let e = loaded_from_page(&page(&[json!({"@type": "Thing"})], ""), "https://music.amazon.com/albums/B00DHM1DF4", None).err().unwrap();
        assert!(e.contains("no tracks"), "{e}");
    }

    #[test]
    fn search_is_refused_with_a_hint() {
        let e = AmazonMusic.load("amazonsearch:daft punk").err().unwrap();
        assert!(e.contains("no public search"), "{e}");
    }
}
