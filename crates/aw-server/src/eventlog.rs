//! What happens to the players, one log line per event. Every player event passes through `emit`, so none is forgotten:
//! a song can start by a request, from the queue, or by a crossfade.
use aw_engine::say;
use serde_json::Value;

/// "Into You" - Altare (4:37)
fn song(info: &Value) -> String {
    let text = |k: &str| info[k].as_str().map(str::trim).filter(|s| !s.is_empty());
    let mut s = format!("\"{}\"", text("title").unwrap_or("?"));
    if let Some(a) = text("author") { s = format!("{s} - {a}"); }
    if info["isStream"] == true { return format!("{s} ({})", say!(en: "live", th: "สด", es: "en vivo")); }
    match info["length"].as_u64() { Some(ms) if ms > 0 => format!("{s} ({})", say::length(ms)), _ => s }
}

pub fn log(v: &Value) {
    let gid = v["guildId"].as_str().unwrap_or("?");
    let (room, info) = (say::room(gid), &v["track"]["info"]);
    let title = info["title"].as_str().unwrap_or("?");
    match v["type"].as_str().unwrap_or("") {
        "TrackStartEvent" => {
            let s = song(info);
            tracing::info!(icon = "🎵", easy = %say!(en: "{room}: playing {s}", th: "{room}: กำลังเล่น {s}", es: "{room}: suena {s}"), "guild {gid}: playing {s}");
        }
        "TrackEndEvent" if v["reason"] == "stopped" =>
            tracing::info!(icon = "🛑", easy = %say!(en: "{room}: the music was stopped", th: "{room}: หยุดเพลงแล้ว", es: "{room}: se detuvo la música"), "guild {gid}: stopped \"{title}\""),
        "TrackEndEvent" => tracing::debug!("guild {gid}: \"{title}\" ended: {}", v["reason"].as_str().unwrap_or("?")),
        // without this line nothing in the log explains why a track failed
        "TrackExceptionEvent" => {
            let e = v["exception"]["message"].as_str().unwrap_or("?");
            tracing::warn!(icon = "❌", easy = %say!(en: "{room}: \"{title}\" cannot be played: {why}", th: "{room}: เล่น \"{title}\" ไม่ได้: {why}", es: "{room}: no se puede reproducir \"{title}\": {why}", why = say::why(e)), "guild {gid}: track failed: \"{title}\": {e}");
        }
        "TrackStuckEvent" => {
            let s = v["thresholdMs"].as_u64().unwrap_or(0) / 1000;
            tracing::warn!(easy = %say!(en: "{room}: \"{title}\" has been stuck for {s} seconds", th: "{room}: \"{title}\" ค้างมา {s} วินาทีแล้ว", es: "{room}: \"{title}\" lleva {s} segundos atascada"), "guild {gid}: track stuck for {s} s: \"{title}\"");
        }
        "QueueEndEvent" =>
            tracing::info!(icon = "🏁", easy = %say!(en: "{room}: the queue is finished", th: "{room}: เล่นครบทุกเพลงในคิวแล้ว", es: "{room}: la cola terminó"), "guild {gid}: queue ended"),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_song_in_one_line() {
        assert_eq!(song(&json!({"title": "Into You", "author": "Altare", "length": 277_000})), "\"Into You\" - Altare (4:37)");
        assert_eq!(song(&json!({"title": "x", "author": " ", "length": 0})), "\"x\"");
        assert_eq!(song(&json!({})), "\"?\"");
    }
}
