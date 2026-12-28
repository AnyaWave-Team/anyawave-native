//! How each plugin is doing, for `GET /v5/plugins`, and a pause for a plugin whose service has stopped answering.
//! Without the pause every request for a dead service waits for the full deadline and holds a load slot meanwhile.
//! Only slow failures count towards a pause: a quick error ("not found", "private") means the service is there.
use aw_engine::say;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const SLOW: Duration = Duration::from_secs(5);
/// slow failures in a row before a pause
const STRIKES: u32 = 3;
const PAUSE: Duration = Duration::from_secs(60);

#[derive(Default)]
struct Health {
    loads: u64,
    errors: u64,
    total: Duration,
    strikes: u32,
    paused_until: Option<Instant>,
    last_failed: bool,
    last_error: Option<(u64, String)>,
}

impl Health {
    fn paused(&self, now: Instant) -> Option<Duration> {
        self.paused_until.map(|t| t.saturating_duration_since(now)).filter(|d| !d.is_zero())
    }

    /// true when this result starts a pause. After a pause one more slow failure is enough to start the next one.
    fn record(&mut self, took: Duration, error: Option<&str>, now: Instant) -> bool {
        self.loads += 1;
        self.total += took;
        self.last_failed = error.is_some();
        let Some(e) = error else { self.strikes = 0; self.paused_until = None; return false };
        self.errors += 1;
        let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        self.last_error = Some((at, e.chars().take(300).collect()));
        if took < SLOW { self.strikes = 0; return false; }
        self.strikes += 1;
        if self.strikes < STRIKES || self.paused(now).is_some() { return false; }
        self.paused_until = Some(now + PAUSE);
        true
    }

    fn view(&self, now: Instant) -> Value {
        let pause = self.paused(now);
        let status = match (self.loads, pause, self.last_failed) {
            (0, ..) => "unused",
            (_, Some(_), _) => "paused",
            (_, None, true) => "failing",
            _ => "ok",
        };
        json!({"status": status, "loads": self.loads, "errors": self.errors,
            "averageMs": (self.total.as_millis() as u64).checked_div(self.loads).unwrap_or(0),
            "pausedForMs": pause.map(|d| d.as_millis() as u64),
            "lastError": self.last_error.as_ref().map(|(at, m)| json!({"time": at, "message": m}))})
    }
}

static ALL: Mutex<Option<HashMap<&'static str, Health>>> = Mutex::new(None);

fn with<T>(name: &'static str, f: impl FnOnce(&mut Health) -> T) -> T {
    let mut g = ALL.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HashMap::new).entry(name).or_default())
}

/// Some(time left) while the plugin is paused
pub fn paused(name: &'static str) -> Option<Duration> { with(name, |h| h.paused(Instant::now())) }

pub fn record(name: &'static str, took: Duration, error: Option<&str>) {
    if with(name, |h| h.record(took, error, Instant::now())) {
        tracing::warn!(easy = %say!(en: "{name} does not answer, left alone for {s} seconds", th: "{name} ไม่ตอบ พักไว้ {s} วินาที", es: "{name} no responde, en pausa {s} segundos", s = PAUSE.as_secs()), "plugin {name}: its service does not answer, paused for {} s ({})", PAUSE.as_secs(), error.unwrap_or(""));
    }
}

pub fn view(name: &'static str) -> Value { with(name, |h| h.view(Instant::now())) }

#[cfg(test)]
mod tests {
    use super::*;
    const LONG: Duration = Duration::from_secs(30);
    const SHORT: Duration = Duration::from_millis(200);

    #[test]
    fn a_dead_service_is_paused_and_tried_again() {
        let (mut h, t) = (Health::default(), Instant::now());
        assert_eq!(h.view(t)["status"], "unused");
        assert!(!h.record(LONG, Some("timeout"), t) && !h.record(LONG, Some("timeout"), t));
        assert!(h.paused(t).is_none());
        assert!(h.record(LONG, Some("timeout"), t));
        assert_eq!(h.view(t)["status"], "paused");
        let later = t + PAUSE;
        assert!(h.paused(later).is_none(), "the pause ends by itself");
        assert_eq!(h.view(later)["status"], "failing");
        assert!(h.record(LONG, Some("timeout"), later), "still dead: paused again at once");
        assert!(!h.record(SHORT, None, later) && h.paused(later).is_none(), "an answer ends the pause");
        assert_eq!(h.view(later)["status"], "ok");
        assert!(!h.record(LONG, Some("timeout"), later), "and the count starts over");
    }

    #[test]
    fn quick_errors_never_pause() {
        let (mut h, t) = (Health::default(), Instant::now());
        for _ in 0..50 { assert!(!h.record(SHORT, Some("not found"), t)); }
        let v = h.view(t);
        assert_eq!((v["status"].as_str(), v["errors"].as_u64(), v["averageMs"].as_u64()), (Some("failing"), Some(50), Some(200)));
        assert_eq!(v["lastError"]["message"], "not found");
    }
}
