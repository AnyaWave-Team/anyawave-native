//! Shorter ways to a file. Audius answers a stream address with two redirects over three servers, about a second in all.
//! A search result already carries the address behind the first one, and whoever opened the file once knows where it
//! ended. Such addresses are signed for five minutes, so they are kept for less, and the usual address stays the one
//! that the source goes back to.
use std::{collections::HashMap, sync::Mutex, time::{Duration, Instant}};

const KEEP: Duration = Duration::from_secs(4 * 60);
const MOST: usize = 300;

struct Way { to: String, since: Instant, seen_by_us: bool }

static KNOWN: Mutex<Option<HashMap<String, Way>>> = Mutex::new(None);

fn put(url: &str, to: &str, seen_by_us: bool) {
    let fine = to.starts_with("https://") || cfg!(test) && to.starts_with("http://127.0.0.1:");
    if url == to || !fine { return; }
    let Ok(mut g) = KNOWN.lock() else { return };
    let m = g.get_or_insert_with(HashMap::new);
    if let Some(w) = m.get(url) {
        // the same signed address does not get younger, and a hint is not better than what worked
        if w.since.elapsed() < KEEP && (w.to == to || w.seen_by_us && !seen_by_us) { return; }
    }
    if m.len() >= MOST { m.retain(|_, w| w.since.elapsed() < KEEP); }
    if m.len() >= MOST { m.clear(); }
    m.insert(url.to_string(), Way { to: to.to_string(), since: Instant::now(), seen_by_us });
}

/// Somebody says that `url` can also be had at `to`, just now.
pub fn hint(url: &str, to: &str) { put(url, to, false) }

/// Our request for `url` ended at `to`.
pub(super) fn learn(url: &str, to: &str) { put(url, to, true) }

pub(super) fn find(url: &str) -> Option<String> {
    KNOWN.lock().ok()?.as_ref()?.get(url).filter(|w| w.since.elapsed() < KEEP).map(|w| w.to.clone())
}

/// it did not work
pub(super) fn drop_it(url: &str) {
    if let Ok(mut g) = KNOWN.lock() { if let Some(m) = g.as_mut() { m.remove(url); } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_worked_is_better_than_a_hint() {
        let u = "https://api.test/one";
        hint(u, "https://node.test/one?signature=1");
        assert_eq!(find(u).as_deref(), Some("https://node.test/one?signature=1"));
        learn(u, "https://store.test/one?signature=2");
        hint(u, "https://node.test/one?signature=3");
        assert_eq!(find(u).as_deref(), Some("https://store.test/one?signature=2"));
        drop_it(u);
        assert_eq!(find(u), None);
        for (from, to) in [(u, u), (u, "http://plain.test/x"), (u, "file:///etc/passwd")] { hint(from, to); assert_eq!(find(u), None); }
    }
}
