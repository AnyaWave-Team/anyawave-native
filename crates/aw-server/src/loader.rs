//! Every identifier lookup goes through here: short result cache, timeout and a concurrency limit,
//! so a slow source or a burst of searches cannot pile up blocking threads.
use serde_json::Value;
use std::{collections::HashMap, sync::{atomic::{AtomicU64, Ordering::Relaxed}, Arc, Mutex, OnceLock}, time::{Duration, Instant}};
use tokio::sync::Semaphore;

const MAX_ENTRIES: usize = 500;
pub static HITS: AtomicU64 = AtomicU64::new(0);
pub static MISSES: AtomicU64 = AtomicU64::new(0);
pub static TIMEOUTS: AtomicU64 = AtomicU64::new(0);

fn env_u64(key: &str, default: u64) -> u64 { std::env::var(key).ok().and_then(|v| v.parse().ok()).unwrap_or(default) }

#[derive(Default)]
struct Cache(HashMap<String, (Instant, Value)>);
impl Cache {
    fn get(&self, key: &str, ttl: Duration) -> Option<Value> {
        self.0.get(key).filter(|(at, _)| at.elapsed() < ttl).map(|(_, v)| v.clone())
    }
    fn put(&mut self, key: String, v: &Value, ttl: Duration) {
        // errors and empty answers may be temporary: never remember them
        if ttl.is_zero() || !matches!(v["loadType"].as_str(), Some("track" | "playlist" | "search")) { return; }
        if self.0.len() >= MAX_ENTRIES { self.0.retain(|_, (at, _)| at.elapsed() < ttl); }
        if self.0.len() >= MAX_ENTRIES {
            if let Some(oldest) = self.0.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) { self.0.remove(&oldest); }
        }
        self.0.insert(key, (Instant::now(), v.clone()));
    }
}

fn cache() -> &'static Mutex<Cache> { static C: OnceLock<Mutex<Cache>> = OnceLock::new(); C.get_or_init(Default::default) }

/// AW_LOAD_CACHE_SECS (300, 0 = off), AW_LOAD_TIMEOUT_SECS (30), AW_LOAD_CONCURRENCY (32)
pub async fn load(id: String) -> Value {
    static SLOTS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    let ttl = Duration::from_secs(env_u64("AW_LOAD_CACHE_SECS", 300));
    if let Some(v) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(&id, ttl) { HITS.fetch_add(1, Relaxed); return v; }
    MISSES.fetch_add(1, Relaxed);
    let slots = SLOTS.get_or_init(|| Arc::new(Semaphore::new(env_u64("AW_LOAD_CONCURRENCY", 32).clamp(1, 512) as usize))).clone();
    let key = id.clone();
    let work = async move {
        let permit = slots.acquire_owned().await.map_err(|e| e.to_string())?;
        // the permit moves into the blocking task: a timed-out lookup still counts until it really ends
        tokio::task::spawn_blocking(move || { let _permit = permit; crate::load_identifier(&id) }).await.map_err(|e| e.to_string())
    };
    match tokio::time::timeout(Duration::from_secs(env_u64("AW_LOAD_TIMEOUT_SECS", 30).max(1)), work).await {
        Ok(Ok(v)) => { cache().lock().unwrap_or_else(|e| e.into_inner()).put(key, &v, ttl); v }
        Ok(Err(e)) => crate::load_error(e),
        Err(_) => { TIMEOUTS.fetch_add(1, Relaxed); crate::load_error("loading timed out".into()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn caches_results_but_not_failures() {
        let (mut c, ttl) = (Cache::default(), Duration::from_secs(60));
        c.put("a".into(), &json!({"loadType":"track"}), ttl);
        c.put("b".into(), &json!({"loadType":"error"}), ttl);
        c.put("c".into(), &json!({"loadType":"empty"}), ttl);
        assert!(c.get("a", ttl).is_some() && c.get("b", ttl).is_none() && c.get("c", ttl).is_none());
        assert!(c.get("a", Duration::ZERO).is_none());
    }
    #[test]
    fn stays_bounded() {
        let (mut c, ttl) = (Cache::default(), Duration::from_secs(60));
        for i in 0..MAX_ENTRIES + 50 { c.put(i.to_string(), &json!({"loadType":"search"}), ttl); }
        assert_eq!(c.0.len(), MAX_ENTRIES);
    }
    #[test]
    fn a_video_link_that_opened_its_playlist_plays_that_video() {
        let list = |selected: i64| json!({"loadType":"playlist","data":{"info":{"name":"L","selectedTrack":selected},"tracks":[{"encoded":"a"},{"encoded":"b"}]}});
        assert_eq!(crate::playable(&list(1)), Ok(json!("b")));
        assert!(crate::playable(&list(-1)).is_err(), "a plain playlist belongs in the queue");
        assert!(crate::playable(&list(9)).is_err());
    }
}
