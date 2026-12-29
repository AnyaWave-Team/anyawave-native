//! Links to /hifi/stream for players that can only open a URL (a browser, VLC). The password stays out of them.
//!
//! A program that knows the password asks `GET /hifi/link?url=...` with it in the Authorization header. The link that
//! comes back carries a signature instead: it plays this one song with these settings, and can be opened until it runs
//! out. The key of the signatures is made when the server starts, so a restart ends every link.
//!
//! The old way, the password itself as `?key=`, ends up in proxy logs and browser histories. It is off;
//! AW_HIFI_URL_KEY=on brings it back for a client that cannot be changed.
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::{BTreeMap, HashMap};

type Query = HashMap<String, String>;

pub const DEFAULT_SECS: u64 = 3600;
const MAX_SECS: u64 = 86_400;
/// what a link can carry; anything else in the request is left out
const FIELDS: [&str; 5] = ["url", "tier", "format", "t", "filters"];

pub struct Links { key: [u8; 32] }

impl Links {
    pub fn new() -> Self {
        let mut key = [0u8; 32];
        getrandom::getrandom(&mut key).expect("OS random generator unavailable");
        Links { key }
    }

    /// Everything in the query except the signature itself, so nothing can be added or changed either.
    fn mac(&self, q: &Query) -> Hmac<Sha256> {
        let all: BTreeMap<&String, &String> = q.iter().filter(|(k, _)| *k != "sig").collect();
        let mut m = Hmac::<Sha256>::new_from_slice(&self.key).expect("hmac accepts any key length");
        m.update(serde_json::to_string(&all).unwrap_or_default().as_bytes());
        m
    }

    /// The link for this request, and when it runs out (seconds since 1970).
    pub fn make(&self, asked: &Query, now: u64) -> (String, u64) {
        let secs = asked.get("ttl").and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_SECS).clamp(1, MAX_SECS);
        let until = now + secs;
        let mut q: Query = asked.iter().filter(|(k, _)| FIELDS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        q.insert("until".into(), until.to_string());
        let sig: String = self.mac(&q).finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
        let mut path = String::from("/hifi/stream?");
        for (k, v) in q.iter().collect::<BTreeMap<_, _>>() { path += &format!("{k}={}&", aw_engine::sources::soundcloud::enc(v)); }
        (path + "sig=" + &sig, until)
    }

    /// Is this query a link made here that has not run out?
    pub fn good(&self, q: &Query, now: u64) -> bool {
        let Some(sig) = q.get("sig").and_then(|s| unhex(s)) else { return false };
        let in_time = q.get("until").and_then(|s| s.parse::<u64>().ok()).is_some_and(|t| now < t);
        self.mac(q).verify_slice(&sig).is_ok() && in_time   // verify_slice compares in constant time
    }
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
    (0..32).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> Query { pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect() }
    /// the query the way the server reads it from the link
    fn opened(path: &str) -> Query { axum::extract::Query::try_from_uri(&path.parse().unwrap()).unwrap().0 }

    #[test]
    fn a_link_opens_until_it_runs_out() {
        let l = Links::new();
        let (path, until) = l.make(&query(&[("url", "https://x.example/a b.mp3?p=1&q=เพลง#aw"), ("tier", "high"), ("filters", r#"{"volume":0.5}"#)]), 1000);
        assert_eq!(until, 1000 + DEFAULT_SECS);
        let q = opened(&path);
        assert_eq!((q["url"].as_str(), q["filters"].as_str()), ("https://x.example/a b.mp3?p=1&q=เพลง#aw", r#"{"volume":0.5}"#));
        assert!(l.good(&q, 1000) && l.good(&q, until - 1));
        assert!(!l.good(&q, until), "it has run out");
        assert!(!Links::new().good(&q, 1000), "another server, or this one after a restart");
    }

    #[test]
    fn nothing_in_a_link_can_be_changed() {
        let l = Links::new();
        let q = opened(&l.make(&query(&[("url", "https://x.example/a.mp3"), ("tier", "high")]), 1000).0);
        for (k, v) in [("url", "https://x.example/b.mp3"), ("tier", "studio"), ("until", "99999999999"), ("t", "5"), ("sig", ""), ("sig", "é"), ("sig", &"0".repeat(64))] {
            let mut other = q.clone();
            other.insert(k.into(), v.into());
            assert!(!l.good(&other, 1000), "{k}={v}");
        }
        let mut less = q.clone();
        less.remove("tier");
        assert!(!l.good(&less, 1000));
        assert!(!l.good(&query(&[("url", "https://x.example/a.mp3")]), 1000), "no signature at all");
    }

    #[test]
    fn the_password_is_never_part_of_a_link() {
        let (path, until) = Links::new().make(&query(&[("url", "https://x.example/a.mp3"), ("key", "secret-password"), ("ttl", "999999999")]), 0);
        assert!(!path.contains("secret-password") && !path.contains("key="), "{path}");
        assert_eq!(until, MAX_SECS);
    }
}
