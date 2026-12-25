//! Names cannot tell a cover, a remake or a pitched copy from the song, the sound can: the candidates found by
//! resolve.rs are compared with the official 30 s preview that Deezer (or Apple's iTunes search) offers to everyone.
//! The preview is only listened to here, it is not played.
//!
//! AW_SOUND_CHECK=on (default) prefers a true copy and plays the match by name when there is none;
//! =strict then plays nothing (tracks without an official preview still play); =off matches by name only.
//!
//! Measured on 36 well-known songs: true copies differ from the preview in 3 to 16 % of the bits, covers and
//! instrumentals of the same song in 23 % and more, unrelated audio in 46 % and more.
use super::{resolve::{best, Cand}, util};
use aw_engine::{sources::soundcloud as sc, soundprint::{self, Limits, Match, Print}};
use std::{
    sync::{atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}, Mutex, OnceLock},
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode { Off, On, Strict }

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Verdict {
    TrueCopy,
    /// there is a preview, and no upload sounds like it
    NoTrueCopy,
    /// nothing to compare with
    NoPreview,
}

/// at most this share of differing bits is the same recording
const SAME: f32 = 0.20;
/// so close that no other candidate has to be heard
const CLEAR: f32 = 0.10;
/// dB a band may be off (against the middle) before the copy counts as damaged: bass cut away, muffled, only the voice
const BASS_DB: f32 = 7.0;
const HIGH_DB: f32 = 8.0;
/// title and artist agree (see `score` in resolve.rs)
const MIN_PREVIEW: i32 = 65;
/// Deezer's previews begin 30 to 65 s into the song. Apple's begin anywhere.
const DEEZER_START_S: f64 = 65.0;
/// time for one song, all candidates together
const BUDGET: Duration = Duration::from_secs(12);
/// candidates heard at once
const LISTENERS: usize = 4;

pub fn mode() -> Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    *M.get_or_init(|| parse_mode(&std::env::var("AW_SOUND_CHECK").unwrap_or_default()))
}

fn parse_mode(v: &str) -> Mode {
    match v.trim().to_ascii_lowercase().as_str() {
        "off" | "none" | "0" | "false" | "no" => Mode::Off,
        "strict" => Mode::Strict,
        _ => Mode::On,
    }
}

/// the rooms that are playing come first (threads started from here inherit it)
pub fn be_nice() {
    #[cfg(target_os = "linux")]
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10); }
}

pub struct Reference {
    print: Print,
    /// latest usual start of the preview in the song, if there is one
    starts_by: Option<f64>,
}

fn preview_of(found: &[Cand], pairs: &[(String, String)], full: &str, len_ms: u64) -> Option<String> {
    best(found, pairs, full, len_ms, MIN_PREVIEW).map(|(_, c)| c.url.clone())
}

fn cand(title: &serde_json::Value, author: &serde_json::Value, duration_ms: u64, url: &serde_json::Value) -> Option<Cand> {
    let url = url.as_str().filter(|u| u.starts_with("https://"))?.to_string();
    Some(Cand { title: title.as_str()?.to_string(), author: author.as_str()?.to_string(), duration_ms, preview_only: false, url })
}

/// iTunes only finds a song in the shops that sell it
fn shop(text: &str) -> &'static str {
    let has = |r: std::ops::RangeInclusive<char>| text.chars().any(|c| r.contains(&c));
    if has('\u{0E00}'..='\u{0E7F}') { "TH" } else if has('\u{3040}'..='\u{30FF}') { "JP" } else if has('\u{AC00}'..='\u{D7AF}') { "KR" } else { "US" }
}

/// The official preview of a track. Ok(None): there is none. Err: the services did not answer.
pub fn reference(pairs: &[(String, String)], full: &str, len_ms: u64) -> Result<Option<Reference>, String> {
    let a = sc::agent();
    let mut trouble = None;
    for (artist, song) in pairs {
        let q = sc::enc(format!("{artist} {song}").trim());
        match util::get_json(&a, &format!("https://api.deezer.com/search?q={q}&limit=15")) {
            Ok(v) if v.get("error").is_none() => {
                let found: Vec<Cand> = v["data"].as_array().into_iter().flatten()
                    .filter_map(|t| cand(&t["title"], &t["artist"]["name"], t["duration"].as_u64()? * 1000, &t["preview"])).collect();
                if let Some(u) = preview_of(&found, pairs, full, len_ms) {
                    return soundprint::reference(&u, Duration::from_secs(8)).map(|print| Some(Reference { print, starts_by: Some(DEEZER_START_S) }));
                }
            }
            Ok(_) => trouble = Some("deezer: too many requests".to_string()),
            Err(e) => trouble = Some(e),
        }
    }
    let Some((artist, song)) = pairs.first() else { return Ok(None) };
    let q = sc::enc(format!("{artist} {song}").trim());
    match util::get_json(&a, &format!("https://itunes.apple.com/search?term={q}&entity=song&limit=15&country={}", shop(full))) {
        Ok(v) => {
            let found: Vec<Cand> = v["results"].as_array().into_iter().flatten()
                .filter_map(|t| cand(&t["trackName"], &t["artistName"], t["trackTimeMillis"].as_u64()?, &t["previewUrl"])).collect();
            if let Some(u) = preview_of(&found, pairs, full, len_ms) {
                return soundprint::reference(&u, Duration::from_secs(8)).map(|print| Some(Reference { print, starts_by: None }));
            }
        }
        Err(e) => trouble = Some(e),
    }
    trouble.map_or(Ok(None), Err)
}

/// the same recording, with its bass and treble
fn true_copy(m: &Match) -> bool {
    m.distance <= SAME && m.bass_db.abs() <= BASS_DB && m.presence_db.abs() <= HIGH_DB && m.treble_db.abs() <= HIGH_DB
}

/// lower is better: closeness first, then balance, then a length like the wanted one
fn cost(m: &Match, off_ms: u64) -> f32 {
    m.distance + (m.bass_db.abs() + m.presence_db.abs() + m.treble_db.abs()) / 100.0 + (off_ms.min(30_000) as f32 / 1000.0) / 100.0
}

/// The best true copy among `cands`. Some(None): all were heard and none is one. None: too many could not be heard to say.
pub fn pick<'a>(r: &Reference, cands: &'a [Cand], len_ms: u64) -> Option<Option<(&'a Cand, Match)>> {
    let (next, stop, failed) = (AtomicUsize::new(0), AtomicBool::new(false), AtomicUsize::new(0));
    let good: Mutex<Vec<(f32, &Cand, Match)>> = Mutex::new(Vec::new());
    let deadline = Instant::now() + BUDGET;
    std::thread::scope(|s| for _ in 0..LISTENERS.min(cands.len()) {
        s.spawn(|| while let Some(c) = cands.get(next.fetch_add(1, Relaxed)) {
            if stop.load(Relaxed) { return; }
            let off = if len_ms > 0 && c.duration_ms > 0 { c.duration_ms.abs_diff(len_ms) } else { 0 };
            // a longer upload may have a longer start
            let late = off as f64 / 1000.0;
            let (max_s, give_up_s) = match r.starts_by { Some(b) => (b + late + r.print.seconds() + 2.0, b + late + 10.0), None => (900.0, f64::MAX) };
            match soundprint::compare(&r.print, &c.url, &Limits { clear: CLEAR, max_s, give_up_s, deadline, stop: &stop }) {
                Ok(m) => {
                    tracing::debug!("resolve: \"{}\" by {}: {m:?}", c.title, c.author);
                    if !true_copy(&m) { continue; }
                    if m.distance <= CLEAR && off <= 3_000 { stop.store(true, Relaxed); }
                    if let Ok(mut g) = good.lock() { g.push((cost(&m, off), c, m)); }
                }
                Err(e) => {
                    tracing::debug!("resolve: \"{}\" could not be compared: {e}", c.title);
                    if !stop.load(Relaxed) { failed.fetch_add(1, Relaxed); }
                }
            }
        });
    });
    let won = good.into_inner().unwrap_or_default().into_iter().min_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, c, m)| (c, m));
    if won.is_none() && failed.into_inner() * 2 > cands.len() { return None; }
    Some(won)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_undamaged_copy_of_the_recording_is_a_true_copy() {
        let m = |distance, bass_db, presence_db, treble_db| Match { distance, at_s: 48.0, bass_db, presence_db, treble_db };
        // measured: "Perfect", "แสงสุดท้าย"
        assert!(true_copy(&m(0.045, 0.0, 0.1, -0.3)) && true_copy(&m(0.158, -0.2, 0.8, 1.5)));
        // measured: "Baby" without its bass, the voice of "アイドル" alone, instrumentals and covers
        for x in [m(0.119, -52.8, -2.4, -2.7), m(0.197, -45.1, -3.5, -5.6), m(0.269, 5.7, 1.6, -5.1), m(0.303, 4.1, -2.0, 0.8), m(0.46, -0.3, 0.4, -3.8)] { assert!(!true_copy(&x), "{x:?}"); }
        assert!(cost(&m(0.05, 0.0, 0.0, 0.0), 0) < cost(&m(0.04, 0.0, 0.0, 0.0), 8_000), "a longer upload has something added");
    }

    #[test]
    fn the_setting_is_read() {
        assert_eq!([" OFF ", "0", "strict", "", "on", "typo"].map(parse_mode), [Mode::Off, Mode::Off, Mode::Strict, Mode::On, Mode::On, Mode::On]);
    }

    #[test]
    fn the_shop_follows_the_script() {
        assert_eq!(["แสงสุดท้าย Bodyslam", "アイドル YOASOBI", "소희", "Hello Adele"].map(shop), ["TH", "JP", "KR", "US"]);
    }
}
