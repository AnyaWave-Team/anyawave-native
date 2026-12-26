//! Names cannot tell a cover, a remake or a pitched copy from the song, the sound can: the candidates found by
//! resolve.rs are compared with the official 30 s preview that Deezer (or Apple's iTunes search) offers to everyone.
//! The preview is only listened to here, it is not played.
//!
//! A true copy is as long as the song. The sound of a music video is longer: it plays from where the song begins, when
//! the preview tells where that is, and does not count otherwise.
//!
//! AW_SOUND_CHECK=on (default) prefers a true copy, then the upload that sounds most like the song, then the match by
//! name; =strict plays true copies only (tracks without an official preview still play); =off matches by name only.
//!
//! Measured on 36 well-known songs: true copies differ from the preview in 3 to 16 % of the bits, covers and
//! instrumentals of the same song in 23 % and more, unrelated audio in 46 % and more.
use super::{archive, contest::Rules, resolve::{best, Cand, AUDIUS_API}, util};
use aw_engine::{cpushare, sources::{soundcloud as sc, SKIP_MARK}, soundprint::{self, Limits, Match, Print}};
use std::{sync::{atomic::AtomicBool, OnceLock}, time::{Duration, Instant}};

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
/// where nearly all of Deezer's previews begin (measured: 47.6 to 48.5 s in 13 of 15 songs, 0 and 31 s in the others)
const DEEZER_START_MS: i64 = 48_000;
/// a true copy is this much longer or shorter than the song at most (silence, another fade-out)
const LENGTH_MS: i64 = 6_000;
/// an altered copy of the recording: still the song, for want of a better one (unrelated audio starts at 0.40)
const NEAR: f32 = 0.33;
const NEAR_BASS_DB: f32 = 12.0;
/// how much shorter or longer than the song that one may be
const NEAR_SHORTER_MS: i64 = 30_000;
const NEAR_LONGER_MS: i64 = 12_000;
/// More than this after the song is not played.
const TAIL_MS: i64 = 8_000;
/// so much start at most is looked for in an upload that can be entered later, and in one that cannot
const START_MOST_MS: i64 = 90_000;
const START_FIXED_MS: i64 = NEAR_LONGER_MS;
/// what it costs that the song had to be cut out: any upload of the song alone is better
const CUT_COST: f32 = 0.20;
/// time for one song, all candidates together
const BUDGET: Duration = Duration::from_secs(12);
/// on a small host this runs slowly behind the music, and one after the other
const BUDGET_SMALL: Duration = Duration::from_secs(150);
/// candidates heard at once
const LISTENERS: usize = 4;
/// The same while a player waits. Nearly all of the time is spent waiting for servers, so more at once is faster.
const LISTENERS_HURRIED: usize = 10;

pub fn budget() -> Duration { if cpushare::small() { BUDGET_SMALL } else { BUDGET } }
pub fn listeners(hurried: bool) -> usize { if cpushare::small() { 1 } else if hurried { LISTENERS_HURRIED } else { LISTENERS } }
/// time to fetch and read the preview
fn preview_time() -> Duration { Duration::from_secs(if cpushare::small() { 60 } else { 8 }) }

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
    cpushare::set_background();
}

pub struct Reference {
    print: Print,
    /// latest usual start of the preview in the song, if there is one
    starts_by: Option<f64>,
}

#[cfg(test)]
impl Reference {
    pub fn nothing() -> Self { Self { print: Print::default(), starts_by: None } }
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
                    return soundprint::reference(&u, preview_time()).map(|print| Some(Reference { print, starts_by: Some(DEEZER_START_S) }));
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
                return soundprint::reference(&u, preview_time()).map(|print| Some(Reference { print, starts_by: None }));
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

/// How many ms at the start of an upload are not the song. None: it is not the song as it was released, or nobody can
/// tell where it begins. `longer_ms`: how much longer than the song the upload is.
fn lead_ms(m: &Match, longer_ms: i64, deezer: bool, seekable: bool) -> Option<u64> {
    if longer_ms.abs() <= LENGTH_MS { return Some(0); }
    if longer_ms < 0 || !deezer { return None; }
    let late = (m.at_s * 1000.0) as i64 - DEEZER_START_MS;
    // everything that was added comes after the song
    if late.abs() <= 1_500 { return Some(0); }
    // half a second early, rather than cutting into the first note
    (late > 0 && late <= longer_ms + 2_000 && seekable).then_some((late - 500) as u64)
}

/// Can an upload of this length still win? If not it need not be heard: only a Deezer preview tells where the song
/// begins in a longer one, and a part of the song is not the song.
fn length_may_do(longer_ms: i64, deezer: bool) -> bool { longer_ms >= -NEAR_SHORTER_MS && (deezer || longer_ms <= NEAR_LONGER_MS) }

/// an upload that is the song, or close to it
#[derive(Clone, Debug)]
pub struct Found {
    /// lower is better
    pub cost: f32,
    pub distance: f32,
    /// what to play; says how much to leave out at the start
    pub url: String,
    pub title: String,
    pub lead_ms: u64,
    /// a true copy, not just the closest thing
    pub copy: bool,
    /// no other upload can be noticeably better
    pub clear: bool,
}

/// lower is better: closeness first, then balance, then a length like the wanted one
fn cost(m: &Match, off_ms: u64) -> f32 {
    m.distance + (m.bass_db.abs() + m.presence_db.abs() + m.treble_db.abs()) / 100.0 + (off_ms.min(30_000) as f32 / 1000.0) / 100.0
}

/// Listens to one upload. Ok(None): it is not the song.
pub fn hear(rules: &Rules, c: &Cand, deadline: Instant, stop: &AtomicBool) -> Result<Option<Found>, String> {
    let (r, len_ms) = (&rules.reference, rules.len_ms);
    let longer = if len_ms > 0 && c.duration_ms > 0 { c.duration_ms as i64 - len_ms as i64 } else { 0 };
    let deezer = r.starts_by.is_some();
    if !length_may_do(longer, deezer) { return Ok(None); }
    let off = longer.unsigned_abs();
    let seekable = c.url.starts_with(AUDIUS_API) || c.url.starts_with(archive::FILES);
    // a longer upload may have a longer start
    let late = longer.clamp(0, if seekable { START_MOST_MS } else { START_FIXED_MS }) as f64 / 1000.0;
    let (max_s, give_up_s) = match r.starts_by { Some(b) => (b + late + r.print.seconds() + 2.0, b + late + 10.0), None => (900.0, f64::MAX) };
    let m = soundprint::compare(&r.print, &c.url, &Limits { clear: CLEAR, max_s, give_up_s, deadline, stop })?;
    tracing::debug!("resolve: \"{}\" by {}: {m:?}", c.title, c.author);
    let found = |url: String, lead_ms, copy, clear| Some(Found { cost: cost(&m, off), distance: m.distance, url, title: c.title.clone(), lead_ms, copy, clear });
    let lead = if true_copy(&m) { lead_ms(&m, longer, deezer, seekable) } else { None };
    Ok(match lead {
        // an album in one piece, the song in a loop, the end of a music video
        Some(l) if longer - l as i64 > TAIL_MS => found(format!("{}{SKIP_MARK}{l}+{len_ms}", c.url), l, true, false).map(|f| Found { cost: f.cost.min(f.distance + 0.1) + CUT_COST, ..f }),
        Some(0) => found(c.url.clone(), 0, true, m.distance <= CLEAR && off <= 3_000),
        Some(l) => found(format!("{}{SKIP_MARK}{l}", c.url), l, true, m.distance <= CLEAR && off <= 3_000),
        // a long start would be heard before the song
        None if m.distance <= NEAR && m.bass_db.abs() <= NEAR_BASS_DB && (-NEAR_SHORTER_MS..=NEAR_LONGER_MS).contains(&longer) => found(c.url.clone(), 0, false, false),
        None => None,
    })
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
    fn a_music_video_plays_from_where_the_song_begins() {
        let at = |at_s| Match { distance: 0.05, at_s, bass_db: 0.0, presence_db: 0.0, treble_db: 0.0 };
        // measured: "Starboy", "Dance Monkey" (more is added at its end)
        assert_eq!(lead_ms(&at(89.32), 43_000, true, true), Some(40_820));
        assert_eq!(lead_ms(&at(63.2), 27_000, true, true), Some(14_700));
        assert_eq!(lead_ms(&at(48.3), 20_000, true, false), Some(0), "all of it comes after the song");
        assert_eq!(lead_ms(&at(31.2), 1_000, true, false), Some(0), "as long as the song: it begins with it");
        assert_eq!(lead_ms(&at(89.32), 43_000, true, false), None, "a stream that cannot be entered later");
        assert_eq!(lead_ms(&at(89.32), 43_000, false, true), None, "Apple's previews begin anywhere");
        assert_eq!(lead_ms(&at(89.32), 20_000, true, true), None, "more start than was added");
        assert_eq!(lead_ms(&at(20.0), 20_000, true, true), None);
        assert_eq!(lead_ms(&at(48.0), -20_000, true, true), None, "a part of the song");
    }

    #[test]
    fn only_uploads_that_can_win_are_heard() {
        assert!([-30_000, 0, 12_000].iter().all(|l| length_may_do(*l, true) && length_may_do(*l, false)));
        assert!(length_may_do(43_000, true) && !length_may_do(43_000, false), "a music video, with and without a Deezer preview");
        assert!(!length_may_do(-30_001, true) && !length_may_do(-30_001, false));
        // nothing that is left out could have been a true copy
        let m = Match { distance: 0.01, at_s: 48.0, bass_db: 0.0, presence_db: 0.0, treble_db: 0.0 };
        for l in (-90_000..90_000).step_by(500) { for d in [true, false] { assert!(length_may_do(l, d) || lead_ms(&m, l, d, true).is_none(), "{l}"); } }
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
