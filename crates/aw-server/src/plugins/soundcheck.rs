//! Names cannot tell a cover, a remake or a pitched copy from the song, the sound can: the candidates found by
//! resolve.rs are compared with the official 30 s preview that Deezer (or Apple's iTunes search) offers to everyone.
//! The preview is only listened to here, it is not played.
//!
//! An upload whose name says "slowed" or "sped up" is compared at the speed its length tells. When it is the song then, it
//! is played at that speed: what the uploader did is undone.
//!
//! A true copy is as long as the song. The sound of a music video is longer: it plays from where the song begins, when
//! the preview tells where that is. Otherwise it plays from its start and counts as close to the song.
//!
//! A preview can begin anywhere in the song. The first minute or so of an upload is heard as it is, then pieces of the rest.
//! When nobody has uploaded the song, a cover sung to the same music is played rather than nothing.
//!
//! AW_SOUND_CHECK=on (default) prefers a true copy, then the upload that sounds most like the song, then the match by
//! name; =strict plays true copies only (tracks without an official preview still play); =off matches by name only.
//!
//! Measured on 36 well-known songs: true copies differ from the preview in 3 to 16 % of the bits, covers and
//! instrumentals of the same song in 23 % and more, unrelated audio in 46 % and more.
use super::{archive, contest::Rules, resolve::{best, norm, same_song, strip_edition, Cand, AUDIUS_API, DOUBTFUL_MS}, util};
use aw_engine::{cpushare, sources::{soundcloud as sc, SKIP_MARK}, soundprint::{self, Limits, Match, Near, Print, Told}};
use std::{cell::Cell, sync::{atomic::AtomicBool, Arc, Mutex, OnceLock}, time::{Duration, Instant}};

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
pub(super) const SAME: f32 = 0.20;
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
/// so much start at most is looked for in a longer upload
const START_MOST_MS: i64 = 120_000;
/// and this much of it is read from one end to the other, the rest in pieces
const START_READ_MS: i64 = 12_000;
/// Deezer's previews of Thai songs begin 14, 43, 69, 120 or 259 s into them: the whole upload may have to be heard.
const ANYWHERE_S: f64 = 900.0;
/// so much earlier than expected it may begin in an upload that is as long as the song
const LIKELY_BEFORE_S: f64 = 6.0;
/// an upload with this difference to the length of the song has everything at the same place
const SAME_LENGTH_MS: u64 = 2_000;
/// It sounds like the song and is another version of it: somebody sings it to the same music. Better than silence, or than an
/// upload that has only the name of the song. Covers sung to the same music were 0.24 to 0.40 away, other songs 0.46 and more.
const VERSION: f32 = 0.40;
const VERSION_LONGER_MS: i64 = 20_000;
/// what it costs that nobody hears the voice of the song in it
const NO_VOICE_COST: f32 = 0.10;
/// what it costs that the song had to be cut out: any upload of the song alone is better
const CUT_COST: f32 = 0.20;
/// time for one song, all candidates together
const BUDGET: Duration = Duration::from_secs(12);
/// with the Internet Archive, whose files arrive slowly
const BUDGET_ARCHIVE: Duration = Duration::from_secs(22);
/// on a small host this runs slowly behind the music, and one after the other
const BUDGET_SMALL: Duration = Duration::from_secs(150);
/// candidates heard at once
const LISTENERS: usize = 4;
/// The same while a player waits. Nearly all of the time is spent waiting for servers, so more at once is faster.
const LISTENERS_HURRIED: usize = 10;

pub fn budget() -> Duration { if cpushare::small() { BUDGET_SMALL } else if archive::on() { BUDGET_ARCHIVE } else { BUDGET } }
pub fn listeners(hurried: bool) -> usize {
    match (cpushare::small(), hurried) {
        // one more fills the time in which the other waits for a server
        (true, _) => 1 + usize::from(hurried),
        (false, true) => LISTENERS_HURRIED,
        (false, false) => LISTENERS,
    }
}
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

type Speeds = Arc<Vec<(f64, Print)>>;

pub struct Reference {
    print: Print,
    /// where it came from, to have it at another speed too
    link: String,
    /// and what it is like then: the middle of the speeds, and each of them with its print
    at_speeds: Mutex<Vec<(f64, Speeds)>>,
    /// latest usual start of the preview in the song, if there is one
    starts_by: Option<f64>,
    /// where it does begin, once an upload as long as the song has told; true: a true copy has
    begins_ms: Mutex<Option<(i64, bool)>>,
    /// how long the song is, says the shop
    pub song_ms: Option<u64>,
    /// albums that have it
    pub albums: Vec<String>,
}

#[cfg(test)]
impl Reference {
    pub fn nothing() -> Self { Self { print: Print::default(), link: String::new(), at_speeds: Mutex::default(), starts_by: None, begins_ms: Mutex::default(), song_ms: None, albums: Vec::new() } }
}

fn cand(title: &serde_json::Value, author: &serde_json::Value, duration_ms: u64, url: &serde_json::Value) -> Option<Cand> {
    let url = url.as_str().filter(|u| u.starts_with("https://"))?.to_string();
    Some(Cand { title: title.as_str()?.to_string(), author: author.as_str()?.to_string(), duration_ms, preview_only: false, url, doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false })
}

/// iTunes only finds a song in the shops that sell it
fn shop(text: &str) -> &'static str {
    let has = |r: std::ops::RangeInclusive<char>| text.chars().any(|c| r.contains(&c));
    if has('\u{0E00}'..='\u{0E7F}') { "TH" } else if has('\u{3040}'..='\u{30FF}') { "JP" } else if has('\u{AC00}'..='\u{D7AF}') { "KR" } else { "US" }
}

/// a song as a shop lists it
#[derive(Clone, Debug)]
pub struct Listed { pub artist: String, pub title: String, pub len_ms: u64, preview: String, pub albums: Vec<String> }

/// a video is this much shorter than its song at most, the lengths are rounded
const VIDEO_SHORTER_MS: u64 = 5_000;

/// The wanted song among what a shop found. `video`: title and channel, when `len_ms` is the length of a video. That holds
/// the song and often more, so the length says little unless it is the same.
fn listed_in(found: &[Cand], pairs: &[(String, String)], full: &str, len_ms: u64, video: Option<(&str, &str)>) -> Option<Listed> {
    let usual = best(found, pairs, full, len_ms, MIN_PREVIEW).map(|(_, c)| c);
    let c = match video {
        Some((title, channel)) if len_ms > 0 => usual.filter(|c| c.duration_ms.abs_diff(len_ms) <= 3_000).or_else(|| {
            let shorter: Vec<Cand> = found.iter().filter(|c| c.duration_ms <= len_ms + VIDEO_SHORTER_MS).cloned().collect();
            let url = &same_song(&shorter, title, channel)?.url;
            found.iter().find(|c| c.url == *url)
        }),
        _ => usual,
    }?;
    Some(Listed { artist: c.author.clone(), title: c.title.clone(), len_ms: c.duration_ms, preview: c.url.clone(), albums: Vec::new() })
}

/// Deezer and Apple answer in 0.2 to 1.7 s: asked once more after the first, given up after the second
const SHOP_LATE: Duration = Duration::from_millis(1500);
const SHOP_MOST: Duration = Duration::from_secs(8);
const PREVIEW_LATE: Duration = Duration::from_millis(1200);
/// albums looked for besides the song
const ALBUMS: usize = 3;

/// The albums that Deezer lists the song on, without the single that is named like it.
fn albums_of(l: &Listed, found: &serde_json::Value) -> Vec<String> {
    let plain = |t: &str| strip_edition(t.split(['(', '[']).next().filter(|s| !s.trim().is_empty()).unwrap_or(t)).trim().to_string();
    let mut out: Vec<String> = Vec::new();
    for t in found.as_array().into_iter().flatten() {
        let (Some(title), Some(artist), Some(album)) = (t["title"].as_str(), t["artist"]["name"].as_str(), t["album"]["title"].as_str()) else { continue };
        let same = norm(artist) == norm(&l.artist) && norm(&plain(title)) == norm(&plain(&l.title)) && (t["duration"].as_u64().unwrap_or(0) * 1000).abs_diff(l.len_ms) <= 5_000;
        let album = plain(album);
        if same && norm(&album) != norm(&plain(title)) && !norm(&album).is_empty() && !out.iter().any(|a| norm(a) == norm(&album)) { out.push(album); }
    }
    out.truncate(ALBUMS);
    out
}

/// The song on Deezer. The search by name and the comparison ask the same: Deezer gets the question once a minute.
pub fn listed(pairs: &[(String, String)], full: &str, len_ms: u64, video: Option<(&str, &str)>) -> Result<Option<Listed>, String> {
    type Answer = Arc<Mutex<Option<Option<Listed>>>>;
    static ASKED: Mutex<Vec<(String, Instant, Answer)>> = Mutex::new(Vec::new());
    let key = format!("{pairs:?}{full}{len_ms}");
    let answer = {
        let mut g = ASKED.lock().unwrap_or_else(|p| p.into_inner());
        g.retain(|(_, at, _)| at.elapsed() < Duration::from_secs(60));
        match g.iter().find(|(k, ..)| *k == key) {
            Some((_, _, a)) => a.clone(),
            None => { let a = Answer::default(); g.push((key, Instant::now(), a.clone())); a }
        }
    };
    let mut g = answer.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(l) = &*g { return Ok(l.clone()); }
    let mut trouble = None;
    // the first two are the two ways to read a title, the others only write the same in another way
    for (artist, song) in pairs.iter().take(2) {
        pace_deezer();
        match util::get_json_soon(&format!("https://api.deezer.com/search?q={}&limit=15", sc::enc(format!("{artist} {song}").trim())), SHOP_LATE, SHOP_MOST) {
            Ok(v) if v.get("error").is_none() => {
                let found: Vec<Cand> = v["data"].as_array().into_iter().flatten()
                    .filter_map(|t| cand(&t["title"], &t["artist"]["name"], t["duration"].as_u64()? * 1000, &t["preview"])).collect();
                if let Some(l) = listed_in(&found, pairs, full, len_ms, video) {
                    let l = Listed { albums: albums_of(&l, &v["data"]), ..l };
                    *g = Some(Some(l.clone()));
                    return Ok(Some(l));
                }
            }
            Ok(_) => trouble = Some("deezer: too many requests".to_string()),
            Err(e) => trouble = Some(e),
        }
    }
    if let Some(e) = trouble { return Err(e); }
    *g = Some(None);
    Ok(None)
}

/// Deezer answers 50 questions in 5 seconds. A long list that is looked up ahead of time must leave some for who waits.
fn pace_deezer() {
    static NEXT: Mutex<Option<Instant>> = Mutex::new(None);
    if !AHEAD.with(Cell::get) { return; }
    let at = {
        let mut g = NEXT.lock().unwrap_or_else(|p| p.into_inner());
        let at = g.unwrap_or_else(Instant::now).max(Instant::now());
        *g = Some(at + Duration::from_millis(150));
        at
    };
    std::thread::sleep(at.saturating_duration_since(Instant::now()));
}
thread_local! { static AHEAD: Cell<bool> = const { Cell::new(false) }; }
/// this thread works for nobody who waits
pub fn ahead_of_time() { AHEAD.with(|a| a.set(true)); }

/// A preview on the servers of Spotify or Apple. A token comes back from the clients: no other address is opened for it.
pub fn is_preview(url: &str) -> bool {
    url.starts_with("https://") && sc::host_of(url).is_some_and(|h| h == "p.scdn.co" || h == "audio-ssl.itunes.apple.com")
}

/// A preview is there in less than a second as a rule. All uploads wait for it, so a silent server is asked once more.
fn print_of(link: &str) -> Result<Print, String> {
    let (t0, url, small) = (Instant::now(), link.to_string(), cpushare::small());
    let late = if small { PREVIEW_LATE * 8 } else { PREVIEW_LATE };
    let r = super::far::first_of_two(late, preview_time(), move |tx| { let _ = tx.send(soundprint::reference(&url, preview_time())); });
    tracing::debug!("resolve: the preview was read in {:.1} s", t0.elapsed().as_secs_f32());
    r
}

/// The official preview of a track. Ok(None): there is none. Err: the services did not answer. `video`: see `listed_in`.
/// `known`: what `listed` has said already.
pub fn reference(pairs: &[(String, String)], full: &str, len_ms: u64, video: Option<(&str, &str)>, known: Option<&Listed>, exact: Option<&str>) -> Result<Option<Reference>, String> {
    let print = |l: Listed, starts_by| print_of(&l.preview).map(|print| Some(Reference { print, link: l.preview.clone(), at_speeds: Mutex::default(), starts_by, begins_ms: Mutex::default(), song_ms: Some(l.len_ms), albums: l.albums }));
    let mut trouble = None;
    match known.map_or_else(|| listed(pairs, full, len_ms, video), |l| Ok(Some(l.clone()))) {
        Ok(Some(l)) => return print(l, Some(DEEZER_START_S)),
        Ok(None) => {}
        Err(e) => trouble = Some(e),
    }
    if let Some(u) = exact { return print_of(u).map(|print| Some(Reference { print, link: u.to_string(), at_speeds: Mutex::default(), starts_by: None, begins_ms: Mutex::default(), song_ms: None, albums: Vec::new() })); }
    let Some((artist, song)) = pairs.first() else { return Ok(None) };
    let q = sc::enc(format!("{artist} {song}").trim());
    match util::get_json_soon(&format!("https://itunes.apple.com/search?term={q}&entity=song&limit=15&country={}", shop(full)), SHOP_LATE, SHOP_MOST) {
        Ok(v) => {
            let found: Vec<Cand> = v["results"].as_array().into_iter().flatten()
                .filter_map(|t| cand(&t["trackName"], &t["artistName"], t["trackTimeMillis"].as_u64()?, &t["previewUrl"])).collect();
            if let Some(l) = listed_in(&found, pairs, full, len_ms, video) { return print(l, None); }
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
/// tell where it begins. `longer_ms`: how much longer than the song the upload is. `begins_ms`: the preview, in the song.
fn lead_ms(m: &Match, longer_ms: i64, begins_ms: Option<i64>) -> Option<u64> {
    if longer_ms.abs() <= LENGTH_MS { return Some(0); }
    let late = (m.at_s * 1000.0) as i64 - begins_ms.filter(|_| longer_ms > 0)?;
    // everything that was added comes after the song
    if late.abs() <= 1_500 { return Some(0); }
    // half a second early, rather than cutting into the first note
    (late > 0 && late <= longer_ms + 2_000).then_some((late - 500) as u64)
}

/// Can an upload of this length still win? If not it need not be heard: only a Deezer preview tells where the song
/// begins in a much longer one, and a part of the song is not the song.
fn length_may_do(longer_ms: i64, deezer: bool) -> bool { longer_ms >= -NEAR_SHORTER_MS && (deezer || longer_ms <= START_MOST_MS) }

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
    /// the uploader had changed its speed: one that is as it was recorded is better
    pub respeeded: bool,
    /// see `Cand::low`
    pub low: u8,
    /// another version of the song: only when nothing else can be had
    pub version: bool,
}

/// lower is better: closeness first, then balance, then a length like the wanted one
fn cost(m: &Match, off_ms: u64) -> f32 {
    m.distance + (m.bass_db.abs() + m.presence_db.abs() + m.treble_db.abs()) / 100.0 + (off_ms.min(30_000) as f32 / 1000.0) / 100.0
}

/// A little before Deezer's preview begins. A file with a cover picture in front, or with a quiet start, is off by some seconds.
const NEAR_S: u64 = 36;
/// Audius turns everything into MP3 with this many bytes per ms (320 kbit/s)
const AUDIUS_RATE: u64 = 40;

/// Where to listen first. Not in an upload of another length: there the exact place of the preview is needed.
fn near(c: &Cand, deezer: bool, off_ms: u64) -> Option<Near> {
    let size = if c.url.starts_with(AUDIUS_API) { c.duration_ms * AUDIUS_RATE } else { c.bytes };
    (deezer && size > 0 && c.duration_ms > 90_000 && off_ms <= LENGTH_MS as u64)
        .then(|| Near { from_s: NEAR_S as f64, byte: (size as f64 * NEAR_S as f64 * 1000.0 / c.duration_ms as f64) as u64, size })
}

/// The length of an upload tells its speed to about a hundredth: it is looked for around there, in steps of a quarter of
/// one. Measured: a step beside the right speed a true copy differs in 0.11 instead of 0.05, two steps beside it in 0.19.
const SPEED_STEP: f64 = 0.0025;
const SPEED_STEPS: i32 = 4;

/// uploads whose speeds differ by less than this are looked for with the same prints
const SAME_SPEED: f64 = 0.001;

impl Reference {
    /// The preview at the speeds around `middle`. They are made once: "slowed" uploads of a song are often equally long.
    fn at_speeds(&self, middle: f64, time: Duration) -> Result<Speeds, String> {
        // the lock is held meanwhile: whoever asks for the same waits for it
        let mut g = self.at_speeds.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, s)) = g.iter().find(|(m, _)| (m / middle - 1.0).abs() < SAME_SPEED) { return Ok(s.clone()); }
        let speeds: Vec<f64> = (-SPEED_STEPS..=SPEED_STEPS).map(|k| middle * (1.0 + k as f64 * SPEED_STEP)).collect();
        let prints = soundprint::references(&self.link, &speeds, time)?;
        let s: Speeds = Arc::new(speeds.into_iter().zip(prints).collect());
        g.push((middle, s.clone()));
        Ok(s)
    }
}

/// How low the quality of an upload is, now that it was heard (see `Cand::low`). The max mode goes by what is in the sound: a
/// file with 320 kbit/s that was made from one with 128 has nothing above 16 kHz either.
fn grade(m: &Match, c: &Cand) -> u8 {
    match m.top_khz { 0 => c.low, 19.. => 0, 17.. => 1, 15.. => 2, _ => 3 }
}

/// Listens to an upload that seems to be the song at another speed.
fn hear_at_speed(r: &Reference, c: &Cand, deadline: Instant, stop: &AtomicBool) -> Result<Option<Found>, String> {
    let best = if cpushare::thrifty() && soundprint::long_enough(&r.print) {
        let speeds: Vec<f64> = (-SPEED_STEPS..=SPEED_STEPS).map(|k| c.speed * (1.0 + k as f64 * SPEED_STEP)).collect();
        let max_s = r.starts_by.map_or(900.0 / c.speed, |b| b + r.print.seconds() + 2.0);
        Some(soundprint::compare_at_speeds(&r.print, &c.url, &speeds, &Limits { clear: CLEAR, max_s, give_up_s: f64::MAX, later_s: 0.0, likely_s: 0.0, deadline, stop, near: None, light: true, ask: None })?)
    } else { with_the_preview_at_speeds(r, c, deadline, stop)? };
    let Some((m, speed)) = best else { return Ok(None) };
    tracing::debug!("resolve: \"{}\" by {} played at {speed:.4} times its speed: {m:?}", c.title, c.author);
    let copy = true_copy(&m);
    if !copy && !(m.distance <= NEAR && m.bass_db.abs() <= NEAR_BASS_DB) { return Ok(None); }
    // an upload at the right speed is better
    Ok(Some(Found { cost: cost(&m, 0) + CUT_COST, distance: m.distance, url: format!("{}{SKIP_MARK}0*{speed:.4}", c.url), title: c.title.clone(), lead_ms: 0, copy, clear: false, respeeded: true, low: grade(&m, c), version: false }))
}

/// the preview is brought to the speed of the upload. The best match, and how fast the upload has to be played
fn with_the_preview_at_speeds(r: &Reference, c: &Cand, deadline: Instant, stop: &AtomicBool) -> Result<Option<(Match, f64)>, String> {
    let refs = r.at_speeds(1.0 / c.speed, preview_time().min(deadline.saturating_duration_since(Instant::now())))?;
    let max_s = r.starts_by.map_or(900.0, |b| (b + r.print.seconds() + 2.0) * c.speed);
    Ok(soundprint::compare_each(refs.iter().map(|r| &r.1), &c.url, max_s, deadline, stop)?.into_iter().zip(refs.iter())
        .filter_map(|(m, (s, _))| Some((m?, 1.0 / s))).min_by(|a, b| a.0.distance.total_cmp(&b.0.distance)))
}

/// only the music, says its name
fn voiceless(title: &str) -> bool {
    let t = norm(title);
    ["karaoke", "instrumental", "inst", "piano", "backing track", "off vocal"].iter().any(|w| format!(" {t} ").contains(&format!(" {w} "))) || ["คาราโอเกะ", "บรรเลง", "เปียโน", "ดนตรี"].iter().any(|w| t.contains(w))
}

/// Opens an upload that will be heard as soon as the preview is there.
pub fn open_ahead(url: &str) {
    be_nice();
    aw_engine::sources::open_ahead(url);
}

/// Listens to one upload. Ok(None): it is not the song.
pub fn hear(rules: &Rules, c: &Cand, deadline: Instant, stop: &AtomicBool) -> Result<Option<Found>, String> {
    if c.speed != 1.0 { return hear_at_speed(&rules.reference, c, deadline, stop); }
    let (r, len_ms) = (&rules.reference, rules.len_ms);
    let longer = if len_ms > 0 && c.duration_ms > 0 { c.duration_ms as i64 - len_ms as i64 } else { 0 };
    let deezer = r.starts_by.is_some();
    if !length_may_do(longer, deezer) { return Ok(None); }
    let off = longer.unsigned_abs();
    // a longer upload may have a longer start
    let late = longer.clamp(0, START_READ_MS) as f64 / 1000.0;
    let later_s = if longer <= START_MOST_MS { ANYWHERE_S } else { 0.0 };
    // where another upload had it, else where Deezer's mostly begin
    let known = r.begins_ms.lock().map(|b| b.map(|(ms, _)| ms as f64 / 1000.0)).unwrap_or(None);
    let likely_s = known.or(deezer.then_some(DEEZER_START_MS as f64 / 1000.0)).map_or(0.0, |b| (b - LIKELY_BEFORE_S).max(0.0));
    let (max_s, give_up_s) = match known.map(|b| b + 2.0).or(r.starts_by) { Some(b) => (b + late + r.print.seconds() + 2.0, b + late + 10.0), None => (900.0, f64::MAX) };
    // whose name speaks against it is heard to the end of the preview: an instrumental can begin like the song
    let clear = if c.doubtful { 0.0 } else { CLEAR };
    let same_length = off <= SAME_LENGTH_MS;
    let ask = || {
        match r.begins_ms.lock().map(|b| *b).unwrap_or(None).filter(|_| same_length) {
            None => Told::Nothing,
            Some((ms, sure)) => { let s = ms as f64 / 1000.0; if sure { Told::Surely(s) } else { Told::Maybe(s) } }
        }
    };
    let m = soundprint::compare(&r.print, &c.url, &Limits { clear, max_s, give_up_s, later_s, likely_s, deadline, stop, near: near(c, deezer, off), light: cpushare::thrifty(), ask: Some(&ask) })?;
    tracing::debug!("resolve: \"{}\" by {}: {m:?}", c.title, c.author);
    let begins = r.begins_ms.lock().map(|mut b| {
        // whoever sings it, to the same music it is at the same place
        let sure = true_copy(&m);
        if same_length && m.distance <= VERSION && b.is_none_or(|(_, s)| sure && !s) { *b = Some(((m.at_s * 1000.0) as i64, sure)); }
        b.map(|(ms, _)| ms).or(deezer.then_some(DEEZER_START_MS))
    }).unwrap_or(None);
    let found = |url: String, lead_ms, copy, clear| Some(Found { cost: cost(&m, off), distance: m.distance, url, title: c.title.clone(), lead_ms, copy, clear, respeeded: false, low: grade(&m, c), version: false });
    let version = || found(c.url.clone(), 0, false, false).filter(|_| m.distance <= VERSION && (-NEAR_SHORTER_MS..=VERSION_LONGER_MS).contains(&longer))
        .map(|f| Found { version: true, cost: f.cost + if voiceless(&c.title) { NO_VOICE_COST } else { 0.0 }, ..f });
    if c.doubtful && !(true_copy(&m) && m.distance <= CLEAR && off <= DOUBTFUL_MS) { return Ok(version()); }
    let lead = if true_copy(&m) { lead_ms(&m, longer, begins) } else { None };
    Ok(match lead {
        // an album in one piece, the song in a loop, the end of a music video
        Some(l) if longer - l as i64 > TAIL_MS => found(format!("{}{SKIP_MARK}{l}+{len_ms}", c.url), l, true, false).map(|f| Found { cost: f.cost.min(f.distance + 0.1) + CUT_COST, ..f }),
        Some(0) => found(c.url.clone(), 0, true, m.distance <= CLEAR && off <= 3_000),
        Some(l) => found(format!("{}{SKIP_MARK}{l}", c.url), l, true, m.distance <= CLEAR && off <= 3_000),
        // a long start would be heard before the song
        None if m.distance <= NEAR && m.bass_db.abs() <= NEAR_BASS_DB && (-NEAR_SHORTER_MS..=NEAR_LONGER_MS).contains(&longer) => found(c.url.clone(), 0, false, false),
        // The song itself, and more. It may begin with a scene of its video: that is not as bad as somebody else singing.
        None if true_copy(&m) && (0..=START_MOST_MS).contains(&longer) => found(c.url.clone(), 0, false, false).map(|f| Found { cost: m.distance + off as f32 / 400_000.0, ..f }),
        None => version(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_undamaged_copy_of_the_recording_is_a_true_copy() {
        let m = |distance, bass_db, presence_db, treble_db| Match { distance, at_s: 48.0, bass_db, presence_db, treble_db, top_khz: 0 };
        // measured: "Perfect", "แสงสุดท้าย"
        assert!(true_copy(&m(0.045, 0.0, 0.1, -0.3)) && true_copy(&m(0.158, -0.2, 0.8, 1.5)));
        // measured: "Baby" without its bass, the voice of "アイドル" alone, instrumentals and covers
        for x in [m(0.119, -52.8, -2.4, -2.7), m(0.197, -45.1, -3.5, -5.6), m(0.269, 5.7, 1.6, -5.1), m(0.303, 4.1, -2.0, 0.8), m(0.46, -0.3, 0.4, -3.8)] { assert!(!true_copy(&x), "{x:?}"); }
        assert!(cost(&m(0.05, 0.0, 0.0, 0.0), 0) < cost(&m(0.04, 0.0, 0.0, 0.0), 8_000), "a longer upload has something added");
    }

    #[test]
    fn a_music_video_plays_from_where_the_song_begins() {
        let at = |at_s| Match { distance: 0.05, at_s, bass_db: 0.0, presence_db: 0.0, treble_db: 0.0, top_khz: 0 };
        // measured: "Starboy", "Dance Monkey" (more is added at its end)
        const USUAL: Option<i64> = Some(DEEZER_START_MS);
        assert_eq!(lead_ms(&at(89.32), 43_000, USUAL), Some(40_820));
        assert_eq!(lead_ms(&at(63.2), 27_000, USUAL), Some(14_700));
        assert_eq!(lead_ms(&at(48.3), 20_000, USUAL), Some(0), "all of it comes after the song");
        assert_eq!(lead_ms(&at(31.2), 1_000, USUAL), Some(0), "as long as the song: it begins with it");
        assert_eq!(lead_ms(&at(89.32), 43_000, None), None, "Apple's previews begin anywhere");
        assert_eq!(lead_ms(&at(89.32), 43_000, Some(89_500)), Some(0), "another upload told where this one begins");
        assert_eq!(lead_ms(&at(89.32), 20_000, USUAL), None, "more start than was added");
        assert_eq!(lead_ms(&at(20.0), 20_000, USUAL), None);
        assert_eq!(lead_ms(&at(48.0), -20_000, USUAL), None, "a part of the song");
    }

    #[test]
    fn only_uploads_that_can_win_are_heard() {
        assert!([-30_000, 0, 12_000].iter().all(|l| length_may_do(*l, true) && length_may_do(*l, false)));
        assert!(length_may_do(START_MOST_MS, false) && length_may_do(300_000, true) && !length_may_do(START_MOST_MS + 1, false), "a music video, with and without a Deezer preview");
        assert!(!length_may_do(-30_001, true) && !length_may_do(-30_001, false));
        // nothing that is left out could have been a true copy
        let m = Match { distance: 0.01, at_s: 48.0, bass_db: 0.0, presence_db: 0.0, treble_db: 0.0, top_khz: 0 };
        for l in (-90_000..200_000).step_by(500) { for d in [true, false] { assert!(length_may_do(l, d) || lead_ms(&m, l, d.then_some(DEEZER_START_MS)).is_none(), "{l}"); } }
    }

    #[test]
    fn the_first_place_to_listen_is_known_when_the_size_is() {
        let c = |url: &str, ms, bytes| Cand { title: String::new(), author: String::new(), duration_ms: ms, preview_only: false, url: url.into(), doubtful: false, speed: 1.0, bytes, low: 0, hope: 0, cover: false };
        let (sc, au, ia) = ("https://soundcloud.com/a/b", format!("{AUDIUS_API}/tracks/x/stream"), format!("{}x/y.mp3", archive::FILES));
        let n = near(&c(&ia, 200_000, 4_000_000), true, 1_000).unwrap();
        assert_eq!((n.from_s, n.byte, n.size), (36.0, 720_000, 4_000_000));
        assert_eq!(near(&c(&au, 200_000, 0), true, 0).unwrap().size, 8_000_000);
        assert!(near(&c(sc, 200_000, 0), true, 0).is_none() && near(&c(&ia, 200_000, 0), true, 0).is_none(), "size not known");
        assert!(near(&c(&ia, 200_000, 4_000_000), false, 0).is_none(), "Apple's previews begin anywhere");
        assert!(near(&c(&ia, 200_000, 4_000_000), true, 40_000).is_none(), "the place itself is wanted");
        assert!(near(&c(&ia, 60_000, 1_000_000), true, 0).is_none());
    }

    #[test]
    fn what_was_heard_counts_more_than_what_the_file_says() {
        let c = Cand { title: String::new(), author: String::new(), duration_ms: 0, preview_only: false, url: String::new(), doubtful: false, speed: 1.0, bytes: 0, low: 1, hope: 0, cover: false };
        let m = |top_khz| Match { distance: 0.01, at_s: 48.0, bass_db: 0.0, presence_db: 0.0, treble_db: 0.0, top_khz };
        assert_eq!([0, 20, 19, 18, 17, 16, 15, 14].map(|k| grade(&m(k), &c)), [1, 0, 0, 1, 1, 2, 2, 3]);
    }

    #[test]
    fn the_albums_of_a_song_are_its_own() {
        let t = |title: &str, artist: &str, album: &str, s| serde_json::json!({"title": title, "artist": {"name": artist}, "album": {"title": album}, "duration": s});
        let found = serde_json::json!([t("Mercy", "Shawn Mendes", "Illuminate (Deluxe)", 208), t("Mercy", "Shawn Mendes", "Illuminate", 209), t("Mercy", "Shawn Mendes", "Mercy", 208), t("Mercy", "Party Hits", "Karaoke 1", 208),
            t("Mercy (Acoustic)", "Shawn Mendes", "Rarities", 240), t("Mercy", "Shawn Mendes", "Best of", 207), {"title": "Mercy"}]);
        let l = Listed { artist: "Shawn Mendes".into(), title: "Mercy".into(), len_ms: 208_000, preview: String::new(), albums: Vec::new() };
        assert_eq!(albums_of(&l, &found), ["Illuminate", "Best of"]);
        assert!(albums_of(&l, &serde_json::Value::Null).is_empty());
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
