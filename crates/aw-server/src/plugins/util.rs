//! Helpers shared by the plugins: HTTP, URL parsing, scraping.
use aw_engine::sources::soundcloud::host_of;
use serde_json::{json, Value};
use std::io::Read;
use std::time::{Duration, Instant};

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

pub struct Meta {
    pub identifier: String,
    pub title: String,
    pub author: String,
    pub length_ms: u64,
    /// public link of the original item (what clients show)
    pub uri: String,
    pub artwork: Option<String>,
    pub isrc: Option<String>,
}

/// A Lavalink track whose audio will be matched on SoundCloud when it is played.
pub fn meta_track(src: &'static str, m: &Meta) -> Value { match_track(src, src, m, None) }

/// Same, with the service's own 30 s preview of this very track: what the uploads are compared with.
pub fn heard_track(src: &'static str, m: &Meta, preview: Option<&str>) -> Value { match_track(src, src, m, preview) }

/// Same, when the matching has to read the title in another way than `src` would (see `parse_pairs`).
pub fn match_track(src: &'static str, matched_as: &str, m: &Meta, preview: Option<&str>) -> Value {
    let mut play = super::resolve::play_url_with_preview(matched_as, &m.title, &m.author, m.length_ms, preview);
    if src == "youtube" { play = super::ytdirect::wrap(&m.identifier, play); }
    let info = json!({
        "identifier": m.identifier, "isSeekable": true, "author": m.author, "length": m.length_ms,
        "isStream": false, "position": 0, "title": m.title, "uri": m.uri,
        "artworkUrl": m.artwork, "isrc": m.isrc, "sourceName": src,
        "aw": {"src": src, "play": play, "via": "soundcloud"}
    });
    crate::make_track(info, json!({}))
}

/// URL without query string / fragment: safe to put in an error message (queries can carry keys and tokens)
pub fn short_url(u: &str) -> &str {
    u.split(['?', '#']).next().unwrap_or(u)
}

/// no new attempt once a request has already taken this long: someone is waiting, and a dead host stays dead
const RETRY_WINDOW: Duration = Duration::from_secs(4);

/// GET as text. Tries up to 3 times on network errors, HTTP 429 and 5xx (short pauses); other HTTP errors fail at once.
/// Error messages never contain the query string.
pub fn get(a: &ureq::Agent, url: &str, headers: &[(&str, &str)]) -> Result<String, String> {
    get_and(a, url, headers, aw_engine::sources::soundcloud::body_text)
}

/// For a service that a player waits for: asks once more when there is no answer after `late`, and gives up after `most`.
/// Now and then an answer never comes, while the same question is answered at once on another connection.
pub fn get_soon(url: &str, late: Duration, most: Duration) -> Result<String, String> {
    // a small host may itself be the slow one
    let (late, most) = if aw_engine::cpushare::small() { (late * 3, most * 3) } else { (late, most) };
    let (what, first) = (short_url(url).to_string(), std::sync::atomic::AtomicBool::new(true));
    let (url, first) = (url.to_string(), std::sync::Arc::new(first));
    super::far::first_of_two(late, most, move |tx| {
        // the second one on a connection of its own
        let a = if first.swap(false, std::sync::atomic::Ordering::Relaxed) { aw_engine::sources::soundcloud::agent_waiting(8) } else { aw_engine::sources::soundcloud::new_agent(8) };
        let _ = tx.send(get(&a, &url, &[]));
    }).map_err(|e| if e == "no answer" { format!("GET {what}: no answer") } else { e })
}

/// The start of a page, up to where `enough` finds what it needs (all of it when it does not).
pub fn get_start(a: &ureq::Agent, url: &str, headers: &[(&str, &str)], enough: impl Fn(&[u8]) -> bool) -> Result<String, String> {
    get_and(a, url, headers, |r| start_of(r.into_reader(), &enough))
}

/// What comes out of `r`, up to where `enough` is content with all that came so far.
pub fn start_of(mut r: impl Read, enough: &impl Fn(&[u8]) -> bool) -> Result<String, String> {
    let (mut b, mut part) = (Vec::with_capacity(64 << 10), [0u8; 16 << 10]);
    while b.len() < 10 << 20 {
        let n = r.read(&mut part).map_err(|e| e.to_string())?;
        b.extend_from_slice(&part[..n]);
        if n == 0 || enough(&b) { break; }
    }
    Ok(String::from_utf8_lossy(&b).into_owned())
}

pub fn get_and(a: &ureq::Agent, url: &str, headers: &[(&str, &str)], read: impl Fn(ureq::Response) -> Result<String, String>) -> Result<String, String> {
    let t0 = Instant::now();
    for attempt in 0..3u64 {
        let mut req = a.get(url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let err = match req.call() {
            Ok(r) => return read(r),
            Err(ureq::Error::Status(c, _)) => {
                let m = format!("GET {}: HTTP {c}", short_url(url));
                if !(c == 429 || c >= 500) { return Err(m); }
                m
            }
            Err(ureq::Error::Transport(t)) => format!("GET {}: {}", short_url(url), t.kind()),
        };
        if attempt == 2 || t0.elapsed() > RETRY_WINDOW { return Err(err); }
        std::thread::sleep(Duration::from_millis(300 * (attempt + 1)));
    }
    Err(format!("GET {}: no attempt was made", short_url(url)))
}

// ------------------------------------------------------------------ pages that bounce through consent / redirect pages
/// the only hosts a followed redirect may lead to, and the only hosts that ever see our cookies
fn google_host(h: &str) -> bool {
    h == "youtube.com" || h.ends_with(".youtube.com") || h == "google.com" || h.ends_with(".google.com")
}

/// host of a URL without user info tricks or port
fn host_only(u: &str) -> String {
    host_of(u).unwrap_or_default().split(':').next().unwrap_or("").to_string()
}

/// "https://host/path?x" -> "https://host"
fn origin_of(u: &str) -> String {
    let scheme = if u.starts_with("http://") { "http" } else { "https" };
    let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://")).unwrap_or(u);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    format!("{scheme}://{host}")
}

/// absolute URL for the value of a `Location` header
pub fn join_location(cur: &str, loc: &str) -> String {
    let loc = loc.trim();
    if loc.starts_with("http://") || loc.starts_with("https://") { return loc.to_string(); }
    if let Some(r) = loc.strip_prefix("//") { return format!("https://{r}"); }
    if loc.starts_with('/') { return format!("{}{}", origin_of(cur), loc); }
    let base = cur.split(['?', '#']).next().unwrap_or(cur);
    match base.rfind('/') {
        Some(i) if i > 8 => format!("{}{}", &base[..=i], loc),
        _ => format!("{}/{}", origin_of(cur), loc),
    }
}

/// "name=value; Path=/; Secure" -> (name, value)
fn parse_set_cookie(s: &str) -> Option<(String, String)> {
    let first = s.split(';').next()?;
    let (k, v) = first.split_once('=')?;
    let k = k.trim();
    if k.is_empty() { return None; }
    Some((k.to_string(), v.trim().to_string()))
}

/// "a=1; b=2" -> [(a,1),(b,2)]
fn jar_from_header(h: &str) -> Vec<(String, String)> {
    h.split(';').filter_map(|p| { let (k, v) = p.trim().split_once('=')?; Some((k.trim().to_string(), v.trim().to_string())) }).collect()
}

fn jar_set(jar: &mut Vec<(String, String)>, k: String, v: String) {
    if let Some(i) = jar.iter().position(|(n, _)| *n == k) { jar[i].1 = v; } else { jar.push((k, v)); }
}

fn jar_header(jar: &[(String, String)]) -> String {
    jar.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ")
}

/// GET for pages that may bounce through consent / redirect pages (YouTube). It follows redirects itself
/// (at most 8), keeps cookies between the hops, talks only to Google / YouTube hosts, and when it fails the error
/// says which hosts it passed ("via www.youtube.com > consent.youtube.com > ..."). `cookies` is "a=1; b=2";
/// `headers` must not contain Cookie.
pub fn get_follow(url: &str, cookies: &str, headers: &[(&str, &str)]) -> Result<String, String> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(20))
        .user_agent(UA)
        .build();
    let mut jar = jar_from_header(cookies);
    let mut cur = url.to_string();
    let mut trail: Vec<String> = vec![host_only(url)];
    for _ in 0..8 {
        let host = host_only(&cur);
        if !google_host(&host) { return Err(format!("redirected to an unexpected host ({host})")); }
        let mut req = agent.get(&cur);
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("cookie") { continue; }
            req = req.set(k, v);
        }
        if !jar.is_empty() { req = req.set("Cookie", &jar_header(&jar)); }
        let resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Status(c, _)) => return Err(format!("GET {}: HTTP {c}", short_url(&cur))),
            Err(ureq::Error::Transport(t)) => return Err(format!("GET {}: {}", short_url(&cur), t.kind())),
        };
        for raw in resp.all("set-cookie") {
            if let Some((k, v)) = parse_set_cookie(raw) {
                if v.is_empty() || v == "deleted" { jar.retain(|(n, _)| *n != k); } else { jar_set(&mut jar, k, v); }
            }
        }
        let status = resp.status();
        if (300..400).contains(&status) {
            let Some(loc) = resp.header("location") else {
                return Err(format!("GET {}: redirect without a Location", short_url(&cur)));
            };
            cur = join_location(&cur, loc);
            trail.push(host_only(&cur));
            continue;
        }
        if host == "consent.youtube.com" {
            return Err(format!("YouTube asked for cookie consent (via {}): this server's region or IP is not accepted", trail.join(" > ")));
        }
        return resp.into_string().map_err(|e| e.to_string());
    }
    Err(format!("redirected too many times (via {})", trail.join(" > ")))
}

pub fn get_json(a: &ureq::Agent, url: &str) -> Result<Value, String> {
    let t = get(a, url, &[])?;
    serde_json::from_str(&t).map_err(|e| format!("json: {e}"))
}

/// `get_soon`, for JSON
pub fn get_json_soon(url: &str, late: Duration, most: Duration) -> Result<Value, String> {
    serde_json::from_str(&get_soon(url, late, most)?).map_err(|e| format!("json: {e}"))
}

pub fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split('#').next()?.split_once('?')?.1;
    for kv in q.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if k == key { return Some(v.to_string()); }
        }
    }
    None
}

/// path part of a URL split on '/', without empty parts
pub fn path_segments(url: &str) -> Vec<String> {
    let s = url.trim();
    let s = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let path = match s.split_once('/') { Some((_, p)) => p, None => "" };
    let path = path.split(['?', '#']).next().unwrap_or("");
    path.split('/').filter(|x| !x.is_empty()).map(|x| x.to_string()).collect()
}

/// "3:45" / "1:02:03" -> ms (0 when it is not a clock)
pub fn clock_ms(s: &str) -> u64 {
    let mut total = 0u64;
    for p in s.trim().split(':') {
        match p.trim().parse::<u64>() {
            Ok(n) => total = total * 60 + n,
            Err(_) => return 0,
        }
    }
    total * 1000
}

/// the first JSON value that follows `marker` in `html` (e.g. "ytInitialData = ")
pub fn json_after(html: &str, marker: &str) -> Option<Value> {
    let i = html.find(marker)?;
    let rest = html.get(i + marker.len()..)?.trim_start();
    serde_json::Deserializer::from_str(rest).into_iter::<Value>().next()?.ok()
}

/// every value stored under `key`, anywhere in `v` (depth-first), up to `limit`
pub fn collect_key(v: &Value, key: &str, out: &mut Vec<Value>, limit: usize) {
    if out.len() >= limit { return; }
    match v {
        Value::Object(m) => {
            for (k, c) in m {
                if k == key {
                    if out.len() < limit { out.push(c.clone()); }
                } else {
                    collect_key(c, key, out, limit);
                }
                if out.len() >= limit { return; }
            }
        }
        Value::Array(a) => {
            for c in a {
                collect_key(c, key, out, limit);
                if out.len() >= limit { return; }
            }
        }
        _ => {}
    }
}

/// YouTube-style text object: {"simpleText": ".."} or {"runs": [{"text": ".."}]}
pub fn text_of(v: &Value) -> String {
    if let Some(s) = v["simpleText"].as_str() { return s.to_string(); }
    if let Some(r) = v["runs"].as_array() {
        return r.iter().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join("");
    }
    v.as_str().unwrap_or("").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_start_of_a_page_is_read() {
        let page = [vec![b'a'; 100_000], b"HERE".to_vec(), vec![b'b'; 900_000]].concat();
        let got = start_of(&page[..], &|b: &[u8]| b.windows(4).any(|w| w == b"HERE")).unwrap();
        assert!(got.contains("HERE") && got.len() < 150_000, "{}", got.len());
        assert_eq!(start_of(&page[..], &|_: &[u8]| false).unwrap().len(), page.len());
        assert_eq!(start_of(&b""[..], &|_: &[u8]| false).unwrap(), "");
    }

    #[test]
    fn redirect_locations_are_made_absolute() {
        let cur = "https://www.youtube.com/results?search_query=x";
        assert_eq!(join_location(cur, "https://consent.youtube.com/m?continue=1"), "https://consent.youtube.com/m?continue=1");
        assert_eq!(join_location(cur, "//consent.youtube.com/m"), "https://consent.youtube.com/m");
        assert_eq!(join_location(cur, "/watch?v=abc"), "https://www.youtube.com/watch?v=abc");
        assert_eq!(join_location("https://www.youtube.com/a/b?x=1", "c"), "https://www.youtube.com/a/c");
        assert_eq!(join_location("https://www.youtube.com", "c"), "https://www.youtube.com/c");
    }

    #[test]
    fn only_google_hosts_may_be_followed() {
        assert!(google_host("www.youtube.com"));
        assert!(google_host("consent.youtube.com"));
        assert!(google_host("accounts.google.com"));
        assert!(!google_host("evil.example"));
        assert!(!google_host("notyoutube.com"));
        assert_eq!(host_only("https://www.youtube.com:443/x"), "www.youtube.com");
    }

    #[test]
    fn cookies_are_parsed_and_updated() {
        assert_eq!(parse_set_cookie("SOCS=abc; Path=/; Secure"), Some(("SOCS".to_string(), "abc".to_string())));
        assert_eq!(parse_set_cookie("; x"), None);
        let mut jar = jar_from_header("CONSENT=YES+1; SOCS=CAI");
        jar_set(&mut jar, "SOCS".to_string(), "new".to_string());
        jar_set(&mut jar, "VISITOR".to_string(), "v".to_string());
        assert_eq!(jar_header(&jar), "CONSENT=YES+1; SOCS=new; VISITOR=v");
    }

    #[test]
    fn short_url_drops_the_query() {
        assert_eq!(short_url("https://x.example/a/b?key=SECRET&q=1#frag"), "https://x.example/a/b");
        assert_eq!(short_url("https://x.example/a"), "https://x.example/a");
    }
}
