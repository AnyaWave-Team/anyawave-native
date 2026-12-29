//! Bandcamp: audio stream + metadata. Tracks are played FROM Bandcamp (its free 128 kbps MP3 stream).
//! Links: track and album pages of `<artist>.bandcamp.com`. The page carries a `data-tralbum` JSON block with the
//! title, artist, length and the stream URLs. Search: `bcsearch:` (also `bandcampsearch:`), through the JSON
//! search API that the Bandcamp site itself uses (the old HTML search page is behind a browser check now).
//! Stream URLs expire, so a track only stores its page link in a hidden `aw-bandcamp:` token; the real MP3 URL is
//! read from the page at the moment the track is played (`resolve_play`, called by the engine hook in mod.rs).
//! Tracks that have no free stream (pre-order, purchase only) are skipped.
//! Search results do not carry a length, so the first results are looked up in parallel (their pages are read).
//! AW_BANDCAMP_SEARCH_LENGTHS=off turns that off (faster search, but the length shows as 0:00).
//! Limits: only `*.bandcamp.com` pages (artists with their own domain are not supported), and Bandcamp can answer
//! with a browser-check page ("Client Challenge") to servers it does not like: the error then says so.
use super::util::{get, get_start, path_segments, short_url};
use super::{Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use base64::{engine::general_purpose::STANDARD_NO_PAD as B64, Engine};
use serde_json::{json, Value};
use std::{sync::OnceLock, time::Duration};

pub struct Bandcamp;

const SRC: &str = "bandcamp";
/// hidden play URL of a Bandcamp track: aw-bandcamp:<base64 json {"u": page url, "t": track id, "i": index}>
pub const PREFIX: &str = "aw-bandcamp:";
const SEARCH_API: &str = "https://bandcamp.com/api/bcsearch_public_api/1/autocomplete_elastic";
const SEARCH_PREFIXES: [&str; 2] = ["bcsearch:", "bandcampsearch:"];
const PAGE_HEADERS: [(&str, &str); 2] = [("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"), ("Accept-Language", "en-US,en;q=0.9")];
const CHALLENGE: &str = "<title>Client Challenge</title>";
/// how many search results get their length looked up
const ENRICH_MAX: usize = 8;

fn host_without_port(id: &str) -> String {
    sc::host_of(id).unwrap_or_default().split(':').next().unwrap_or("").to_string()
}

fn is_bandcamp(id: &str) -> bool {
    let h = host_without_port(id);
    h == "bandcamp.com" || h.ends_with(".bandcamp.com")
}

fn search_query(id: &str) -> Option<&str> {
    SEARCH_PREFIXES.iter().find_map(|p| id.strip_prefix(p))
}

fn lengths_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("AW_BANDCAMP_SEARCH_LENGTHS") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "none" | "0" | "false" | "no"),
        Err(_) => true,
    })
}

/// "https://a.bandcamp.com/track/x?from=y" -> "https://a.bandcamp.com/track/x"
fn clean_url(u: &str) -> String {
    let u = u.trim();
    let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")).unwrap_or(u);
    format!("https://{}", short_url(rest).trim_end_matches('/'))
}

/// a page we are willing to open: https://<name>.bandcamp.com/track/<slug> or /album/<slug>
fn page_url_ok(u: &str) -> bool {
    if !is_bandcamp(u) { return false; }
    let segs = path_segments(u);
    segs.len() == 2 && matches!(segs[0].as_str(), "track" | "album")
        && segs[1].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '%' | '~'))
}

fn is_album_url(u: &str) -> bool { path_segments(u).first().map(|s| s == "album").unwrap_or(false) }

/// "https://a.bandcamp.com/track/x" -> "https://a.bandcamp.com"
fn origin_of(u: &str) -> String {
    let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")).unwrap_or(u);
    format!("https://{}", rest.split('/').next().unwrap_or(""))
}

// ------------------------------------------------------------------ page parsing
/// &quot; &amp; &lt; &gt; &#39; &apos; and numeric references (&#233; &#xE9;)
fn html_unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let end = tail.find(';').filter(|e| *e <= 10);
        let decoded = end.and_then(|e| {
            let name = &tail[1..e];
            let ch = match name {
                "quot" => Some('"'),
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "apos" => Some('\''),
                _ => name.strip_prefix('#').and_then(|n| {
                    let code = match n.strip_prefix('x').or_else(|| n.strip_prefix('X')) {
                        Some(h) => u32::from_str_radix(h, 16).ok(),
                        None => n.parse::<u32>().ok(),
                    };
                    code.and_then(char::from_u32)
                }),
            };
            ch.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => { out.push(c); rest = &tail[e + 1..]; }
            None => { out.push('&'); rest = &tail[1..]; }
        }
    }
    out.push_str(rest);
    out
}

/// The `data-tralbum="{...}"` JSON block of a track / album page (the value may be quoted with " or ').
fn tralbum_of(html: &str) -> Option<Value> {
    let i = html.find("data-tralbum=")?;
    let after = html.get(i + "data-tralbum=".len()..)?;
    let q = after.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let body = after.get(1..)?;
    let end = body.find(q)?;
    serde_json::from_str(&html_unescape(&body[..end])).ok()
}

/// is all of that block here? It ends in the first quarter of the page.
fn has_tralbum(page: &[u8]) -> bool {
    const MARK: &[u8] = b"data-tralbum=";
    let Some(i) = page.windows(MARK.len()).position(|w| w == MARK) else { return false };
    let block = &page[i + MARK.len()..];
    block.first().is_some_and(|q| block[1..].contains(q))
}

fn fetch_page(a: &ureq::Agent, url: &str) -> Result<String, String> {
    let html = get_start(a, url, &PAGE_HEADERS, has_tralbum).map_err(|e| format!("bandcamp: {e}"))?;
    if html.contains(CHALLENGE) {
        return Err("bandcamp: Bandcamp answered with a browser check (Client Challenge) instead of the page. This server's IP or connection is not accepted right now".to_string());
    }
    Ok(html)
}

/// the free MP3 stream URL of a trackinfo entry (128 kbps is what Bandcamp offers for streaming)
fn stream_of(item: &Value) -> Option<String> {
    let f = item.get("file")?.as_object()?;
    let url = f.get("mp3-128").and_then(|v| v.as_str())
        .or_else(|| f.iter().find(|(k, _)| k.starts_with("mp3-")).and_then(|(_, v)| v.as_str()))?;
    if url.is_empty() { return None; }
    Some(if let Some(r) = url.strip_prefix("//") { format!("https://{r}") } else { url.to_string() })
}

fn id_of(item: &Value) -> Option<String> {
    ["track_id", "id"].iter().find_map(|k| item[*k].as_u64().map(|n| n.to_string()).or_else(|| item[*k].as_str().map(|s| s.to_string())))
}

fn secs_to_ms(v: &Value) -> u64 {
    v.as_f64().filter(|x| *x > 0.0 && x.is_finite()).map(|x| (x * 1000.0).round() as u64).unwrap_or(0)
}

fn nonblank(s: Option<&str>) -> Option<&str> { s.map(|x| x.trim()).filter(|x| !x.is_empty()) }

fn artwork_of(t: &Value) -> Option<String> {
    let id = t["art_id"].as_u64().or_else(|| t["current"]["art_id"].as_u64())?;
    Some(format!("https://f4.bcbits.com/img/a{id}_10.jpg"))
}

fn play_token(page: &str, track_id: &str, index: usize) -> String {
    format!("{PREFIX}{}", B64.encode(json!({"u": page, "t": track_id, "i": index}).to_string()))
}

/// Lavalink track for trackinfo entry number `index` of a page. None when there is no free stream or no title.
fn build_track(tralbum: &Value, item: &Value, index: usize, page: &str, own_page: bool) -> Option<Value> {
    stream_of(item)?;
    let title = nonblank(item["title"].as_str())?;
    let author = nonblank(item["artist"].as_str()).or(nonblank(tralbum["artist"].as_str()))
        .or(nonblank(tralbum["current"]["artist"].as_str())).unwrap_or("Unknown");
    let tid = id_of(item).unwrap_or_default();
    // a track inside an album page has its own page (title_link = "/track/slug")
    let uri = match nonblank(item["title_link"].as_str()) {
        Some(l) if l.starts_with('/') && !own_page => format!("{}{}", origin_of(page), l),
        _ => page.to_string(),
    };
    let ident = if tid.is_empty() { uri.clone() } else { tid.clone() };
    let play = play_token(page, &tid, index);
    let info = json!({
        "identifier": ident, "isSeekable": true, "author": author, "length": secs_to_ms(&item["duration"]),
        "isStream": false, "position": 0, "title": title, "uri": uri,
        "artworkUrl": artwork_of(tralbum), "isrc": nonblank(tralbum["current"]["isrc"].as_str()), "sourceName": SRC,
        "aw": {"src": SRC, "play": play, "via": "bandcamp"}
    });
    Some(crate::make_track(info, json!({})))
}

/// Everything a track / album page gives, without any network (the page text is passed in).
fn loaded_from_page(html: &str, page: &str) -> Result<Loaded, String> {
    let t = tralbum_of(html).ok_or("bandcamp: no track data on the page (not a track or album page?)")?;
    let items = t["trackinfo"].as_array().filter(|a| !a.is_empty()).ok_or("bandcamp: the page has no tracks")?;
    if is_album_url(page) {
        let tracks: Vec<Value> = items.iter().enumerate().filter_map(|(i, it)| build_track(&t, it, i, page, false)).collect();
        if tracks.is_empty() { return Err("bandcamp: this album has no free streams (purchase only or not released yet)".to_string()); }
        let name = nonblank(t["current"]["title"].as_str()).unwrap_or("Bandcamp album").to_string();
        return Ok(Loaded::Playlist { name, tracks });
    }
    build_track(&t, &items[0], 0, page, true).map(Loaded::Track)
        .ok_or_else(|| "bandcamp: this track has no free stream (pre-order or purchase only)".to_string())
}

// ------------------------------------------------------------------ play time
/// Engine hook: Some(..) when `u` is one of our tokens, None for every other URL. Blocking (network).
pub fn resolve_play(u: &str) -> Option<Result<String, String>> {
    let token = u.strip_prefix(PREFIX)?;
    Some(resolve_token(token))
}

fn resolve_token(token: &str) -> Result<String, String> {
    let bytes = B64.decode(token).map_err(|e| format!("bandcamp: bad play token: {e}"))?;
    let j: Value = serde_json::from_slice(&bytes).map_err(|e| format!("bandcamp: bad play token: {e}"))?;
    let page = j["u"].as_str().unwrap_or("");
    // tokens live inside `encoded` tracks that a client could forge: only real Bandcamp pages are opened
    if !page_url_ok(page) { return Err("bandcamp: the play token does not point to a Bandcamp page".to_string()); }
    let html = fetch_page(&sc::agent(), page)?;
    let t = tralbum_of(&html).ok_or("bandcamp: no track data on the page (the track may have been removed)")?;
    let items = t["trackinfo"].as_array().ok_or("bandcamp: the page has no tracks")?;
    let want = j["t"].as_str().unwrap_or("");
    let found = items.iter().find(|it| !want.is_empty() && id_of(it).as_deref() == Some(want))
        .or_else(|| if items.len() == 1 { items.first() } else { items.get(j["i"].as_u64().unwrap_or(0) as usize) })
        .ok_or("bandcamp: the track is no longer on the page")?;
    stream_of(found).ok_or_else(|| "bandcamp: the track has no free stream any more".to_string())
}

// ------------------------------------------------------------------ search
fn post_json(a: &ureq::Agent, url: &str, body: &str) -> Result<String, String> {
    let mut last = String::new();
    for attempt in 0..2u64 {
        match a.post(url).set("Content-Type", "application/json").set("Accept", "application/json").send_string(body) {
            Ok(r) => return r.into_string().map_err(|e| e.to_string()),
            Err(ureq::Error::Status(c, _)) => {
                last = format!("POST {}: HTTP {c}", short_url(url));
                if !(c == 429 || c >= 500) { return Err(last); }
            }
            Err(ureq::Error::Transport(t)) => last = format!("POST {}: {}", short_url(url), t.kind()),
        }
        if attempt == 0 { std::thread::sleep(Duration::from_millis(400)); }
    }
    Err(last)
}

/// (length ms, has a free stream) read from a track page; None when the page could not be read
fn page_facts(a: &ureq::Agent, page: &str) -> Option<(u64, bool)> {
    let html = get(a, page, &PAGE_HEADERS).ok()?;
    let t = tralbum_of(&html)?;
    let first = t["trackinfo"].as_array()?.first()?.clone();
    Some((secs_to_ms(&first["duration"]), stream_of(&first).is_some()))
}

struct Hit {
    id: String,
    title: String,
    author: String,
    page: String,
    art: Option<String>,
}

fn hits_of(v: &Value) -> Vec<Hit> {
    let mut out = Vec::new();
    for r in v["auto"]["results"].as_array().into_iter().flatten() {
        if let Some(t) = r["type"].as_str() { if t != "t" { continue; } }
        let (Some(name), Some(path)) = (nonblank(r["name"].as_str()), r["item_url_path"].as_str()) else { continue };
        let page = clean_url(path);
        if !page_url_ok(&page) { continue; }
        let art = r["art_id"].as_u64().map(|n| format!("https://f4.bcbits.com/img/a{n}_10.jpg"))
            .or_else(|| nonblank(r["img"].as_str()).filter(|u| u.starts_with("https://")).map(|s| s.to_string()));
        out.push(Hit {
            id: r["id"].as_u64().map(|n| n.to_string()).or_else(|| r["id"].as_str().map(|s| s.to_string())).unwrap_or_default(),
            title: name.to_string(),
            author: nonblank(r["band_name"].as_str()).unwrap_or("Unknown").to_string(),
            page, art,
        });
    }
    out
}

fn hit_track(h: &Hit, length_ms: u64) -> Value {
    let info = json!({
        "identifier": if h.id.is_empty() { h.page.clone() } else { h.id.clone() }, "isSeekable": true,
        "author": h.author, "length": length_ms, "isStream": false, "position": 0, "title": h.title, "uri": h.page,
        "artworkUrl": h.art, "isrc": null, "sourceName": SRC,
        "aw": {"src": SRC, "play": play_token(&h.page, &h.id, 0), "via": "bandcamp"}
    });
    crate::make_track(info, json!({}))
}

fn search(a: &ureq::Agent, q: &str) -> Result<Loaded, String> {
    if q.is_empty() { return Ok(Loaded::Empty); }
    let q: String = q.chars().take(200).collect();
    let body = json!({"search_text": q, "search_filter": "t", "full_page": true, "fan_id": null}).to_string();
    let text = post_json(a, SEARCH_API, &body).map_err(|e| format!("bandcamp: {e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("bandcamp: search answer is not JSON ({e})"))?;
    let mut hits = hits_of(&v);
    hits.truncate(15);
    // lengths (and "has a free stream") for the first results, read in parallel
    let facts: Vec<Option<(u64, bool)>> = if lengths_enabled() {
        std::thread::scope(|s| {
            let jobs: Vec<_> = hits.iter().enumerate()
                .map(|(i, h)| if i < ENRICH_MAX { Some(s.spawn(move || page_facts(&sc::agent(), &h.page))) } else { None })
                .collect();
            jobs.into_iter().map(|j| j.and_then(|j| j.join().ok().flatten())).collect()
        })
    } else {
        vec![None; hits.len()]
    };
    let mut out = Vec::new();
    for (h, f) in hits.iter().zip(facts) {
        match f {
            Some((_, false)) => continue,          // page read fine, but no free stream: it could not play
            Some((len, true)) => out.push(hit_track(h, len)),
            None => out.push(hit_track(h, 0)),     // not looked up / page not readable: keep it, length unknown
        }
    }
    Ok(Loaded::Search(out))
}

impl Plugin for Bandcamp {
    fn name(&self) -> &'static str { SRC }
    fn describes(&self) -> &'static str { "audio stream + metadata (track and album pages, bcsearch:), plays the free MP3 stream from Bandcamp" }
    fn source_name(&self) -> &'static str { SRC }
    fn handles(&self, id: &str) -> bool { search_query(id).is_some() || is_bandcamp(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        let a = sc::new_agent(20);   // it also posts
        if let Some(q) = search_query(id) { return search(&a, q.trim()); }
        let page = clean_url(id);
        if !page_url_ok(&page) { return Err("bandcamp: unsupported link (track and album pages of <artist>.bandcamp.com only)".to_string()); }
        loaded_from_page(&fetch_page(&a, &page)?, &page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info_of(track: &Value) -> Value {
        let raw = track["encoded"].as_str().unwrap();
        crate::codec::decode(raw).unwrap()
    }

    /// a page like Bandcamp's: the JSON sits in an HTML attribute, quotes are written as &quot;
    fn page_with(json: &Value) -> String {
        let attr = json.to_string().replace('&', "&amp;").replace('"', "&quot;");
        format!("<html><head><title>x</title></head><body><script data-tralbum=\"{attr}\" src=\"x.js\"></script></body></html>")
    }

    fn track_page() -> Value {
        json!({"artist": "Carpenter Brut", "art_id": 3454876214u64, "current": {"title": "Maniac", "type": "track"},
               "trackinfo": [{"track_id": 1234, "title": "Maniac (feat. Yann Ligner)", "duration": 245.5, "title_link": "/track/maniac",
                              "file": {"mp3-128": "https://t4.bcbits.com/stream/abc/mp3-128/1234?p=0&ts=1&t=tok&token=1_2"}}]})
    }

    fn album_page() -> Value {
        json!({"artist": "Carpenter Brut", "art_id": 11u64, "current": {"title": "Trilogy"},
               "trackinfo": [
                 {"track_id": 1, "title": "Roller Mobster", "duration": 180.0, "title_link": "/track/roller-mobster", "file": {"mp3-128": "//t4.bcbits.com/stream/a/1"}},
                 {"track_id": 2, "title": "Locked One", "duration": 0.0, "title_link": "/track/locked", "file": null},
                 {"track_id": 3, "title": "Turbo Killer", "duration": 200.0, "title_link": "/track/turbo-killer", "artist": "Guest", "file": {"mp3-128": "https://t4.bcbits.com/stream/a/3"}}]})
    }

    #[test]
    fn only_bandcamp_hosts_are_handled() {
        let p = Bandcamp;
        assert!(p.handles("https://carpenterbrut.bandcamp.com/track/maniac"));
        assert!(p.handles("carpenterbrut.bandcamp.com/album/trilogy"));
        assert!(p.handles("https://bandcamp.com/"));
        assert!(p.handles("bcsearch:carpenter brut"));
        assert!(p.handles("bandcampsearch:carpenter brut"));
        assert!(!p.handles("https://evilbandcamp.com/track/x"));
        assert!(!p.handles("https://x.bandcamp.com@evil.example/track/x"));
        assert!(!p.handles("https://example.com/x.bandcamp.com"));
    }

    #[test]
    fn page_links_are_checked() {
        assert!(page_url_ok("https://a.bandcamp.com/track/maniac-feat-yann"));
        assert!(page_url_ok("https://a.bandcamp.com/album/trilogy"));
        assert!(!page_url_ok("https://a.bandcamp.com/"));
        assert!(!page_url_ok("https://a.bandcamp.com/music"));
        assert!(!page_url_ok("https://a.bandcamp.com/track/x/../../etc"));
        assert!(!page_url_ok("https://evil.example/track/x"));
        assert_eq!(clean_url("http://a.bandcamp.com/track/x?from=search#t"), "https://a.bandcamp.com/track/x");
    }

    #[test]
    fn html_entities_are_decoded() {
        assert_eq!(html_unescape("a &quot;b&quot; &amp; c &#39;d&#39; &lt;e&gt; &#233; &#xE9; &unknown; &"), "a \"b\" & c 'd' <e> é é &unknown; &");
        assert_eq!(html_unescape("no entities"), "no entities");
    }

    #[test]
    fn a_page_is_read_up_to_the_end_of_its_block() {
        let whole = page_with(&track_page());
        let end = whole.find("\" src=").unwrap();
        assert!(!has_tralbum(&whole.as_bytes()[..end]) && has_tralbum(&whole.as_bytes()[..=end]));
        assert!(tralbum_of(&whole[..=end]).is_some() && tralbum_of(&whole[..end]).is_none());
        assert!(!has_tralbum(b"<html>") && !has_tralbum(b"data-tralbum="));
    }

    #[test]
    fn the_tralbum_block_is_found_in_either_quote_style() {
        let html = page_with(&track_page());
        assert_eq!(tralbum_of(&html).unwrap()["artist"], "Carpenter Brut");
        let single = "<div data-tralbum='{\"artist\":\"A\",\"trackinfo\":[]}'></div>";
        assert_eq!(tralbum_of(single).unwrap()["artist"], "A");
        assert!(tralbum_of("<html>nothing</html>").is_none());
        assert!(tralbum_of("<div data-tralbum=\"{broken\"></div>").is_none());
    }

    #[test]
    fn a_track_page_gives_a_track_that_plays_from_bandcamp() {
        let page = "https://carpenterbrut.bandcamp.com/track/maniac";
        let Ok(Loaded::Track(t)) = loaded_from_page(&page_with(&track_page()), page) else { panic!("expected a track") };
        assert_eq!(t["info"]["title"], "Maniac (feat. Yann Ligner)");
        assert_eq!(t["info"]["author"], "Carpenter Brut");
        assert_eq!(t["info"]["length"], 245_500);
        assert_eq!(t["info"]["uri"], page);
        assert_eq!(t["info"]["identifier"], "1234");
        assert_eq!(t["info"]["artworkUrl"], "https://f4.bcbits.com/img/a3454876214_10.jpg");
        assert_eq!(t["info"]["sourceName"], "bandcamp");
        assert!(t["info"].get("aw").is_none());
        let info = info_of(&t);
        let play = info["aw"]["play"].as_str().unwrap();
        assert!(play.starts_with(PREFIX));
        assert!(!play.contains("bcbits"), "the expiring stream URL must not be stored in the track");
        assert_eq!(info["aw"]["via"], "bandcamp");
    }

    #[test]
    fn an_album_page_gives_a_playlist_without_the_locked_tracks() {
        let page = "https://carpenterbrut.bandcamp.com/album/trilogy";
        let Ok(Loaded::Playlist { name, tracks }) = loaded_from_page(&page_with(&album_page()), page) else { panic!("expected a playlist") };
        assert_eq!(name, "Trilogy");
        assert_eq!(tracks.len(), 2, "the track without a stream is skipped");
        assert_eq!(tracks[0]["info"]["uri"], "https://carpenterbrut.bandcamp.com/track/roller-mobster");
        assert_eq!(tracks[0]["info"]["author"], "Carpenter Brut");
        assert_eq!(tracks[1]["info"]["author"], "Guest", "a track can have its own artist");
        assert_eq!(tracks[1]["info"]["length"], 200_000);
    }

    #[test]
    fn pages_without_streams_give_clear_errors() {
        let mut locked = track_page();
        locked["trackinfo"][0]["file"] = Value::Null;
        let e = loaded_from_page(&page_with(&locked), "https://a.bandcamp.com/track/x").err().unwrap();
        assert!(e.contains("no free stream"), "{e}");
        let e = loaded_from_page("<html></html>", "https://a.bandcamp.com/track/x").err().unwrap();
        assert!(e.contains("no track data"), "{e}");
        let mut none = track_page();
        none["trackinfo"] = json!([]);
        assert!(loaded_from_page(&page_with(&none), "https://a.bandcamp.com/track/x").is_err());
    }

    #[test]
    fn the_stream_url_is_read_from_the_file_block() {
        assert_eq!(stream_of(&json!({"file": {"mp3-128": "//t4.bcbits.com/s/1"}})).as_deref(), Some("https://t4.bcbits.com/s/1"));
        assert_eq!(stream_of(&json!({"file": {"mp3-v0": "https://x/y", "mp3-128": "https://x/128"}})).as_deref(), Some("https://x/128"));
        assert_eq!(stream_of(&json!({"file": {"mp3-v0": "https://x/y"}})).as_deref(), Some("https://x/y"));
        assert_eq!(stream_of(&json!({"file": null})), None);
        assert_eq!(stream_of(&json!({"file": {"mp3-128": ""}})), None);
        assert_eq!(stream_of(&json!({})), None);
    }

    #[test]
    fn play_tokens_only_lead_to_bandcamp_pages() {
        let ok = play_token("https://a.bandcamp.com/track/x", "1", 0);
        assert!(resolve_play(&ok).is_some());
        assert!(resolve_play("https://example.com/a.mp3").is_none(), "other URLs are not ours");
        let evil = play_token("https://evil.example/track/x", "1", 0);
        let e = resolve_play(&evil).unwrap().unwrap_err();
        assert!(e.contains("does not point to a Bandcamp page"), "{e}");
        let e = resolve_play(&format!("{PREFIX}!!!")).unwrap().unwrap_err();
        assert!(e.contains("bad play token"), "{e}");
    }

    #[test]
    fn search_hits_are_read_and_filtered() {
        let v = json!({"auto": {"results": [
            {"type": "t", "id": 77, "name": "Maniac", "band_name": "Carpenter Brut", "item_url_path": "https://carpenterbrut.bandcamp.com/track/maniac?from=x", "art_id": 5},
            {"type": "a", "id": 1, "name": "An album", "band_name": "X", "item_url_path": "https://x.bandcamp.com/album/a"},
            {"type": "t", "id": 2, "name": "Own domain", "band_name": "Y", "item_url_path": "https://music.example.org/track/y"},
            {"type": "t", "id": 3, "name": " ", "band_name": "Z", "item_url_path": "https://z.bandcamp.com/track/z"}]}});
        let hits = hits_of(&v);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "77");
        assert_eq!(hits[0].page, "https://carpenterbrut.bandcamp.com/track/maniac");
        assert_eq!(hits[0].art.as_deref(), Some("https://f4.bcbits.com/img/a5_10.jpg"));
        let t = hit_track(&hits[0], 123_000);
        assert_eq!(t["info"]["length"], 123_000);
        assert_eq!(t["info"]["author"], "Carpenter Brut");
        assert!(hits_of(&json!({})).is_empty());
    }

    #[test]
    fn empty_search_is_empty() {
        assert!(matches!(search(&sc::agent(), ""), Ok(Loaded::Empty)));
    }
}
