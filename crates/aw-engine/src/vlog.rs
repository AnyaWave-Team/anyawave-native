//! Verbose-logging switches shared by every AnyaWave crate (engine, voice, server).
//! The tracing events themselves (`debug!` / `trace!`) are always compiled in and cost almost nothing while switched off;
//! these helpers only decide HOW MUCH extra detail is wanted and keep secrets out of the log.
//!
//!   AW_LOG_VERBOSE   0/off (default) | 1/on = very detailed | 2/max = everything, including every library
//!   AW_LOG_STATS_SECS  period of the stats lines (players, buffers, late ticks, source speed). Default 10 when verbose, else off. 0 = off
//!   AW_LOG_URLS      full = print complete URLs (tokens included!). Default: only scheme://host/path
//! The filter itself (which crate logs at which level) is built once at start-up by `aw-server`'s `logging::init`.
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// 0 = off, 1 = verbose, 2 = max
pub fn parse_level(v: &str) -> u8 {
    match v.trim().to_ascii_lowercase().as_str() {
        "" | "0" | "off" | "false" | "no" | "none" => 0,
        "2" | "max" | "all" | "full" | "trace" => 2,
        _ => 1,
    }
}

/// AW_LOG_VERBOSE as 0 / 1 / 2 (read once)
pub fn level() -> u8 {
    static L: OnceLock<u8> = OnceLock::new();
    *L.get_or_init(|| std::env::var("AW_LOG_VERBOSE").ok().map(|v| parse_level(&v)).unwrap_or(0))
}

pub fn verbose() -> bool { level() > 0 }

/// period of the periodic stats lines; None = switched off
pub fn stats_interval() -> Option<Duration> {
    static S: OnceLock<Option<Duration>> = OnceLock::new();
    *S.get_or_init(|| {
        let secs = std::env::var("AW_LOG_STATS_SECS").ok().and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(if verbose() { 10 } else { 0 });
        if secs == 0 { None } else { Some(Duration::from_secs(secs.min(3600))) }
    })
}

fn full_urls() -> bool {
    static F: OnceLock<bool> = OnceLock::new();
    *F.get_or_init(|| matches!(std::env::var("AW_LOG_URLS").ok().as_deref().map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("full") | Some("1") | Some("true") | Some("on") | Some("yes")))
}

/// A URL that is safe to print: no credentials, no query string (signed links keep their token there).
pub fn url(u: &str) -> String { if full_urls() { u.to_string() } else { redact_url(u) } }

pub fn redact_url(u: &str) -> String {
    if let Some(t) = u.strip_prefix("aw-resolve:") { return format!("aw-resolve:<{} chars>", t.len()); }
    let cut = u.find(|c| c == '?' || c == '#').unwrap_or(u.len());
    let (base, tail) = u.split_at(cut);
    // user:password@host -> host
    let mut base = base.to_string();
    if let Some(i) = base.find("://") {
        let rest = &base[i + 3..];
        let host_end = rest.find('/').unwrap_or(rest.len());
        if let Some(at) = rest[..host_end].rfind('@') {
            base = format!("{}{}", &base[..i + 3], &rest[at + 1..]);
        }
    }
    if base.chars().count() > 120 { base = format!("{}...", base.chars().take(117).collect::<String>()); }
    let live = if tail.contains("#aw-live") { "#aw-live" } else { "" };
    match tail.find('?') {
        Some(q) => {
            let query_end = tail[q..].find('#').map(|i| q + i).unwrap_or(tail.len());
            format!("{base}?<{} chars hidden>{live}", query_end - q - 1)
        }
        None => format!("{base}{live}"),
    }
}

/// Lets something happen at most once per `every` (single owner, no locking): for warnings that could repeat 50 times a second.
pub struct Throttle { last: Option<Instant> }
impl Throttle {
    pub const fn new() -> Self { Throttle { last: None } }
    pub fn ready(&mut self, every: Duration) -> bool {
        let now = Instant::now();
        match self.last {
            Some(t) if now.duration_since(t) < every => false,
            _ => { self.last = Some(now); true }
        }
    }
}
impl Default for Throttle { fn default() -> Self { Self::new() } }

/// "1.5 MB" / "320 KB" / "12 B"
pub fn bytes(n: u64) -> String {
    if n >= 10 << 20 { format!("{:.1} MB", n as f64 / (1u64 << 20) as f64) }
    else if n >= 10 << 10 { format!("{} KB", n >> 10) }
    else { format!("{n} B") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_values() {
        for v in ["", "0", "off", "False", " no "] { assert_eq!(parse_level(v), 0, "{v}"); }
        for v in ["1", "on", "true", "yes", "verbose"] { assert_eq!(parse_level(v), 1, "{v}"); }
        for v in ["2", "max", "ALL", "trace"] { assert_eq!(parse_level(v), 2, "{v}"); }
    }

    #[test]
    fn urls_never_show_query_strings_or_passwords() {
        assert_eq!(redact_url("https://cf-media.sndcdn.com/abc.mp3?Policy=SECRET&Signature=SECRET2&Key-Pair-Id=K"),
                   "https://cf-media.sndcdn.com/abc.mp3?<45 chars hidden>");
        assert_eq!(redact_url("https://user:pw@host.example/a/b.mp3"), "https://host.example/a/b.mp3");
        assert_eq!(redact_url("https://host/a/b.m3u8?x=1#aw-live"), "https://host/a/b.m3u8?<3 chars hidden>#aw-live");
        assert_eq!(redact_url("https://host/live#aw-live"), "https://host/live#aw-live");
        assert_eq!(redact_url("aw-resolve:eyJhbGciOi"), "aw-resolve:<10 chars>");
        assert_eq!(redact_url("/music/a.mp3"), "/music/a.mp3");
        let long = format!("https://h/{}", "x".repeat(300));
        assert!(redact_url(&long).chars().count() <= 120);
        assert!(!redact_url("https://h/p?token=abc").contains("abc"));
    }

    #[test]
    fn throttle_lets_the_first_through_then_waits() {
        let mut t = Throttle::new();
        assert!(t.ready(Duration::from_secs(60)));
        assert!(!t.ready(Duration::from_secs(60)));
        assert!(t.ready(Duration::ZERO));
    }

    #[test]
    fn byte_sizes() {
        assert_eq!(bytes(12), "12 B");
        assert_eq!(bytes(190_787), "186 KB");
        assert_eq!(bytes(5 << 20), "5120 KB");
        assert_eq!(bytes(40 << 20), "40.0 MB");
    }
}
