//! Finds a playable audio source for a metadata-only track (title, artist, length), at the moment it is played.
//! By name: SoundCloud (several search phrasings) -> Audius (free, full tracks; can be turned off).
//! By sound (soundcheck.rs, AW_SOUND_CHECK): names cannot tell a cover from the song, so the best candidates of both are
//! compared with the official preview, and a true copy replaces the match by name. That runs on threads of its own, all
//! searches and all uploads at once (contest.rs); the player waits for it, two seconds as a rule and eight at most, and it
//! starts early for a loaded track and for the next one of a playlist. When no sound was compared in time, or on a small host,
//! what is known of the uploads decides (`hope`).
//! Runs on the producer thread (blocking). A match is reused, also after a restart (matchfile.rs), until it is old or cannot be
//! opened. Misses are remembered for a few minutes so a
//! retry storm (the same unavailable song asked again and again) does not hammer SoundCloud and Audius.
use aw_engine::say;
use super::{archive, contest::{Contest, Patience, Rules, Search}, matchfile, soundcheck::{self, Found, Listed, Mode, Verdict}, util, youtubemusic, ytdirect};
use aw_engine::{cpushare, sources::{shortcut, slimjson, soundcloud::{self as sc, ScTrack}}};
use base64::{engine::general_purpose::STANDARD_NO_PAD as B64, Engine};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}, Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

pub const PREFIX: &str = "aw-resolve:";
static CACHE: Mutex<Option<HashMap<String, Hit>>> = Mutex::new(None);
static MISSES: Mutex<Option<HashMap<String, Miss>>> = Mutex::new(None);

/// a track that was not found by its name
struct Miss {
    at: Instant,
    why: String,
    /// nothing was found by its sound either, in no source: that need not be tried again until then
    heard_until: Option<Instant>,
    /// uploads that may be the song all the same, for the comparison by sound
    cands: Vec<Cand>,
}

/// a match in the cache
pub(super) struct Hit {
    pub at: SystemTime,
    pub url: String,
    /// None: only matched by name so far
    pub sound: Option<Verdict>,
    /// what else could be the song, kept until the sound is compared
    pub cands: Vec<Cand>,
}

impl Hit {
    pub fn fresh(&self) -> bool {
        let ttl = match self.sound {
            Some(Verdict::TrueCopy) => COPY_TTL,
            Some(_) => OTHER_TTL,
            None => NAME_TTL,
        };
        self.at.elapsed().map_or(true, |age| age < ttl)
    }
}

/// What the caches know a track by. Not the token itself: that can carry a last-resort URL, and Deezer signs its links
/// anew at every load, so the same song would never be found again.
fn key_of(token: &str) -> String {
    decode_token(token).map_or_else(|_| token.to_string(), |w| [w.src, w.title, w.author, w.len_ms.to_string()].join("\t"))
}

fn cache_put(token: &str, hit: Hit) {
    let Ok(mut g) = CACHE.lock() else { return };
    let m = g.get_or_insert_with(HashMap::new);
    if m.len() >= CACHE_MAX { m.retain(|_, h| h.fresh()); }
    if m.len() >= CACHE_MAX {
        let mut ages: Vec<SystemTime> = m.values().map(|h| h.at).collect();
        ages.sort_unstable();
        let old = ages[ages.len() / 4];
        m.retain(|_, h| h.at > old);
    }
    let key = key_of(token);
    // a slow search by name must not replace what the sound has settled
    if hit.sound.is_none() && m.get(&key).is_some_and(|h| h.fresh() && h.sound.is_some()) { return; }
    m.insert(key, hit);
    drop(g);
    save_soon();
}

/// how long a match is reused: a true copy cannot get better, for the others a better upload may appear
const COPY_TTL: Duration = Duration::from_secs(30 * 86_400);
const OTHER_TTL: Duration = Duration::from_secs(2 * 86_400);
const NAME_TTL: Duration = Duration::from_secs(86_400);
/// The Internet Archive did not answer: the track is compared again after this.
const ARCHIVE_AGAIN: Duration = Duration::from_secs(3600);
/// changes are collected this long before the file is written
const SAVE_DELAY: Duration = Duration::from_secs(60);
/// how long a "no match" answer is remembered
const MISS_TTL: Duration = Duration::from_secs(300);
/// the same when some source did not answer
const MISS_TTL_UNSURE: Duration = Duration::from_secs(30);
/// stop trying new searches after this long (the player is waiting for audio)
const BUDGET: Duration = Duration::from_secs(8);
/// the next phrasing is asked for when the one before has no answer after this
const APART: Duration = Duration::from_millis(120);
/// minimum score (title 40, artist 25, length up to 30): Audius (more remixes / bootlegs) is stricter
const MIN_SC: i32 = 50;
const MIN_AUDIUS: i32 = 55;
/// results read per search: famous songs have dozens of remixes in front of the plain upload (still one request)
const SEARCH_RESULTS: usize = 100;
/// title, artist and length agree: take it without trying other phrasings
const SURE: i32 = 90;
/// the song's name and the artist agree, and nothing else is named
const SAME_SONG: i32 = 65;

pub(super) const AUDIUS_API: &str = "https://api.audius.co/v1";
/// It answers in 0.4 to 1.5 s, or not at all. Uploads at another speed and covers are only heard when it has.
const AUDIUS_LATE: Duration = Duration::from_millis(1200);
const AUDIUS_MOST: Duration = Duration::from_secs(3);
const AUDIUS_APP: &str = "AnyaWave";
/// matches kept in memory (several long playlists fit)
const CACHE_MAX: usize = 5000;

/// AW_AUDIO_FALLBACK=off | none | 0 | false turns the Audius fallback off (default: on)
fn fallback_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("AW_AUDIO_FALLBACK") {
        Ok(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "none" | "0" | "false" | "no"),
        Err(_) => true,
    })
}

/// one line for the start-up log
pub fn describe() -> String {
    let from = if fallback_enabled() { "SoundCloud and Audius (AW_AUDIO_FALLBACK=off to disable)" } else { "SoundCloud only (Audius fallback is off)" };
    let from = if archive::on() && soundcheck::mode() != Mode::Off { format!("{from}, then the Internet Archive (AW_ARCHIVE=off to disable)") } else { from.to_string() };
    let sound = match soundcheck::mode() {
        Mode::Off => "by name only (AW_SOUND_CHECK=off)",
        Mode::On => "compared with the official preview (AW_SOUND_CHECK=off to disable)",
        Mode::Strict => "only true copies of the official preview (AW_SOUND_CHECK=strict)",
    };
    format!("{from}, {sound}")
}

/// hidden play URL stored inside the track
pub fn play_url(src: &str, title: &str, author: &str, len_ms: u64) -> String {
    play_url_with_fallback(src, title, author, len_ms, None)
}

/// Same, plus an optional last-resort URL (for example a 30 s preview). It is used ONLY when no full-length match
/// can be found, and its result is never cached, so a later play still tries to find the full track.
pub fn play_url_with_fallback(src: &str, title: &str, author: &str, len_ms: u64, fallback: Option<&str>) -> String {
    let mut j = json!({"s": src, "t": title, "a": author, "d": len_ms});
    if let Some(f) = fallback { j["f"] = json!(f); }
    format!("{PREFIX}{}", B64.encode(j.to_string()))
}

/// Same as `play_url`, plus the service's own preview of this very track.
pub fn play_url_with_preview(src: &str, title: &str, author: &str, len_ms: u64, preview: Option<&str>) -> String {
    let mut j = json!({"s": src, "t": title, "a": author, "d": len_ms});
    if let Some(p) = preview.filter(|p| soundcheck::is_preview(p)) { j["p"] = json!(p); }
    format!("{PREFIX}{}", B64.encode(j.to_string()))
}

/// the last-resort URL stored in a token, if any (http / https only)
fn fallback_of(token: &str) -> Option<String> {
    let bytes = B64.decode(token).ok()?;
    let j: Value = serde_json::from_slice(&bytes).ok()?;
    j["f"].as_str().filter(|u| u.starts_with("https://") || u.starts_with("http://")).map(|s| s.to_string())
}

/// engine hook: Some(..) when `u` is one of our tokens, None for every other URL
pub fn resolve_play_url(u: &str) -> Option<Result<String, String>> {
    let token = u.strip_prefix(PREFIX)?;
    let (found, sure) = if soundcheck::mode() == Mode::Off { let r = resolve_core(u)?; (r.clone(), r.is_ok()) } else { by_sound(token) };
    if !sure { if let Some(url) = on_youtube(token, found.is_ok()) { return Some(Ok(url)); } }
    match found {
        Ok(url) => Some(Ok(url)),
        Err(e) => match fallback_of(token) {
            Some(f) => {
                tracing::info!(icon = "🔎", easy = %say!(en: "The full song was not found, a short preview plays instead", th: "ไม่เจอเพลงเต็ม จะเล่นตัวอย่างสั้นแทน", es: "No se encontró la canción completa, suena un fragmento"), "resolve: no full-length match found, playing the last-resort URL instead");
                Some(Ok(f))
            }
            None => Some(Err(e)),
        },
    }
}

fn resolve_core(u: &str) -> Option<Result<String, String>> {
    Some(by_name(u.strip_prefix(PREFIX)?, &|_| {}))
}

/// The match by name. `tell` gets the uploads worth comparing by sound, as soon as each search has its answer.
fn by_name(rest: &str, tell: &dyn Fn(&[Cand])) -> Result<String, String> {
    let key = key_of(rest);
    if let Ok(g) = CACHE.lock() {
        if let Some(h) = g.as_ref().and_then(|m| m.get(&key)).filter(|h| h.fresh()) {
            tell(&h.cands);
            return Ok(h.url.clone());
        }
    }
    if let Ok(g) = MISSES.lock() {
        if let Some(m) = g.as_ref().and_then(|m| m.get(&key)).filter(|m| m.at.elapsed() < MISS_TTL) { tell(&m.cands); return Err(m.why.clone()); }
    }
    let mut cands = Vec::new();
    let r = decode_and_find(rest, &mut cands, tell);
    match &r {
        // a stand-in found while SoundCloud was not answering: look again next time
        Ok((_, false)) => {}
        Ok((url, true)) => {
            let keep = if soundcheck::mode() == Mode::Off { Vec::new() } else { cands };
            cache_put(rest, Hit { at: SystemTime::now(), url: url.clone(), sound: None, cands: keep });
        }
        Err((msg, cacheable)) => {
            if *cacheable {
                if let Ok(mut g) = MISSES.lock() {
                    let m = g.get_or_insert_with(HashMap::new);
                    if m.len() >= 500 { m.retain(|_, m| m.at.elapsed() < MISS_TTL); }
                    if m.len() >= 500 { m.clear(); }
                    m.insert(key, Miss { at: Instant::now(), why: msg.clone(), heard_until: None, cands });
                }
            }
        }
    }
    r.map(|(url, _)| url).map_err(|(m, _)| m)
}

// ------------------------------------------------------------------ matching by sound
/// How long a player waits for the comparison. After that the best so far plays, and the comparison finishes for the next
/// time. The right song a few seconds later is better than another one at once. Opening the audio takes another moment, and
/// a player that is silent for 10 s counts as stuck.
const PATIENCE: Patience = Patience { for_the_best: Duration::from_millis(1000), for_the_recording: Duration::from_millis(2500), for_a_respeeded_one: Duration::from_secs(4), for_a_copy: Duration::from_millis(6500),
    for_a_likely_one: Duration::from_millis(600), for_a_hopeful_one: Duration::from_secs(8), at_all: Duration::from_secs(8), for_each: Duration::from_secs(3) };
/// strict mode would rather wait than play another version
const PATIENCE_STRICT: Duration = Duration::from_secs(12);
/// A small host may need a quarter of a minute to listen to one upload. So it goes by what is known of an upload, when that
/// says enough. It needs longer to open the audio too.
const PATIENCE_SMALL: Patience = Patience { for_a_likely_one: Duration::from_millis(1300), for_a_hopeful_one: Duration::from_secs(5), at_all: Duration::from_secs(7), for_each: Duration::from_secs(7), ..PATIENCE };
fn patience() -> Patience {
    let all = |d| Patience { for_the_best: d, for_the_recording: d, for_a_respeeded_one: d, for_a_copy: d, for_a_likely_one: d, for_a_hopeful_one: d, at_all: d, for_each: d };
    if soundcheck::mode() == Mode::Strict { return all(PATIENCE_STRICT); }
    if cpushare::small() { PATIENCE_SMALL } else { PATIENCE }
}
/// comparisons at once, and how many of them may be for tracks nobody waits for
const SOUND_JOBS: usize = 6;
const SOUND_JOBS_AHEAD: usize = 4;
const SOUND_JOBS_AHEAD_SMALL: usize = 1;
fn jobs_ahead() -> usize { if cpushare::thrifty() { SOUND_JOBS_AHEAD_SMALL } else { SOUND_JOBS_AHEAD } }
/// So many tracks after the one that plays are compared at once: who skips does it several times in a row.
const NEXT_TRACKS: usize = 5;
/// with more than this many comparisons running each gets fewer listeners
const FEW_JOBS: usize = 2;
/// On a small host: the next track of a playlist is compared this long after the one before it was opened, when that one has its
/// audio. Others begin as soon as it is known what plays.
const NEXT_DELAY: Duration = Duration::from_secs(8);

/// what is being compared, by key
static RUNNING: Mutex<Option<HashMap<String, Arc<Contest>>>> = Mutex::new(None);
/// players that wait for their answer just now
static PLAYERS_WAIT: AtomicUsize = AtomicUsize::new(0);
/// playlist order: hash of a track -> the token after it
static FOLLOWS: Mutex<Option<HashMap<u64, String>>> = Mutex::new(None);

/// takes the track out of RUNNING and wakes who waits, also when the comparison panics
struct Running(String, Arc<Contest>);

impl Running {
    /// None: enough others are being compared. The flag says whether this one is already.
    fn start(token: &str, max: usize, hurried: bool) -> Option<(Result<Self, Arc<Contest>>, bool)> {
        let mut g = RUNNING.lock().ok()?;
        let m = g.get_or_insert_with(HashMap::new);
        let (key, few) = (key_of(token), m.len() <= FEW_JOBS);
        if let Some(c) = m.get(&key) { return Some((Err(c.clone()), few)); }
        if m.len() >= max { return None; }
        // a small machine has no time for uploads that may not be needed
        let opener = if cpushare::small() { None } else { Some(soundcheck::open_ahead as fn(&str)) };
        let c = Contest::new(soundcheck::hear, opener, soundcheck::listeners(hurried && few), soundcheck::budget());
        if hurried { c.hurry(0); }
        m.insert(key.clone(), c.clone());
        Some((Ok(Self(key, c)), few))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(m) = RUNNING.lock().unwrap_or_else(|p| p.into_inner()).as_mut() { m.remove(&self.0); }
        self.1.publish();
    }
}

fn verdict(token: &str) -> Option<(String, Verdict)> {
    let g = CACHE.lock().ok()?;
    let h = g.as_ref()?.get(&key_of(token)).filter(|h| h.fresh())?;
    Some((h.url.clone(), h.sound?))
}

/// not found by its name, and a comparison by sound has found nothing either
fn missed(token: &str) -> bool {
    MISSES.lock().is_ok_and(|g| g.as_ref().is_some_and(|m| m.get(&key_of(token)).is_some_and(|m| m.heard_until.is_some_and(|t| Instant::now() < t))))
}

/// The comparison is over and there is nothing to play. `sure`: every source has answered.
fn nothing_heard(token: &str, sure: bool) {
    let Ok(mut g) = MISSES.lock() else { return };
    if let Some(m) = g.as_mut().and_then(|m| m.get_mut(&key_of(token))) { m.heard_until = Some(Instant::now() + if sure { MISS_TTL } else { MISS_TTL_UNSURE }); }
}

/// The comparison for `token`, a new one or the one that is running. None: no room for another one.
/// `hurried`: a player waits for it.
fn comparison(token: &str, max: usize, hurried: bool) -> Option<Arc<Contest>> {
    let run = match Running::start(token, max, hurried)? {
        (Ok(run), _) => run,
        (Err(running), few) => {
            if hurried { running.hurry(soundcheck::listeners(few)); }
            return Some(running);
        }
    };
    let contest = run.1.clone();
    let (search, by, asked) = (contest.search(), contest.clone(), token.to_string());
    let named = std::thread::Builder::new().name("aw-search".to_string()).spawn(move || {
        if !hurried { soundcheck::be_nice(); }
        // whoever waits for the name must get an answer, also after a panic
        struct Answer(Arc<Contest>, Option<Result<String, String>>);
        impl Drop for Answer { fn drop(&mut self) { self.0.set_named(self.1.take().unwrap_or_else(|| Err("resolve: the search ended early".to_string()))); } }
        let mut answer = Answer(by, None);
        answer.1 = Some(by_name(&asked, &|cands| search.offer(cands)));
        drop(answer);
        search.done();
    });
    if named.is_err() { return None; }
    let token = token.to_string();
    std::thread::Builder::new().name("aw-sound".to_string()).spawn(move || { compare_sound(run, &token); prepare_waiting(); open_if_soon(&token); }).ok()?;
    Some(contest)
}

/// Audius: artist and song, then the song alone (many uploads leave the artist out), both at the same time.
fn search_audius(contest: &Arc<Contest>, pairs: &Arc<Vec<(String, String)>>, full: &str, len_ms: u64) {
    if !fallback_enabled() { return; }
    let found: Arc<Mutex<Vec<Cand>>> = Arc::default();
    let searches: Vec<(String, Search)> = queries(pairs).into_iter().take(2).map(|q| (q, contest.search())).collect();
    for (q, search) in searches {
        let (found, pairs, full) = (found.clone(), pairs.clone(), full.to_string());
        let _ = std::thread::Builder::new().name("aw-audius".to_string()).spawn(move || {
            soundcheck::be_nice();
            match audius_search(&q) {
                Ok(v) => {
                    let mut all = found.lock().unwrap_or_else(|p| p.into_inner());
                    for c in v { if !all.iter().any(|f| f.url == c.url) { all.push(c); } }
                    search.offer(&ranked(&all, &pairs, &full, len_ms, FROM_AUDIUS));
                    drop(all);
                    search.done();
                }
                Err(e) => tracing::debug!("resolve: audius search failed: {e}"),
            }
        });
    }
}

/// The Internet Archive, when it is needed: at once if a player waits, else after everything else has been heard in vain.
/// `albums`: look for these, and for the song in them; None: for the song by its name.
fn search_archive(contest: &Arc<Contest>, albums: Option<Vec<String>>, pairs: &Arc<Vec<(String, String)>>, full: &str, len_ms: u64) {
    static JOBS: AtomicUsize = AtomicUsize::new(0);
    struct Job;
    impl Drop for Job { fn drop(&mut self) { JOBS.fetch_sub(1, Relaxed); } }
    if !archive::on() || albums.as_ref().is_some_and(|a| a.is_empty()) { return; }
    let (search, contest, pairs, full) = (contest.extra_search(), contest.clone(), pairs.clone(), full.to_string());
    let _ = std::thread::Builder::new().name("aw-archive".to_string()).spawn(move || {
        soundcheck::be_nice();
        let Some((artist, song)) = pairs.first() else { return search.done() };
        if !contest.needs_more() { return search.done(); }
        let before = JOBS.fetch_add(1, Relaxed);
        let _job = Job;
        if before >= ARCHIVE_JOBS { return; }
        let offered: Mutex<HashSet<String>> = Mutex::default();
        let found = archive::search(artist, song, albums.as_deref().map_or(archive::Ask::Song, archive::Ask::Albums), &|files| {
            let mut o = offered.lock().unwrap_or_else(|p| p.into_inner());
            let new: Vec<Cand> = ranked(files, &pairs, &full, contest.len_ms().unwrap_or(len_ms), FROM_ARCHIVE).into_iter().filter(|c| !o.contains(&c.url)).take(ARCHIVE_FILES - o.len().min(ARCHIVE_FILES)).collect();
            o.extend(new.iter().map(|c| c.url.clone()));
            search.offer(&new);
            !contest.over()
        });
        match found {
            Ok(()) => search.done(),
            Err(e) => tracing::debug!("resolve: \"{song}\": the Internet Archive: {e}"),
        }
    });
}

fn compare_sound(run: Running, token: &str) {
    soundcheck::be_nice();
    let contest = run.1.clone();
    let Ok(want) = wanted(token) else { return };
    let (pairs, full) = (Arc::new(want.pairs()), want.full());
    search_audius(&contest, &pairs, &full, want.len_ms);
    search_archive(&contest, None, &pairs, &full, want.len_ms);
    let settle = |url: String, sound, at| cache_put(token, Hit { at, url, sound: Some(sound), cands: Vec::new() });
    let video = (of_video(&want.src) && want.listed.is_none()).then_some((want.title.as_str(), want.author.as_str()));
    // all the time of a small host for the searches: a player that waits needs their answers first
    if cpushare::small() { contest.searched(); }
    let reference = match soundcheck::reference(&pairs, &full, want.len_ms, video, want.listed.as_ref(), want.preview.as_deref()) {
        Ok(Some(r)) => r,
        // without a match by name the track stays a miss
        Ok(None) => { match contest.named() { Ok(url) => settle(url, Verdict::NoPreview, SystemTime::now()), Err(_) => nothing_heard(token, true) } return }
        // a network problem says nothing about the song: compare again next time
        Err(e) => { tracing::debug!("resolve: no preview to compare \"{}\" with: {e}", want.title); return nothing_heard(token, false) }
    };
    let rules = Arc::new(Rules { len_ms: reference.song_ms.filter(|_| video.is_some()).unwrap_or(want.len_ms), reference });
    contest.begin(rules.clone());
    search_archive(&contest, Some(rules.reference.albums.clone()), &pairs, &full, rules.len_ms);
    let o = contest.outcome();
    let copy = |c: Found| {
        let from = if c.lead_ms > 0 { format!(", the song begins at {:.1} s", c.lead_ms as f32 / 1000.0) } else { String::new() };
        let place = if c.url.starts_with(archive::FILES) { " in the Internet Archive" } else { "" };
        tracing::info!(icon = "✅", easy = %say!(en: "\"{t}\": found the original (\"{f}\")", th: "\"{t}\": เจอต้นฉบับแล้ว (\"{f}\")", es: "\"{t}\": se encontró la original (\"{f}\")", t = want.title, f = c.title), "resolve: \"{}\": true copy \"{}\"{place} (difference {:.2}{from})", want.title, c.title, c.distance);
        // one at the right speed may be where nobody answered
        let again = c.respeeded && (o.unsure || o.extra_unsure);
        settle(c.url, Verdict::TrueCopy, SystemTime::now() - if again { COPY_TTL - ARCHIVE_AGAIN } else { Duration::ZERO });
    };
    if let Some(c) = o.copy.clone() { return copy(c); }
    if o.unsure {
        if contest.best_heard().is_none() && contest.likeliest().is_none() && contest.version().is_none() { nothing_heard(token, false); }
        return;
    }
    tracing::info!(icon = "🔎", easy = %say!(en: "\"{t}\": listened to {n} uploads, none is surely the original", th: "\"{t}\": ลองฟังแล้ว {n} ไฟล์ ยังไม่เจอต้นฉบับที่แน่ใจ", es: "\"{t}\": se escucharon {n} archivos, ninguno es con seguridad la original", t = want.title, n = o.heard), "resolve: \"{}\": none of {} uploads is a true copy", want.title, o.heard);
    if let Some(n) = &o.near { tracing::info!(easy = "", "resolve: \"{}\": \"{}\" is close (difference {:.2})", want.title, n.title, n.distance); }
    let other = o.near.map(|n| n.url).or_else(|| contest.likeliest().map(|c| c.url)).or_else(|| contest.version().map(|v| v.url)).or_else(|| contest.named().ok());
    // without an answer of the archive it is asked again before long
    let at = SystemTime::now() - if o.extra_unsure { OTHER_TTL - ARCHIVE_AGAIN } else { Duration::ZERO };
    match other { Some(url) => settle(url, Verdict::NoTrueCopy, at), None => nothing_heard(token, !o.extra_unsure) }
}

/// The song's own audio on YouTube, for what was found nowhere else. Only with AW_YOUTUBE_DIRECT, while its quota lasts.
/// `other`: something else could be played, so it is not worth a long wait.
fn on_youtube(token: &str, other: bool) -> Option<String> {
    static IDS: Mutex<Option<HashMap<u64, Option<String>>>> = Mutex::new(None);
    if !ytdirect::ready() { return None; }
    let w = decode_token(token).ok()?;
    // a track of YouTube itself was asked for before it came here
    if of_video(&w.src) || w.src == "youtubemusic" { return None; }
    let key = hash_of(token);
    let known = IDS.lock().ok()?.as_ref().and_then(|m| m.get(&key).cloned());
    let id = match known {
        Some(id) => id?,
        None => {
            let id = youtubemusic::audio_of(&w.title, &w.author, &w.pairs(), &w.full(), w.len_ms).map_err(|e| tracing::debug!("resolve: \"{}\": {e}", w.title)).ok()?;
            let mut g = IDS.lock().ok()?;
            let m = g.get_or_insert_with(HashMap::new);
            if m.len() >= CACHE_MAX { m.clear(); }
            m.insert(key, id.clone());
            drop(g);
            if id.is_none() { tracing::info!(easy = "", "resolve: \"{}\" by {} is not on YouTube Music either", w.title, w.author); }
            id?
        }
    };
    // the comparison went on meanwhile
    if let Some((url, Verdict::TrueCopy)) = verdict(token) { return Some(url); }
    ytdirect::play(&id, &mut || other)
}

/// Play time: the true copy if it is known or found in time, else the match by name. false: that may be another version,
/// or there is nothing.
fn by_sound(token: &str) -> (Result<String, String>, bool) {
    if cpushare::thrifty() { prepare_next(token); }
    /// whatever the answer is, the tracks after this one are next
    struct Then<'a>(&'a str);
    impl Drop for Then<'_> { fn drop(&mut self) { PLAYERS_WAIT.fetch_sub(1, Relaxed); if !cpushare::thrifty() { prepare_following(self.0); } } }
    PLAYERS_WAIT.fetch_add(1, Relaxed);
    let _then = Then(token);
    let t0 = Instant::now();
    let strict = soundcheck::mode() == Mode::Strict;
    let answer = |url: String, v: Verdict| {
        if strict && v == Verdict::NoTrueCopy { Err("resolve: only other versions of this song were found (AW_SOUND_CHECK=strict)".to_string()) } else { Ok(url) }
    };
    let named = || { let r = by_name(token, &|_| {}); let found = r.is_ok(); (r, found) };
    if let Some((url, v)) = verdict(token) { return (answer(url, v), v != Verdict::NoTrueCopy); }
    if missed(token) { return named(); }
    // no room for a comparison: then by name
    let Some(contest) = comparison(token, SOUND_JOBS, true) else { return named() };
    if let Some(f) = contest.best_in_time(t0, patience()).filter(|f| f.copy || !strict) {
        tracing::info!(easy = "", "resolve: \"{}\" plays after {:.1} s, the comparison goes on for the next time", f.title, t0.elapsed().as_secs_f32());
        return (Ok(f.url), f.copy);
    }
    match verdict(token) {
        Some((url, v)) => (answer(url, v), v != Verdict::NoTrueCopy),
        // it ended without one: what could be heard says more than a name, and so does where an upload is from
        None => match contest.best_heard().filter(|f| f.copy || !strict) {
            Some(f) => (Ok(f.url), f.copy),
            None => match contest.likeliest().filter(|_| !strict) {
                Some(c) => {
                    tracing::info!(easy = "", "resolve: \"{}\" plays unheard after {:.1} s, the comparison goes on for the next time", c.title, t0.elapsed().as_secs_f32());
                    (Ok(c.url), false)
                }
                None => (contest.version().filter(|_| !strict).map_or_else(|| contest.named(), |v| Ok(v.url)), false),
            },
        },
    }
}

/// Tracks to compare as soon as the ones before them are done: songs are often asked for faster than that.
static WAITING: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
const WAITING_MAX: usize = 50;

/// Compare this play URL in the background, so that playing it needs no wait. Never blocks.
pub fn prepare(url: &str) {
    let Some(token) = url.find(PREFIX).map(|i| url[i + PREFIX.len()..].to_string()) else { return };
    if soundcheck::mode() == Mode::Off || !looks_ahead() || missed(&token) || verdict(&token).is_some() { return; }
    let busy = PLAYERS_WAIT.load(Relaxed) > 0 && !cpushare::thrifty();
    if !busy && comparison(&token, jobs_ahead(), false).is_some() { return; }
    let mut w = WAITING.lock().unwrap_or_else(|p| p.into_inner());
    if w.len() < WAITING_MAX && !w.contains(&token) { w.push_back(token); }
    drop(w);
    // the last one may have ended just before this one was in line
    prepare_waiting();
}

/// Somebody searched: the first result is what is mostly played. Only the last few searches count, many are never played.
static GUESSED: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
const GUESSED_MAX: usize = 3;

/// Like `prepare`, for a track that may be asked for. It comes after all that surely will be.
pub fn guess(url: &str) {
    let Some(token) = url.find(PREFIX).map(|i| url[i + PREFIX.len()..].to_string()) else { return };
    if soundcheck::mode() == Mode::Off || !looks_ahead() || cpushare::thrifty() || missed(&token) || verdict(&token).is_some() { return; }
    {
        let mut g = GUESSED.lock().unwrap_or_else(|p| p.into_inner());
        g.retain(|t| *t != token);
        g.push_front(token);
        g.truncate(GUESSED_MAX);
    }
    prepare_waiting();
}

/// Starts the comparison of the tracks in line, as long as there is room. Each one that ends asks for the next.
fn prepare_waiting() {
    loop {
        // not while a player waits: it needs the whole line, and asks for this when it has its answer
        if PLAYERS_WAIT.load(Relaxed) > 0 && !cpushare::thrifty() { return; }
        let (token, line) = match WAITING.lock().unwrap_or_else(|p| p.into_inner()).pop_front() {
            Some(t) => (t, &WAITING),
            None => match GUESSED.lock().unwrap_or_else(|p| p.into_inner()).pop_front() { Some(t) => (t, &GUESSED), None => return },
        };
        // played or compared meanwhile
        if missed(&token) || verdict(&token).is_some() { continue; }
        if comparison(&token, jobs_ahead(), false).is_none() { line.lock().unwrap_or_else(|p| p.into_inner()).push_front(token); return; }
    }
}

/// the tracks that come after this one in its playlist, the next one first
fn following(token: &str, n: usize) -> Vec<String> {
    let Ok(g) = FOLLOWS.lock() else { return Vec::new() };
    let Some(m) = g.as_ref() else { return Vec::new() };
    let (mut out, mut at): (Vec<String>, _) = (Vec::new(), hash_of(token));
    while let Some(t) = m.get(&at).filter(|t| out.len() < n && !out.contains(t)) { at = hash_of(t); out.push(t.clone()); }
    out
}

/// tracks that are played next, by key: their files are opened as soon as it is known which
static SOON: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
/// so many of them for one that plays, and for all rooms
const SOON_EACH: usize = 3;
const SOON_MAX: usize = 32;

/// Opens the file of this track, if it is one of the next and known. Blocking.
fn open_if_soon(token: &str) {
    let key = key_of(token);
    if !SOON.lock().unwrap_or_else(|p| p.into_inner()).contains(&key) { return; }
    if let Some((url, _)) = verdict(token) { aw_engine::sources::get_ready(&url, true); }
}

/// This track has its audio, or there is none: the next ones come before all others in line.
fn prepare_following(token: &str) {
    if !looks_ahead() { return; }
    let next = following(token, NEXT_TRACKS);
    let soon: Vec<String> = next.iter().take(SOON_EACH).cloned().collect();
    if !next.is_empty() {
        let mut s = SOON.lock().unwrap_or_else(|p| p.into_inner());
        for k in soon.iter().map(|t| key_of(t)) { s.retain(|o| *o != k); s.push_back(k); }
        while s.len() > SOON_MAX { s.pop_front(); }
        drop(s);
        let mut w = WAITING.lock().unwrap_or_else(|p| p.into_inner());
        w.retain(|t| !next.contains(t));
        for t in next.into_iter().rev() { w.push_front(t); }
        w.truncate(WAITING_MAX);
    }
    // not on the thread of the player
    let _ = std::thread::Builder::new().name("aw-sound-next".to_string()).spawn(move || { prepare_waiting(); for t in &soon { open_if_soon(t); } });
}

fn hash_of(token: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key_of(token).hash(&mut h);
    h.finish()
}

/// A playlist was loaded: compare its first track now and remember the order for the rest.
pub fn prepare_list(urls: &[String]) {
    if soundcheck::mode() == Mode::Off || !looks_ahead() { return; }
    let tokens: Vec<&str> = urls.iter().filter_map(|u| u.find(PREFIX).map(|i| &u[i + PREFIX.len()..])).collect();
    if let Ok(mut g) = FOLLOWS.lock() {
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() + tokens.len() > CACHE_MAX { m.clear(); }
        for w in tokens.windows(2).take(CACHE_MAX) { m.insert(hash_of(w[0]), w[1].to_string()); }
    }
    if let Some(u) = urls.first() { prepare(u); }
}

fn prepare_next(token: &str) {
    let Some(next) = following(token, 1).pop() else { return };
    let _ = std::thread::Builder::new().name("aw-sound-next".to_string()).spawn(move || {
        std::thread::sleep(NEXT_DELAY);
        prepare(&format!("{PREFIX}{next}"));
    });
}

/// engine hook: the audio matched for `u` could not be opened (deleted, made private, ...), so search again next time
pub fn forget(u: &str) {
    // it was YouTube's own address that failed: the match is not to blame
    if super::ytdirect::forget(u) { return; }
    let Some(token) = u.find(PREFIX).map(|i| &u[i + PREFIX.len()..]) else { return };
    let gone = CACHE.lock().is_ok_and(|mut g| g.as_mut().is_some_and(|m| m.remove(&key_of(token)).is_some()));
    if gone { save_soon(); }
}

// ------------------------------------------------------------------ the matches on disk
/// set once by `open_file`; without it (tests, AW_MATCH_FILE=off) nothing is written
static FILE: OnceLock<PathBuf> = OnceLock::new();
/// a save is on its way
static SAVING: AtomicBool = AtomicBool::new(false);

/// settings that change what is found
fn file_settings() -> String {
    // the max mode looks for better copies than the others are content with
    let max = if aw_engine::cpushare::max() { " max" } else { "" };
    format!("sound={} audius={} archive={}{max}", soundcheck::mode() != Mode::Off, fallback_enabled(), archive::on())
}

/// Reads the matches of the last run and keeps the file up to date from now on. The text is for the start-up log.
pub fn open_file() -> Result<String, String> {
    let Some(path) = matchfile::path() else { return Ok("in memory only (AW_MATCH_FILE=off)".into()) };
    let shown = path.display().to_string();
    let old = matchfile::read(&path).and_then(|t| t.map_or(Ok(HashMap::new()), |t| matchfile::from_text(&t, &file_settings())));
    let (known, trouble) = match old { Ok(m) => (m, None), Err(e) => (HashMap::new(), Some(e)) };
    // said once here, not at every save: a container often may not write to its folder
    let writable = matchfile::write(&path, &matchfile::to_text(&known, &file_settings()));
    let n = known.len();
    if let Ok(mut g) = CACHE.lock() { g.get_or_insert_with(HashMap::new).extend(known); }
    if let Err(e) = writable { return Err(format!("{shown} cannot be written ({e}), kept in memory only")); }
    let _ = FILE.set(path);
    match trouble {
        Some(e) => Err(format!("{shown}: {e}, starting with an empty list")),
        None => Ok(format!("{shown}, {n} known (AW_MATCH_FILE=off to disable)")),
    }
}

fn save_soon() {
    if FILE.get().is_none() || SAVING.swap(true, Relaxed) { return; }
    let started = std::thread::Builder::new().name("aw-matches".to_string()).spawn(|| {
        std::thread::sleep(SAVE_DELAY);
        save_now();
    });
    if started.is_err() { SAVING.store(false, Relaxed); }
}

/// Writes the matches if there are new ones. Also called when the server stops.
pub fn save_now() {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|p| p.into_inner());
    // cleared first: a match that comes in from here on starts the next save
    let (Some(path), true) = (FILE.get(), SAVING.swap(false, Relaxed)) else { return };
    let Some(text) = CACHE.lock().ok().and_then(|g| Some(matchfile::to_text(g.as_ref()?, &file_settings()))) else { return };
    if let Err(e) = matchfile::write(path, &text) { tracing::warn!(easy = %say!(en: "The list of found songs cannot be saved ({e})", th: "บันทึกรายการเพลงที่เคยหาเจอไม่ได้ ({e})", es: "No se puede guardar la lista de canciones encontradas ({e})"), "resolve: cannot write {}: {e}", path.display()); }
}

// ------------------------------------------------------------------ matching ahead of time
const PREFETCH_DEFAULT: usize = 16;
const PREFETCH_MAX_WORKERS: usize = 32;
const PREFETCH_QUEUE_MAX: usize = 1000;
/// this many network errors in a row (rate limit, outage): drop the queue, tracks are matched when played
const PREFETCH_GIVE_UP: usize = 5;

struct Prefetch {
    queue: VecDeque<String>,
    workers: usize,
    errors: usize,
}

static AHEAD: Mutex<Prefetch> = Mutex::new(Prefetch { queue: VecDeque::new(), workers: 0, errors: 0 });

/// AW_PREFETCH = searches running at once (default 16, at most 32, 0 = match only when a track is played).
/// A small host, or one in the light mode, does not search for a whole playlist, only for its next track.
fn prefetch_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("AW_PREFETCH").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(if cpushare::thrifty() { 0 } else { PREFETCH_DEFAULT }).min(PREFETCH_MAX_WORKERS))
}

/// may anything be looked for before it is played?
fn looks_ahead() -> bool { prefetch_workers() > 0 || (cpushare::thrifty() && std::env::var_os("AW_PREFETCH").is_none()) }

/// Match these play URLs in the background so that playing them later needs no search. Never blocks.
/// Other URLs, and tracks already matched or queued, are skipped.
pub fn prefetch(urls: impl IntoIterator<Item = String>) {
    let max = prefetch_workers();
    if max == 0 { return; }
    let wanted: Vec<String> = urls.into_iter().filter(|u| u.strip_prefix(PREFIX).is_some_and(|t| !known(t))).collect();
    let Ok(mut p) = AHEAD.lock() else { return };
    for u in wanted {
        if p.queue.len() >= PREFETCH_QUEUE_MAX { break; }
        if !p.queue.contains(&u) { p.queue.push_back(u); }
    }
    // the lock is held while spawning, so a new worker sees the finished count
    for _ in p.workers..max.min(p.workers + p.queue.len()) {
        if std::thread::Builder::new().name("aw-prefetch".to_string()).spawn(prefetch_worker).is_err() { break; }
        p.workers += 1;
    }
}

/// already matched, or recently found to have no match
fn known(token: &str) -> bool {
    CACHE.lock().is_ok_and(|g| g.as_ref().is_some_and(|m| m.get(&key_of(token)).is_some_and(Hit::fresh)))
        || MISSES.lock().is_ok_and(|g| g.as_ref().is_some_and(|m| m.get(&key_of(token)).is_some_and(|m| m.at.elapsed() < MISS_TTL)))
}

fn prefetch_worker() {
    cpushare::set_background();
    soundcheck::ahead_of_time();
    loop {
        let url = {
            let Ok(mut p) = AHEAD.lock() else { return };
            match p.queue.pop_front() {
                Some(u) => u,
                None => {
                    p.workers -= 1;
                    if p.workers == 0 { tracing::info!(easy = "", "resolve: background matching finished"); }
                    return;
                }
            }
        };
        let failed = matches!(resolve_core(&url), Some(Err(_)));
        let network = failed && url.strip_prefix(PREFIX).is_some_and(|t| !known(t));
        let Ok(mut p) = AHEAD.lock() else { return };
        p.errors = if network { p.errors + 1 } else { 0 };
        if p.errors >= PREFETCH_GIVE_UP {
            tracing::warn!(easy = %say!(en: "Searching ahead stopped after {PREFETCH_GIVE_UP} failures, the other {n} songs are searched when they play", th: "หยุดหาเพลงล่วงหน้าเพราะล้มเหลว {PREFETCH_GIVE_UP} ครั้งติดกัน อีก {n} เพลงจะหาตอนเล่น", es: "La búsqueda anticipada paró tras {PREFETCH_GIVE_UP} fallos, las otras {n} canciones se buscan al sonar", n = p.queue.len()), "resolve: {PREFETCH_GIVE_UP} searches failed in a row, {} tracks will be matched when played", p.queue.len());
            p.queue.clear();
            p.errors = 0;
        }
    }
}

/// the wanted track, as a token carries it
struct Want {
    src: String,
    title: String,
    author: String,
    len_ms: u64,
    /// the service's own preview of the track
    preview: Option<String>,
    /// the song as Deezer lists it, when only the title of a video was known
    listed: Option<Listed>,
}

impl Want {
    /// (artist, song) guesses, best first
    fn pairs(&self) -> Vec<(String, String)> {
        let mut pairs: Vec<_> = self.listed.iter().flat_map(|l| parse_pairs("deezer", &l.title, &l.artist)).collect();
        for p in parse_pairs(&self.src, &self.title, &self.author) { if !pairs.contains(&p) { pairs.push(p); } }
        pairs
    }
    /// every word the track is known by
    fn full(&self) -> String {
        let (artist, title) = self.listed.as_ref().map_or(("", ""), |l| (&l.artist, &l.title));
        norm(&format!("{} {} {title} {artist}", self.title, self.author))
    }
}

fn decode_token(token: &str) -> Result<Want, String> {
    let bytes = B64.decode(token).map_err(|e| format!("bad resolve token: {e}"))?;
    let j: Value = serde_json::from_slice(&bytes).map_err(|e| format!("bad resolve token: {e}"))?;
    let text = |k: &str| j[k].as_str().unwrap_or("").to_string();
    let w = Want { src: text("s"), title: text("t"), author: text("a"), len_ms: j["d"].as_u64().unwrap_or(0), preview: j["p"].as_str().filter(|p| soundcheck::is_preview(p)).map(str::to_string), listed: None };
    if w.title.is_empty() { Err("resolve: track has no title".to_string()) } else { Ok(w) }
}

/// The track a token asks for. A music video stands for its song: that has another length, and often a cleaner title.
/// A track that came without its length (Bandcamp's search tells none) gets it the same way: a copy at another speed can
/// only be told by its length.
fn wanted(token: &str) -> Result<Want, String> {
    let w = decode_token(token)?;
    let song = if w.src == youtubemusic::VIDEO { youtubemusic::song_of(&w.title, &w.author) } else { None };
    if let Some(s) = song { return Ok(Want { src: "youtubemusic".to_string(), title: s.title, author: s.author, len_ms: s.len_ms, preview: None, listed: None }); }
    if !of_video(&w.src) && w.len_ms > 0 { return Ok(w); }
    // Deezer is asked: the comparison needs its answer anyway, and YouTube Music refuses who asks for every video of a list
    Ok(match soundcheck::listed(&w.pairs(), &w.full(), w.len_ms, Some((&w.title, &w.author))) {
        Ok(Some(l)) => {
            tracing::debug!("resolve: \"{}\" is \"{}\" by {}, {} s long (the video: {} s)", w.title, l.title, l.artist, l.len_ms / 1000, w.len_ms / 1000);
            Want { len_ms: l.len_ms, listed: Some(l), ..w }
        }
        Ok(None) => w,
        Err(e) => { tracing::debug!("resolve: \"{}\" keeps the length of its video: {e}", w.title); w }
    })
}

/// (artist, song) guesses for a track, and every word it is known by
#[cfg(test)]
pub(super) fn names_of(src: &str, title: &str, author: &str) -> (Vec<(String, String)>, String) {
    let w = Want { src: src.into(), title: title.into(), author: author.into(), len_ms: 0, preview: None, listed: None };
    (w.pairs(), w.full())
}

/// is `title` that of a video, and its length too?
fn of_video(src: &str) -> bool { src == "youtube" || src == youtubemusic::VIDEO }

/// Both ways the flag says whether the answer may be remembered: not when a network problem had a part in it.
fn decode_and_find(token: &str, near: &mut Vec<Cand>, tell: &dyn Fn(&[Cand])) -> Result<(String, bool), (String, bool)> {
    let w = wanted(token).map_err(|e| (e, false))?;
    find_audio(&w.pairs(), &w.full(), w.len_ms, film_of(&w.title, of_video(&w.src)).as_deref(), near, tell)
}

// ------------------------------------------------------------------ title cleaning
/// whole words, as `norm` writes them ("m/v" -> "m v")
const NOISE: [&str; 18] = ["video", "videos", "audio", "lyric", "lyrics", "visualizer", "visualiser", "mv", "m v", "hd", "hq", "4k", "explicit", "clip", "music", "videoclip", "oficial", "musicvideo"];

/// "Official Video", "OfficialMV", "Lyrics", "4K" ... but not "Birthday Remix" (hd) or "Eclipse" (clip)
fn is_noise(group: &str) -> bool {
    let g = norm(group);
    NOISE.iter().any(|n| has_word(&g, n)) || g.split(' ').any(|w| w.starts_with("official"))
}
const BAD: [&str; 67] = ["remixed", "versao", "free dl", "free download", "reroll", "reggae", "festival mix", "club mix", "jersey", "rebuild", "remake", "refix", "rmx", "flip", "mash", "restructured", "ballad", "orchestra", "orchestral", "chipmunk", "chipmunks",
    "16d", "slow", "earrape", "parody", "acapella", "acappella", "koplo", "dubstep", "drill", "รีมิกซ์", "แดนซ์", "สายย่อ", "3ช่า", "บรรเลง",
    "inst", "インスト", "hard mix", "pop punk", "remix", "rework", "edit", "mashup", "blend", "bootleg", "hardstyle", "amapiano", "techno", "salsa", "afro house",
    "cover", "karaoke", "instrumental", "sped up", "slowed", "nightcore", "8d", "8bit", "reverb", "bass boosted", "live",
    "acoustic", "piano", "tribute", "reaction", "คัฟเวอร์", "คาราโอเกะ"];
/// endings that are not part of a song name ("Song - Artist Official Music Video")
const TAILS: [&str; 15] = ["official music video", "official lyric video", "official video", "official audio", "official visualizer", "official mv", "official m/v", "special video", "performance video",
    "lyric video", "music video", "lyrics", "visualizer", "m/v", "mv"];

/// drops "(Official Video)", "[Lyrics]", "【MV】", ... but keeps "(feat. X)", "(Remix)"
fn strip_noise(s: &str) -> String {
    let mut out = String::new();
    let mut grp = String::new();
    let mut open: Option<char> = None;
    for ch in s.chars() {
        match (open, ch) {
            (None, '(' | '[' | '【') => { open = Some(ch); grp.clear(); }
            (Some(o), c) if (o == '(' && c == ')') || (o == '[' && c == ']') || (o == '【' && c == '】') => {
                if !is_noise(&grp) { out.push(o); out.push_str(&grp); out.push(c); }
                open = None;
            }
            (Some(_), c) => grp.push(c),
            (None, c) => out.push(c),
        }
    }
    if let Some(o) = open { out.push(o); out.push_str(&grp); }
    out.trim().to_string()
}

/// cuts " | Channel name" tails and endings like "Official Music Video" that are written without brackets
fn cut_tail_noise(s: &str) -> String {
    let mut t = s.trim().to_string();
    if let Some((a, _)) = t.split_once(" // ") { t = a.trim().to_string(); }
    // "Song | Channel", also "Song [Live]| Channel", but not "A|B"
    let near = |c: Option<char>| c.is_none_or(|c| c.is_whitespace() || ")]】』」".contains(c));
    if let Some((i, _)) = t.char_indices().find(|(i, c)| *i > 0 && matches!(c, '|' | '\u{ff5c}') && (near(t[..*i].chars().last()) || near(t[i + c.len_utf8()..].chars().next()))) {
        t = t[..i].trim().to_string();
    }
    loop {
        let low = t.to_ascii_lowercase();
        let mut cut: Option<usize> = None;
        for n in TAILS {
            if low.ends_with(n) && t.len() > n.len() {
                let k = t.len() - n.len();
                if t.is_char_boundary(k) && t[..k].ends_with(|c: char| c.is_whitespace() || ":\u{ff1a})]】』」".contains(c)) { cut = Some(k); break; }
            }
        }
        match cut {
            Some(k) => {
                t.truncate(k);
                t = t.trim().trim_end_matches(['-', '\u{2013}', '\u{2014}', ':', '\u{ff1a}']).trim().to_string();
            }
            None => break,
        }
    }
    t
}

/// words that describe the release, not the song: uploads usually leave them out
fn is_edition(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    low.contains("remaster") || low.contains("single version") || low.starts_with("from ") || low.starts_with("with ")
}

/// "Song - Remastered 2011", "Song (2013 Remaster)", "Song (with X)" -> "Song"
pub(super) fn strip_edition(s: &str) -> String {
    let t = strip_edition_in_brackets(s);
    match t.rsplit_once(" - ") { Some((a, b)) if is_edition(b) => a.trim().to_string(), _ => t }
}

/// The same for the title of a video or an upload. What follows its only dash is the song: "Linkin Park - With You",
/// "Artist - Song Remastered 2011". Only a film in quotes stands there too: 'Naatu Naatu - From "RRR"'.
fn strip_edition_of_upload(s: &str) -> String {
    let t = strip_edition_in_brackets(s);
    let t = match t.rsplit_once(" - ") {
        Some((a, b)) if is_edition(b) && (a.contains(" - ") || without_remaster(b).is_empty() || from_quoted(b)) => a.trim(),
        _ => &t,
    };
    let short = without_remaster(t);
    if short.trim_end_matches(['-', ' ']).is_empty() { t.to_string() } else { short.to_string() }
}

fn from_quoted(s: &str) -> bool { s.to_ascii_lowercase().strip_prefix("from ").is_some_and(|r| r.trim_start().starts_with(['"', '\'', '\u{2018}', '\u{201c}'])) }

/// "Song 2011 Remaster", "Song Remastered 2009" -> "Song"
fn without_remaster(s: &str) -> &str {
    let last = |t: &'_ str| t.rsplit(char::is_whitespace).next().unwrap_or("").to_ascii_lowercase();
    let cut = |t: &str, w: &str| t[..t.len() - w.len()].trim_end().len();
    let is_year = |w: &str| w.len() == 4 && w.bytes().all(|b| b.is_ascii_digit());
    let mut t = s.trim();
    let w = last(t);
    if is_year(&w) { t = &t[..cut(t, &w)]; }
    let w = last(t);
    if !matches!(w.as_str(), "remaster" | "remastered") { return s.trim(); }
    t = &t[..cut(t, &w)];
    let w = last(t);
    if is_year(&w) { t = &t[..cut(t, &w)]; }
    t
}

fn strip_edition_in_brackets(s: &str) -> String {
    let mut t = s.to_string();
    for (open, close) in [('(', ')'), ('[', ']')] {
        let Some(i) = t.rfind(open) else { continue };
        let Some(j) = t[i..].find(close).map(|j| i + j) else { continue };
        if i > 0 && is_edition(&t[i + 1..j]) { t = format!("{}{}", &t[..i], &t[j + 1..]); }
    }
    t.trim().to_string()
}

/// "Song (feat. X)" / "Song ft. X" -> "Song", "Song (Radio Edit - feat. X)" -> "Song (Radio Edit)"
fn core_song(s: &str) -> String {
    let low = s.to_ascii_lowercase();
    let mut cut = s.len();
    for m in [" feat.", " feat ", " ft.", " ft ", " featuring ", "(feat", "(ft.", "(ft ", "[feat", "[ft.", "[ft "] {
        if let Some(i) = low.find(m) { cut = cut.min(i); }
    }
    let mut c = s[..cut].trim().trim_end_matches(['-', '\u{2013}', '\u{2014}', '(', '[']).trim().to_string();
    // the guests stood in a bracket with something else, which still has to be closed
    for (open, close) in [('(', ')'), ('[', ']')] {
        if c.rfind(open).is_some_and(|i| !c[i..].contains(close)) { c.push(close); }
    }
    if c.is_empty() { s.trim().to_string() } else { c }
}

/// "Artist A, Artist B" / "A feat. B" -> "Artist A"
fn first_artist(a: &str) -> String {
    let low = a.to_ascii_lowercase();
    let mut cut = a.len();
    for m in [",", "&", ";", " feat", " ft.", " ft ", " x ", "\u{3001}", "\u{ff0c}", "\u{ff08}", "(cv"] {
        if let Some(i) = low.find(m).filter(|i| *i > 0) { cut = cut.min(i); }
    }
    a[..cut].trim().to_string()
}

/// "Name (what)" -> ("Name", "what")
fn bracket_at_end(s: &str) -> Option<(&str, &str)> {
    let t = s.trim();
    let (close, open) = [(')', '('), (']', '[')].into_iter().find(|(c, _)| t.ends_with(*c))?;
    let i = t.rfind(open)?;
    let (name, what) = (t[..i].trim(), t[i + open.len_utf8()..t.len() - close.len_utf8()].trim());
    (!name.is_empty() && !what.is_empty()).then_some((name, what))
}

/// what stands before the name of a work, not of a song
const WORKS: [&str; 9] = ["アニメ", "映画", "ドラマ", "劇場版", "ゲーム", "番組", "舞台", "from", "anime"];

/// Korean titles do the same with other quotes: "BTS (방탄소년단) 'Dynamite' Official MV". These also stand for left out
/// letters ("Rock 'n' Roll") and around nicknames, so nothing but the kind of video may follow.
fn plainly_quoted_song(t: &str) -> Option<(&str, String)> {
    let free = |c: Option<char>| c.is_none_or(|c| c.is_whitespace() || "()[]".contains(c));
    for (i, open) in t.char_indices() {
        let close = match open { '\'' | '"' => open, '\u{2018}' => '\u{2019}', '\u{201c}' => '\u{201d}', _ => continue };
        let (before, inner) = (&t[..i], &t[i + open.len_utf8()..]);
        if !free(before.chars().next_back()) || WORKS.iter().any(|w| before.trim().to_lowercase().ends_with(w)) { continue; }
        let end = inner.char_indices().filter(|(_, c)| *c == close).map(|(j, _)| j).find(|j| {
            let after = &inner[j + close.len_utf8()..];
            let more = norm(after);
            free(after.chars().next()) && (more.is_empty() || is_noise(after) || ["feat", "ft", "prod"].contains(&more.split(' ').next().unwrap_or("")))
        });
        let Some(song) = end.map(|j| core_song(&inner[..j])).filter(|s| !norm(s).is_empty() && !is_noise(s)) else { continue };
        return Some((without_noise_at_end(before.trim()), song));
    }
    None
}

/// Japanese titles put the song in quotes: "YOASOBI「アイドル」 Official Music Video" -> ("YOASOBI", "アイドル"). The artist is
/// empty when nothing stands in front. What the song was made for is quoted too: "TVアニメ「Name」OP Artist「Song」".
fn quoted_song(t: &str) -> Option<(String, String)> {
    let mut from = 0;
    while let Some((i, open)) = t[from..].char_indices().find(|(_, c)| matches!(c, '「' | '『')).map(|(i, c)| (from + i, c)) {
        let start = i + open.len_utf8();
        let close = if open == '「' { '」' } else { '』' };
        let end = start + t[start..].find(close)?;
        let (before, song) = (without_noise_at_end(t[from..i].trim()), core_song(&t[start..end]));
        from = end + close.len_utf8();
        if norm(&song).is_empty() || is_noise(&song) || WORKS.iter().any(|w| before.to_lowercase().ends_with(w)) { continue; }
        // "【Official】Artist"
        let name = before.rfind('】').map_or(before, |i| &before[i + '】'.len_utf8()..]);
        return Some((first_artist(name.trim()), song));
    }
    None
}

/// "米津玄師 MV" -> "米津玄師", but a name of one word stays: "Official髭男dism"
fn without_noise_at_end(s: &str) -> &str {
    let mut t = s;
    while let Some((name, last)) = t.rsplit_once(char::is_whitespace) {
        if name.trim().is_empty() || !is_noise(last) { break; }
        t = name.trim_end();
    }
    t
}

/// "怪獣の花唄 / Vaundy": the side that the channel is called like is the artist. When it is called like neither, both orders
/// are tried for Japanese and Chinese titles; elsewhere a slash joins two songs ("Brain Damage / Eclipse").
fn slashed_song(t: &str, channel: &str) -> Vec<(String, String)> {
    let Some((l, r)) = t.split_once(" / ").or_else(|| t.split_once('\u{ff0f}')) else { return Vec::new() };
    let pair = |a: &str, s: &str| (first_artist(a), core_song(s.trim()));
    let ch = unspaced_norm(channel);
    let is_channel = |side: &str| { let n = unspaced_norm(&first_artist(side)); !n.is_empty() && !ch.is_empty() && (ch.contains(&n) || n.contains(&ch)) };
    match (is_channel(l), is_channel(r)) {
        (false, true) => vec![pair(r, l)],
        (true, false) => vec![pair(l, r)],
        _ if t.chars().any(|c| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{4e00}'..='\u{9fff}')) => vec![pair(r, l), pair(l, r)],
        _ => Vec::new(),
    }
}

fn unspaced_norm(s: &str) -> String { norm(s).replace(' ', "") }

/// The names of whoever a part of a video's title names: "ส้ม มารี (Zom Marie)" is both, "Singer (cover Somebody)" is the singer.
fn names_in(part: &str) -> Vec<String> {
    let Some((name, what)) = bracket_at_end(part) else { return vec![first_artist(part)] };
    let mut names = vec![first_artist(name)];
    if (unspaced(name) != unspaced(what) || hangul(name) != hangul(what)) && !tells_version(what) { names.push(first_artist(what)); }
    names
}

/// written in the Korean alphabet, at least in part
fn hangul(s: &str) -> bool { s.chars().any(|c| matches!(c, '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}' | '\u{AC00}'..='\u{D7AF}')) }

/// "aespa 에스파" -> "aespa", "에스파"
fn names_in_both_alphabets(name: &str) -> Vec<String> {
    let names = names_in(name);
    let (korean, other): (Vec<&str>, Vec<&str>) = names[0].split_whitespace().partition(|w| hangul(w));
    if names.len() > 1 || korean.is_empty() || other.is_empty() { return names; }
    vec![other.join(" "), korean.join(" ")]
}

/// Thai, Japanese, Chinese and Korean songs often carry a translation of their name, uploads often leave it out:
/// "ติดฝน (rain)", "GANGNAM STYLE(강남스타일)".
fn without_translation(song: &str) -> Option<String> {
    bracket_at_end(song).filter(|(name, what)| (unspaced(name) && !unspaced(what) || hangul(name) != hangul(what)) && !tells_version(what)).map(|(name, _)| name.to_string())
}

/// "Danza Kuduro - Version MTO", "Love (Slowed) - I Used to Think ...": uploads leave out what no other version is told apart by.
fn without_subtitle(song: &str) -> Option<String> {
    let (name, what) = song.rsplit_once(" - ")?;
    (!name.trim().is_empty() && !BAD.iter().any(|b| has_phrase(&norm(what), b))).then(|| name.trim().to_string())
}

/// "Song (Radio Edit)", "Song - Radio Edit": the version that everybody knows, uploads seldom say so. The length tells it
/// from the long one.
fn without_radio_edit(song: &str) -> Option<String> {
    let (name, what) = bracket_at_end(song).or_else(|| song.rsplit_once(" - "))?;
    (!name.trim().is_empty() && matches!(norm(what).as_str(), "radio edit" | "radio version" | "radio mix" | "single edit")).then(|| name.trim().to_string())
}

/// does it say which version it is (or who sings along), instead of naming something?
fn tells_version(what: &str) -> bool {
    let w = norm(what);
    BAD.iter().chain(&["ver", "version", "mix", "ost", "feat", "ft", "prod", "demo", "part", "pt"]).any(|b| has_phrase(&w, b))
}

fn clean_artist(a: &str) -> String {
    let mut s = a.trim().to_string();
    // what the plugins write when a page names nobody
    if s == "Unknown" { return String::new(); }
    for suf in [" - Topic", "VEVO", "Official", " Official"] {
        if let Some(x) = s.strip_suffix(suf) { s = x.trim().to_string(); }
    }
    s
}

pub(super) fn norm(s: &str) -> String {
    s.to_lowercase().replace('&', " and ").replace("speed up", "sped up").replace("speedup", "sped up").chars().map(|c| if c.is_alphanumeric() || ('\u{0E00}'..='\u{0E4E}').contains(&c) && c != '\u{0E3F}' { c } else { ' ' }).collect::<String>()
        .split_whitespace().collect::<Vec<_>>().join(" ")
}

/// whole-word / whole-phrase test on normalised text ("alive" does not contain "live")
fn has_word(hay_norm: &str, w: &str) -> bool {
    format!(" {hay_norm} ").contains(&format!(" {w} "))
}

/// (artist, song) guesses, best first. YouTube titles are "Artist - Song" or "Song - Artist": both are tried.
fn parse_pairs(src: &str, title: &str, author: &str) -> Vec<(String, String)> {
    let video = of_video(src);
    // Korean labels write "IU(아이유) _ Palette(팔레트)"
    let title = if video { title.replace(['\u{2013}', '\u{2014}', '\u{2015}'], "-").replace(" _ ", " - ") } else { title.to_string() };
    let t = cut_tail_noise(&strip_noise(&title));
    let t = if video { strip_edition_of_upload(&t) } else { strip_edition(&t) };
    let mut pairs: Vec<(String, String)> = Vec::new();
    match (video, t.split_once(" - ")) {
        (true, Some((l, r))) => {
            let (left, right) = (names_in(l), names_in(r));
            pairs.push((left[0].clone(), core_song(r.trim())));
            pairs.push((right[0].clone(), core_song(l.trim())));
            pairs.extend(left.into_iter().skip(1).map(|a| (a, core_song(r.trim()))));
            pairs.extend(right.into_iter().skip(1).map(|a| (a, core_song(l.trim()))));
        }
        (true, None) => {
            let channel = clean_artist(author);
            pairs.extend(quoted_song(&t).map(|(a, s)| (if a.is_empty() { first_artist(&channel) } else { a }, s)));
            if let Some((name, song)) = plainly_quoted_song(&t).filter(|_| pairs.is_empty()) {
                pairs.extend(names_in_both_alphabets(name).into_iter().map(|a| (if a.is_empty() { first_artist(&channel) } else { a }, song.clone())));
            }
            if pairs.is_empty() { pairs.extend(slashed_song(&t, &channel)); }
            pairs.push((first_artist(&channel), core_song(&t)));
        }
        _ => pairs.push((first_artist(&clean_artist(author)), core_song(&t))),
    }
    let short: Vec<_> = pairs.iter().filter_map(|(a, s)| Some((a.clone(), without_translation(s).or_else(|| without_radio_edit(s)).or_else(|| without_subtitle(s))?))).collect();
    pairs.extend(short);
    for (_, s) in &mut pairs { if let Some(inner) = unquoted(s) { *s = inner; } }
    pairs.retain(|(_, s)| !norm(s).is_empty());
    pairs
}

/// "'How You Like That'" -> "How You Like That": a search would take the quotes for a part of the name
fn unquoted(s: &str) -> Option<String> {
    [('\'', '\''), ('"', '"'), ('\u{2018}', '\u{2019}'), ('\u{201c}', '\u{201d}')].iter()
        .find_map(|(a, b)| s.strip_prefix(*a)?.strip_suffix(*b)).filter(|i| !i.contains('"')).map(|i| i.trim().to_string())
}

/// search phrasings, most specific first, without repeats (word order does not matter for the repeat check)
fn queries(pairs: &[(String, String)]) -> Vec<String> {
    // the others are only other ways to write the same
    let pairs = &pairs[..pairs.len().min(2)];
    let mut out: Vec<String> = Vec::new();
    let mut keys: Vec<String> = Vec::new();
    let mut push = |q: String| {
        let mut w: Vec<String> = norm(&q).split(' ').map(|x| x.to_string()).collect();
        w.sort();
        let k = w.join(" ");
        if !k.is_empty() && !keys.contains(&k) { keys.push(k); out.push(q); }
    };
    for (a, s) in pairs { if !a.is_empty() { push(format!("{a} {s}")); } }
    for (_, s) in pairs { push(s.clone()); }
    out
}

// ------------------------------------------------------------------ scoring
#[derive(Clone)]
pub(super) struct Cand {
    pub title: String,
    pub author: String,
    pub duration_ms: u64,
    pub preview_only: bool,
    pub url: String,
    /// its name says that it is another version: only the sound can clear it, and has to do so beyond doubt
    pub doubtful: bool,
    /// how much faster it has to be played to be the song; 1.0 = as it is
    pub speed: f64,
    /// size of the file, 0 = not known. Only for MP3: it tells where in it a moment is
    pub bytes: u64,
    /// 0 = as good as it gets. More: another upload of the song is better, if there is one. 1 = there is only a stream of low
    /// quality of it. The max mode is harder to please, there it is what may be expected: 2 = SoundCloud's usual quality, which
    /// ends at 16 kHz, 3 = its lowest. Once it was heard, see `soundcheck::grade`.
    pub low: u8,
    /// how likely it is the recording that was asked for, as far as its description tells: see `hope`
    pub hope: u8,
    /// its name says that it is another version, and the song it is not: heard for want of anything better
    pub cover: bool,
}

/// What is nearly always the song: of those with 4 it was 27 of 29, with 3 (only files of the Internet Archive) 37 of 40, and
/// nearly all others were the same recording, altered. With 2 it is every other one.
pub(super) const LIKELY_HOPE: u8 = 3;
pub(super) const MOST_HOPE: u8 = 4;
/// from here on an upload that nobody has listened to is a better answer than the match by name
pub(super) const GOOD_HOPE: u8 = 2;

/// How often uploads turned out to be the very recording, measured by listening to 1051 of them for 64 songs. On SoundCloud
/// one in nine is, so many covers and remixes are there; in the Internet Archive and on Audius one in two. `by_ear`: what
/// `rate` says of it. The match by name was the recording for 15 of the songs, the one with the most hope for 34.
fn hope(c: &Cand, by_ear: i32, named: bool, len_ms: u64) -> u8 {
    if !named || c.doubtful || c.speed != 1.0 { return 0; }
    let off = if len_ms > 0 && c.duration_ms > 0 { len_ms.abs_diff(c.duration_ms) } else { u64::MAX };
    if c.url.starts_with(archive::FILES) { return if by_ear >= 60 && off <= 8_000 { 3 } else { 2 }; }
    if c.url.starts_with(AUDIUS_API) { return if by_ear >= 90 && off <= 1_500 { 4 } else { 2 }; }
    match by_ear { 100.. if off <= 1_000 => 4, 80.. if off <= 1_000 => 2, 80.. if off <= 3_000 => 1, _ => 0 }
}

fn from_sc(t: &ScTrack) -> Cand {
    Cand { title: t.title.clone(), author: t.author.clone(), duration_ms: t.duration_ms, preview_only: t.preview_only, url: t.permalink.clone(), doubtful: false, speed: 1.0, bytes: 0, hope: 0, cover: false,
        // a small host has no time to listen on for a better one
        low: if aw_engine::cpushare::small() { 0 } else { t.low as u8 + if aw_engine::cpushare::max() { 2 } else { 0 } } }
}

/// "sl0wed n1ghtcore" -> "slowed nightcore": some uploaders hide what they did to the song. "8d" and "2011" stay.
fn plain_letters(s: &str) -> String {
    s.split(' ').map(|w| {
        let letters = w.chars().filter(|c| c.is_ascii_alphabetic()).count();
        if letters < 3 || letters == w.len() { return w.to_string(); }
        w.chars().map(|c| match c { '0' => 'o', '1' => 'i', '3' => 'e', '4' => 'a', '5' => 's', c => c }).collect()
    }).collect::<Vec<_>>().join(" ")
}

/// SoundCloud keeps the first name of an upload in its link: "Danza Kuduro" at ".../hiya-hiya-ft-pitbull-prod-by-1" is, or
/// was, another song. Only for names in plain letters, others are not in the link as they are.
fn renamed(c: &Cand, song_n: &str) -> bool {
    let Some(slug) = c.url.strip_prefix("https://soundcloud.com/").and_then(|p| p.split('/').nth(1)) else { return false };
    let words: Vec<&str> = slug.split('-').filter(|w| w.len() >= 3 && w.bytes().all(|b| b.is_ascii_alphabetic())).collect();
    let tight = norm(&format!("{} {}", c.title, c.author)).replace(' ', "");
    song_n.is_ascii() && song_n.split(' ').any(|w| w.len() >= 3 && !slug.contains(w)) && words.len() >= 2 && !words.iter().any(|w| tight.contains(w))
}

/// text written without spaces between words (Thai, Chinese, Japanese): a phrase cannot be tested word by word
fn unspaced(s: &str) -> bool {
    s.chars().any(|c| matches!(c, '\u{0E00}'..='\u{0E7F}' | '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{9FFF}'))
}

fn has_phrase(hay_norm: &str, needle_norm: &str) -> bool {
    if needle_norm.is_empty() { return false; }
    if unspaced(needle_norm) {
        // uploaders add or drop spaces freely in these scripts
        hay_norm.replace(' ', "").contains(&needle_norm.replace(' ', ""))
    } else {
        has_word(hay_norm, needle_norm)
    }
}

/// Does an upload's title name this song? In text without spaces a short name is easily a part of another one: "เธอ" of
/// "รักเธอ", "夜" of "夜に駆ける". It has to stand by itself then: something else than a letter of the same kind is beside it.
fn names_song(title_n: &str, song_n: &str, art_n: &str) -> bool {
    const SHORT: usize = 5;
    /// words that say what the name is: "เพลงเธอ"
    const LABELS: [&str; 6] = ["เพลง", "歌詞", "公式", "官方", "高音質", "完整版"];
    if !has_phrase(title_n, song_n) { return false; }
    let tight = |s: &str| s.chars().filter(|c| *c != ' ').collect::<Vec<char>>();
    let (song, artist) = (tight(song_n), tight(art_n));
    // Thai vowels above and below the letters, and the tones, are not letters of their own
    let letters = song.iter().filter(|c| !matches!(c, '\u{0E31}' | '\u{0E34}'..='\u{0E3A}' | '\u{0E47}'..='\u{0E4E}')).count();
    if !unspaced(song_n) || letters > SHORT { return true; }
    let title = tight(title_n);
    // the places before which there was a space
    let (mut gaps, mut n) = (vec![0, title.len()], 0);
    for c in title_n.chars() { if c == ' ' { gaps.push(n); } else { n += 1; } }
    let other_kind = |a: char, b: char| unspaced(a.encode_utf8(&mut [0; 4])) != unspaced(b.encode_utf8(&mut [0; 4]));
    let mut words: Vec<Vec<char>> = LABELS.iter().map(|l| l.chars().collect()).collect();
    if !artist.is_empty() { words.push(artist); }
    (0..=title.len() - song.len()).filter(|i| title[*i..].starts_with(&song)).any(|i| {
        let j = i + song.len();
        (gaps.contains(&i) || other_kind(title[i - 1], title[i]) || words.iter().any(|w| title[..i].ends_with(w)))
            && (gaps.contains(&j) || other_kind(title[j - 1], title[j]) || words.iter().any(|w| title[j..].starts_with(w)))
    })
}

/// Can a candidate that does not name the artist still be the song? Many songs share a name and even a length, so its
/// title must say nothing else (other names mean another song), or say it in another script ("Bodyslam" / "บอดี้สแลม").
fn nameless_match(title: &str, song_n: &str, art_n: &str) -> bool {
    let (mut t, mut song) = (norm(&strip_edition_of_upload(&cut_tail_noise(&strip_noise(title)))), song_n.to_string());
    // uploaders add or drop spaces freely in these scripts
    if unspaced(&song) { (t, song) = (t.replace(' ', ""), song.replace(' ', "")); }
    if !t.contains(&song) { return false; }
    let rest = t.replacen(&song, " ", 1);
    rest.trim().is_empty() || unspaced(&rest) != unspaced(art_n)
}

/// words an upload's title may hold besides the song and the artist without being another version
const FILLER: [&str; 40] = ["the", "a", "and", "by", "with", "of", "from", "x", "official", "video", "audio", "lyric", "lyrics", "mv", "m", "v", "hd", "hq", "4k", "music", "song",
    "original", "full", "clean", "explicit", "remaster", "remastered", "version", "album", "single", "new", "mp3", "mp4", "com", "www", "kbps", "320kbps", "128kbps", "youtube", "visualizer"];

/// How many words of an upload's title are neither in the wanted track's own data nor filler. They usually name whoever
/// made another version ("KONSTRUKT REBUILD"). Guests after "feat." do not
/// count unless the wanted title names its own guests, nor do numbers and unspaced scripts.
fn extra_words(title: &str, full: &str) -> usize {
    const FEAT: [&str; 3] = ["feat", "ft", "featuring"];
    let guests_known = FEAT.iter().any(|w| has_word(full, w));
    title.split(['(', ')', '[', ']', '{', '}', '-', '\u{2013}', '\u{2014}', '|', ',']).map(|part| {
        let part = norm(part);
        part.split(' ').take_while(|w| guests_known || !FEAT.contains(w))
            .filter(|w| !w.is_empty() && !FEAT.contains(w) && !unspaced(w) && !w.chars().all(|c| c.is_ascii_digit()) && !FILLER.contains(w) && !has_word(full, w))
            .count()
    }).sum()
}

/// None = this is not the song. A candidate needs the song's name in its title, and then either the artist or
/// (within a few seconds) the same length: the artist or the length alone says nothing about which song it is.
fn score(c: &Cand, song: &str, artist: &str, full: &str, len_ms: u64) -> Option<i32> { rate(c, song, artist, full, len_ms, false) }

/// the artist with a letter wrong or missing ("The Weekend")
fn nearly_named(hay: &str, name: &str) -> bool {
    let n = name.split(' ').count();
    if name.chars().count() < 6 || unspaced(name) { return false; }
    let words: Vec<&str> = hay.split(' ').collect();
    words.windows(n).any(|w| {
        let (a, b): (Vec<char>, Vec<char>) = (w.join(" ").chars().collect(), name.chars().collect());
        if a.len().abs_diff(b.len()) > 1 { return false; }
        let same = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
        let (ra, rb) = (&a[same..], &b[same..]);
        // one letter more, less or another one
        ra.get(1..).unwrap_or(&[]) == rb || ra == rb.get(1..).unwrap_or(&[]) || ra.get(1..) == rb.get(1..)
    })
}

/// Does its title or its link name a version that the wanted track does not ("radio edit" is the normal one)?
fn other_version(c: &Cand, full: &str) -> bool {
    /// accounts named after what they do to songs
    const MAKERS: [&str; 8] = ["chipmunk", "chipmunks", "karaoke", "nightcore", "8d", "instrumental", "instrumentals", "tribute"];
    let by = norm(&c.author);
    MAKERS.iter().any(|w| has_word(&by, w) && !has_phrase(full, w)) || other_title(c, full)
}

/// Does the wanted song name a version that this upload does not ("Someone Like You (Live)")? A plain "edit" is the song
/// itself, somebody's own cover is known by their name, and "slowed" is mostly "slowed + reverb".
fn lacks_version(c: &Cand, song_n: &str, by_artist: bool) -> bool {
    let song = plain_letters(song_n);
    let link = if c.url.starts_with("https://soundcloud.com/") { norm(c.url.rsplit('/').next().unwrap_or("")) } else { String::new() };
    let said = plain_letters(&format!("{} | {} | {link}", norm(&c.title), norm(&c.author)));
    BAD.iter().any(|w| has_phrase(&song, w) && !has_phrase(&said, w) && match *w {
        "edit" => false,
        "cover" | "คัฟเวอร์" | "tribute" => !by_artist,
        "reverb" => !has_word(&said, "slowed"),
        _ => true,
    })
}

/// "Rain Zone - Maiyarap 95.00": music somebody made again to sing to is named after its tempo. None of the eight that were
/// listened to was the song.
fn names_tempo(title: &str, full: &str) -> bool {
    title.split(|c: char| !c.is_ascii_digit() && c != '.').any(|w| {
        w.split_once('.').is_some_and(|(a, b)| b.len() == 2 && b.bytes().all(|c| c.is_ascii_digit()) && a.parse().is_ok_and(|n: u32| (40..=250).contains(&n)))
            && !has_phrase(full, &norm(w))
    })
}

fn other_title(c: &Cand, full: &str) -> bool { names_any(c, full, &BAD) || norm(&c.title).contains("ฝึกร้อง") && !full.contains("ฝึกร้อง") }

/// Does this name (normalised) tell of a version that `wanted` does not?
pub(super) fn names_version(name: &str, wanted: &str) -> bool { BAD.iter().any(|w| has_phrase(name, w) && !has_phrase(wanted, w)) }

fn names_any(c: &Cand, full: &str, words: &[&str]) -> bool {
    let slug = if c.url.starts_with("https://soundcloud.com/") { norm(c.url.rsplit('/').next().unwrap_or("")) } else { String::new() };
    let named = plain_letters(&format!("{} | {slug}", norm(&c.title)).replace("radio edit", ""));
    words.iter().any(|w| has_phrase(&named, w) && !has_phrase(full, w))
}

/// Does a normalised name say that the song was made slower (-1) or faster (1)?
fn pace(name: &str) -> i8 {
    let n = plain_letters(name);
    let has = |all: &[&str]| all.iter().any(|w| has_word(&n, w));
    if has(&["sped up", "sped", "nightcore"]) { 1 } else if has(&["slowed", "slow"]) { -1 } else { 0 }
}

/// the normalised name without those words: "into you super slowed" -> "into you"
fn without_pace(name: &str) -> String {
    let n = format!(" {} ", plain_letters(name)).replace(" sped up ", " ").replace(" slowed down ", " ");
    let words: Vec<&str> = n.split_whitespace().filter(|w| !["sped", "nightcore", "slowed", "slow"].contains(w)).collect();
    let keep = if n.contains("slowed") { words.iter().filter(|w| !["super", "ultra"].contains(w)).copied().collect() } else { words };
    keep.join(" ")
}

/// how much longer or shorter an upload at another speed is, at least and at most
const OTHER_SPEED: std::ops::RangeInclusive<f64> = 1.03..=1.5;
const RESPEEDED: usize = 2;

/// Uploads that seem to be the song at another speed: the name says so, and the length fits. Many songs are only there
/// "slowed" or "sped up". The sound decides, with the speed undone (see `soundcheck::hear`).
fn respeeded(cands: &[Cand], pairs: &[(String, String)], full: &str, len_ms: u64) -> Vec<Cand> {
    let Some((_, song)) = pairs.first().filter(|_| len_ms >= 60_000) else { return Vec::new() };
    let want = pace(&norm(song));
    let plain: Vec<(String, String)> = pairs.iter().map(|(a, s)| (a.clone(), without_pace(&norm(s)))).collect();
    let mut v: Vec<(i32, Cand)> = cands.iter().filter_map(|c| {
        let ratio = c.duration_ms as f64 / len_ms as f64;
        let title = norm(&c.title);
        let is = pace(&title);
        // two that are both slowed may still be so by different amounts
        let fits = OTHER_SPEED.contains(&ratio) && (is < want || is == -1) || ratio > 0.0 && OTHER_SPEED.contains(&(1.0 / ratio)) && (is > want || is == 1);
        if !fits { return None; }
        let as_song = Cand { title: without_pace(&title), duration_ms: len_ms, doubtful: true, speed: ratio, url: c.url.clone(), author: c.author.clone(), ..*c };
        // nothing else may have been done to it
        let named = Cand { title: as_song.title.clone(), url: String::new(), ..as_song.clone() };
        if other_title(&named, full) || names_any(&named, full, &UNHEARD) { return None; }
        let s = plain.iter().filter_map(|(a, s)| rate(&as_song, s, a, full, len_ms, true)).max()?;
        (s > 0).then_some((s, as_song))
    }).collect();
    v.sort_by_key(|(s, _)| -s);
    v.into_iter().take(RESPEEDED).map(|(_, c)| c).collect()
}

/// what the comparison would not notice, or hardly (an AI cover keeps the music of the song): these are never heard
/// The last one can still stand in for the song, see `covers`.
const UNHEARD: [&str; 10] = ["ai", "8d", "16d", "bass boosted", "earrape", "reaction", "chipmunk", "chipmunks", "8bit", "live"];

/// Uploads that only their name speaks against. "SLOW BASS STYLE" can be the song itself under another name, and a remix on
/// its maker's own account is called a remix of somebody else's song. As long as the song, or they are another version indeed.
fn doubtful(cands: &[Cand], pairs: &[(String, String)], full: &str, len_ms: u64) -> Vec<Cand> {
    if len_ms == 0 { return Vec::new(); }
    let some: Vec<Cand> = cands.iter().filter(|c| c.duration_ms.abs_diff(len_ms) <= DOUBTFUL_MS && other_version(c, full) && !names_any(c, full, &UNHEARD))
        .map(|c| Cand { doubtful: true, ..c.clone() }).collect();
    let mut v: Vec<(i32, Cand)> = some.into_iter().filter_map(|c| {
        // whose account it is says more than all the words in the title
        let own = pairs.iter().any(|(a, _)| !a.is_empty() && norm(&c.author) == norm(a));
        let s = pairs.iter().filter_map(|(a, s)| rate(&c, s, a, full, len_ms, true)).max()?;
        Some((if own { s + 60 } else { s }, c))
    }).collect();
    v.sort_by_key(|(s, _)| -s);
    v.into_iter().take(DOUBTFUL).map(|(_, c)| c).collect()
}

/// Covers, live recordings and the like, those that name the artist first: when nobody has uploaded the song itself, one of
/// them is better than nothing, or than another song of the same name. The sound tells which is closest.
fn covers(cands: &[Cand], pairs: &[(String, String)], full: &str, len_ms: u64) -> Vec<Cand> {
    if len_ms == 0 { return Vec::new(); }
    let mut v: Vec<(i32, Cand)> = cands.iter().filter(|c| c.duration_ms.abs_diff(len_ms) <= COVER_MS && other_version(c, full) && !names_any(c, full, &UNHEARD[..UNHEARD.len() - 1])).filter_map(|c| {
        let c = Cand { doubtful: true, cover: true, ..c.clone() };
        let s = pairs.iter().filter_map(|(a, s)| rate(&c, s, a, full, len_ms, true)).max()?;
        Some((s, c))
    }).collect();
    v.sort_by_key(|(s, _)| -s);
    v.into_iter().take(COVERS + DOUBTFUL).map(|(_, c)| c).collect()
}

/// words of an upload that is much longer than the song and does not play it as it is
const MIXES: [&str; 14] = ["mix", "dj", "mixtape", "medley", "megamix", "nonstop", "non stop", "set", "session", "concert", "podcast", "radio", "vs", "mixed"];
/// longer than the song by this: something else is in it too
const MUCH_LONGER_MS: u64 = 90_000;

/// `by_ear`: is it worth hearing? The sound decides then, so the artist may be missing and more may be in the file.
fn rate(c: &Cand, song: &str, artist: &str, full: &str, len_ms: u64, by_ear: bool) -> Option<i32> {
    let ct = norm(&c.title);
    let ca = norm(&c.author);
    let song_n = norm(song);
    let art_n = norm(artist);
    if song_n.is_empty() || names_tempo(&c.title, full) { return None; }
    let mut s = if names_song(&ct, &song_n, &art_n) {
        40
    } else {
        // small differences ("Pt. 2" / "Part 2"): most of a longer name must still be there
        let toks: Vec<&str> = song_n.split(' ').collect();
        let hit = toks.iter().filter(|t| has_word(&ct, t)).count();
        if toks.len() < 3 || hit * 4 < toks.len() * 3 { return None; }
        (30 * hit / toks.len()) as i32
    };
    let artist_ok = !art_n.is_empty()
        && (has_phrase(&ca, &art_n) || has_phrase(&ct, &art_n) || ca.replace(' ', "").contains(&art_n.replace(' ', "")));
    let diff = (len_ms > 0 && c.duration_ms > 0).then(|| len_ms.abs_diff(c.duration_ms));
    let longer = c.duration_ms > len_ms;
    if diff.is_some_and(|d| d > MUCH_LONGER_MS) {
        // the song comes first in it: what cannot be entered later is played from its start
        let first = ct.find(&song_n).is_some_and(|i| i <= art_n.len() + 4) || ct.starts_with(&art_n);
        // "Atom" is enough of "Atom Chanakan": the rest is often written in Thai
        let short = art_n.split_once(' ').is_some_and(|(a, _)| a.len() >= 4 && a.is_ascii() && has_word(&ct, a));
        if !by_ear || !longer || !first || !(artist_ok || short || nearly_named(&ct, &art_n)) || MIXES.iter().any(|w| has_phrase(&ct, w) && !has_phrase(full, w)) { return None; }
        s -= 30;
    }
    if by_ear && !artist_ok {
        if diff.is_some_and(|d| d > 6_000 && !longer) { return None; }
        s -= 5;
    } else if !artist_ok {
        let same_length = diff.is_some_and(|d| d <= if art_n.is_empty() { 5_000 } else { 3_000 });
        if !same_length || !(art_n.is_empty() || nameless_match(&c.title, &song_n, &art_n)) || renamed(c, &song_n) { return None; }
    }
    // another version of the song is the wrong audio, however well the rest agrees
    if !c.doubtful && other_version(c, full) || !by_ear && lacks_version(c, &song_n, artist_ok) { return None; }
    if artist_ok { s += 25; }
    // uploaded by the artist's own account
    if !art_n.is_empty() && ca == art_n { s += 10; }
    let much_longer = by_ear && diff.is_some_and(|d| d > MUCH_LONGER_MS);
    if let Some(d) = diff.filter(|_| !much_longer) {
        s += if d <= 3_000 { 30 } else if d <= 8_000 { 20 } else if d <= 20_000 { 8 } else if d > 60_000 { -20 } else { 0 };
    }
    if c.preview_only { s -= 60; }
    // in a much longer upload those are the names of the other songs
    s -= if much_longer { 0 } else { 20 * extra_words(&c.title, full).min(3) as i32 };
    Some(s)
}

pub(super) fn best<'a>(cands: &'a [Cand], pairs: &[(String, String)], full: &str, len_ms: u64, min: i32) -> Option<(i32, &'a Cand)> {
    cands.iter()
        .filter_map(|c| pairs.iter().filter_map(|(a, s)| score(c, s, a, full, len_ms)).max().map(|s| (s, c)))
        .filter(|(s, _)| *s >= min)
        // equal scores: the one of better quality, else keep the search engine's order (its first answer is the popular one)
        .rev()
        .max_by_key(|(s, c)| (*s, !c.low))
}

/// 'Song (From "Film")' -> "film", normalised. In the title of a video "Hozier - From Eden" is a song.
fn film_of(title: &str, video: bool) -> Option<String> {
    let low = title.to_lowercase();
    let (i, open) = ["(from ", "[from ", " - from "].iter().find_map(|o| Some((low.find(o)?, o)))?;
    if video && open.starts_with(' ') && !low[..i].contains(" - ") && !from_quoted(&low[i + 3..]) { return None; }
    let rest = &low[i + open.len()..];
    const QUOTES: [char; 4] = ['"', '\u{201c}', '\u{201d}', '\u{201e}'];
    let film = norm(match rest.strip_prefix(QUOTES) { Some(r) => r.split(QUOTES).next()?, None => rest.split([')', ']']).next()? });
    (film.chars().count() >= 4).then_some(film)
}

/// a name of so many words is that of one song, whoever is said to have made it
const LONG_NAME: usize = 8;
const STAND_IN_MS: u64 = 3_000;

/// Nothing bears the names of the song and of the artist. As long as the song and named after it, what else can tell that it
/// is this one: the film it is from ("Fast & Furious 5": the artist sings what somebody else sang in it), or a long name.
fn stand_in<'a>(cands: &'a [Cand], pairs: &[(String, String)], film: Option<&str>, full: &str, len_ms: u64) -> Option<&'a Cand> {
    let song = norm(&pairs.first()?.1);
    let words: Vec<&str> = song.split(' ').collect();
    let fits = |c: &&Cand| len_ms > 0 && !c.preview_only && !c.doubtful && c.duration_ms.abs_diff(len_ms) <= STAND_IN_MS && !other_version(c, full) && !renamed(c, &song);
    let of_film = |c: &&Cand| film.is_some_and(|f| has_phrase(&norm(&c.title), &song) && has_phrase(&norm(&format!("{} | {}", c.title, c.author)), f));
    let long = |c: &&Cand| {
        let t = norm(&c.title);
        words.len() >= LONG_NAME && !unspaced(&song) && pace(&t) == pace(&song) && words.iter().filter(|w| has_word(&t, w)).count() * 10 >= words.len() * 9
    };
    cands.iter().filter(fits).find(of_film).or_else(|| cands.iter().filter(fits).find(long))
}

/// the one that is this song beyond doubt by its name, artist and length
pub(super) fn surely<'a>(cands: &'a [Cand], pairs: &[(String, String)], full: &str, len_ms: u64) -> Option<&'a Cand> {
    // YouTube Music names the artist apart from the title: a namesake by somebody else is another song
    best(cands, pairs, full, len_ms, SURE).map(|b| b.1).filter(|c| pairs.iter().any(|(a, _)| !a.is_empty() && has_phrase(&norm(&c.author), &norm(a))))
}

/// Which of `cands` is the song of the video `title`, whatever their lengths: neither may name a version that the other does not.
pub(super) fn same_song<'a>(cands: &'a [Cand], title: &str, author: &str) -> Option<&'a Cand> {
    let title = &without_cover_credit(title, author);
    let pairs = parse_pairs(youtubemusic::VIDEO, title, author);
    let full = norm(&format!("{title} {author}"));
    let video = Cand { title: title.to_string(), author: author.to_string(), duration_ms: 0, preview_only: false, url: String::new(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
    cands.iter().find(|c| {
        let named = |a: &str, s: &str| !a.is_empty() && score(c, s, a, &full, 0).is_some_and(|n| n >= SAME_SONG);
        // how well the video's title fits the song's own names
        let own = |least: i32| parse_pairs("youtubemusic", &c.title, &c.author).iter()
            .any(|(a, s)| score(&video, s, a, &norm(&format!("{} {}", c.title, c.author)), 0).is_some_and(|n| n >= least));
        // The title may name the artist in more words ("Cake SERIOUS BACON"). Then it must say little else.
        pairs.iter().any(|(a, s)| named(a, s)) && own(i32::MIN) || pairs.iter().any(|(_, s)| named(&first_artist(&c.author), s)) && own(SAME_SONG - 20)
    })
}

/// "Song - Singer (cover Somebody)" on the singer's own channel: the shops list it as the singer's song.
fn without_cover_credit(title: &str, author: &str) -> String {
    let (low, tight) = (title.to_ascii_lowercase(), |s: &str| norm(s).replace(' ', ""));
    let Some(i) = low.find("(cover ").filter(|i| !low[i + 7..].starts_with("by ")) else { return title.to_string() };
    let Some(j) = low[i..].find(')').map(|j| i + j) else { return title.to_string() };
    let singer = title[..i].rsplit(" - ").next().map(tight).unwrap_or_default();
    if singer.is_empty() || !tight(author).contains(&singer) { return title.to_string(); }
    format!("{}{}", title[..i].trim_end(), &title[j + 1..])
}

/// Uploads of each service that are compared by sound. Measured on 72 songs: the first true copy is among the first five.
const FROM_SOUNDCLOUD: usize = 6;
const FROM_AUDIUS: usize = 6;
const FROM_ARCHIVE: usize = 8;
/// and as many that are much longer than the song
const MUCH_LONGER: usize = 2;
/// and as many that only their name speaks against, when they are as long as the song
const DOUBTFUL: usize = 2;
pub(super) const DOUBTFUL_MS: u64 = 3_000;
/// and other versions for want of the song, about as long as it
const COVERS: usize = 3;
const COVER_MS: u64 = 20_000;
/// searches in the Internet Archive at once, one or two for each song
const ARCHIVE_JOBS: usize = 12;
/// files heard there at most
const ARCHIVE_FILES: usize = 8;

/// the `n` most likely uploads, also ones too doubtful to be played on their name alone
fn ranked(cands: &[Cand], pairs: &[(String, String)], full: &str, len_ms: u64, n: usize) -> Vec<Cand> {
    let (known_covers, cands): (Vec<Cand>, Vec<Cand>) = cands.iter().filter(|c| !c.preview_only).cloned().partition(|c| c.cover);
    let (known, cands): (Vec<Cand>, Vec<Cand>) = cands.into_iter().partition(|c| c.doubtful);
    let (known_paces, known): (Vec<Cand>, Vec<Cand>) = known.into_iter().partition(|c| c.speed != 1.0);
    let mut v: Vec<(i32, &Cand)> = cands.iter()
        .filter_map(|c| pairs.iter().filter_map(|(a, s)| rate(c, s, a, full, len_ms, true)).max().map(|s| (s, c)))
        .filter(|(s, _)| *s > 0)
        .collect();
    v.sort_by_key(|(s, c)| (-s, c.low));
    let named = |c: &Cand| pairs.iter().any(|(a, s)| score(c, s, a, full, len_ms).is_some());
    let (long, usual): (Vec<_>, Vec<_>) = v.into_iter().map(|(s, c)| Cand { hope: hope(c, s, named(c), len_ms), ..c.clone() }).partition(|c| len_ms > 0 && c.duration_ms > len_ms + MUCH_LONGER_MS);
    let mut odd = doubtful(&cands, pairs, full, len_ms);
    odd.extend(known);
    odd.truncate(DOUBTFUL);
    let mut versions: Vec<Cand> = covers(&cands, pairs, full, len_ms).into_iter().filter(|c| !odd.iter().any(|o| o.url == c.url)).collect();
    for k in known_covers { if !versions.iter().any(|c| c.url == k.url) { versions.push(k); } }
    versions.truncate(COVERS);
    let mut paces = respeeded(&cands, pairs, full, len_ms);
    for k in known_paces { if !paces.iter().any(|c| c.url == k.url) { paces.push(k); } }
    paces.truncate(RESPEEDED);
    usual.into_iter().take(n).chain(long.into_iter().take(MUCH_LONGER)).chain(odd).chain(paces).chain(versions).collect()
}

// ------------------------------------------------------------------ Audius
/// The comparison and the search by name ask the same, often at the same moment: Audius gets the question once a minute.
fn audius_search(q: &str) -> Result<Vec<Cand>, String> {
    type Answer = Arc<Mutex<Option<Result<Vec<Cand>, String>>>>;
    static ASKED: Mutex<Vec<(String, Instant, Answer)>> = Mutex::new(Vec::new());
    let answer = {
        let mut g = ASKED.lock().unwrap_or_else(|p| p.into_inner());
        g.retain(|(_, at, _)| at.elapsed() < Duration::from_secs(60));
        match g.iter().find(|(k, ..)| k == q) {
            Some((_, _, a)) => a.clone(),
            None => { let a = Answer::default(); g.push((q.to_string(), Instant::now(), a.clone())); a }
        }
    };
    let mut g = answer.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(r) = &*g { return r.clone(); }
    let r = ask_audius(q);
    *g = Some(r.clone());
    // who waited for the same answer need not wait for another silence, who comes later asks anew
    if r.is_err() { ASKED.lock().unwrap_or_else(|p| p.into_inner()).retain(|(_, _, a)| !Arc::ptr_eq(a, &answer)); }
    r
}

/// Audius full-length tracks. Skips anything gated, hidden or deleted. Never panics, errors are text.
fn ask_audius(q: &str) -> Result<Vec<Cand>, String> {
    let url = format!("{AUDIUS_API}/tracks/search?query={}&limit=15&app_name={AUDIUS_APP}", sc::enc(q));
    let v = slimjson::parse(&util::get_soon(&url, AUDIUS_LATE, AUDIUS_MOST)?, &["data", "id", "is_streamable", "is_stream_gated", "access", "stream", "is_delete", "is_unlisted",
        "title", "user", "name", "duration", "url"])?;
    let mut out = Vec::new();
    for t in v["data"].as_array().into_iter().flatten() {
        let Some(id) = t["id"].as_str() else { continue };
        if t["is_streamable"] == false || t["is_stream_gated"] == true || t["access"]["stream"] == false { continue; }
        if t["is_delete"] == true || t["is_unlisted"] == true { continue; }
        let url = format!("{AUDIUS_API}/tracks/{id}/stream?app_name={AUDIUS_APP}");
        if let Some(direct) = t["stream"]["url"].as_str() { shortcut::hint(&url, direct); }
        out.push(Cand {
            title: t["title"].as_str().unwrap_or("").to_string(),
            author: t["user"]["name"].as_str().unwrap_or("").to_string(),
            duration_ms: t["duration"].as_u64().unwrap_or(0) * 1000,
            preview_only: false,
            url,
            doubtful: false,
            speed: 1.0,
            bytes: 0,
            hope: 0,
            cover: false,
            low: 0,
        });
    }
    Ok(out)
}

// ------------------------------------------------------------------ the search itself
/// `near` and `tell` get the SoundCloud uploads that are worth comparing by sound, the likeliest first.
fn find_audio(pairs: &[(String, String)], full: &str, len_ms: u64, film: Option<&str>, near: &mut Vec<Cand>, tell: &dyn Fn(&[Cand])) -> Result<(String, bool), (String, bool)> {
    if pairs.is_empty() { return Err(("resolve: nothing to search for".to_string(), false)); }
    let mut qs = queries(pairs);
    let named = qs.len();
    // the song at its first speed, to be brought to the wanted one
    if let Some((a, s)) = pairs.first().filter(|(_, s)| pace(&norm(s)) != 0) { qs.push(format!("{a} {}", without_pace(&norm(s))).trim().to_string()); }
    let t0 = Instant::now();
    let mut transient = false;

    // 1) SoundCloud: stop at a sure match, else keep the best one of all phrasings
    let mut found: Option<(i32, usize, String)> = None;
    let mut as_long: Vec<Cand> = Vec::new();
    let (tell_us, answers) = std::sync::mpsc::channel();
    let (mut asked, mut open, mut last) = (0, 0, t0);
    // A sure match makes the other phrasings needless, so each is asked a moment after the one before. On a small host only
    // when that has its answer.
    let apart = |last: Instant| if cpushare::thrifty() { Duration::MAX } else { APART.saturating_sub(last.elapsed()) };
    loop {
        if t0.elapsed() > BUDGET { transient = true; break; }
        if asked < qs.len() && (open == 0 || apart(last).is_zero()) {
            let (tx, q, i, nice) = (tell_us.clone(), qs[asked].clone(), asked, cpushare::is_background());
            let ask = move || { if nice { cpushare::set_background(); } let _ = tx.send((i, sc::search_streamable(&q, SEARCH_RESULTS))); };
            if open == 0 && asked + 1 == qs.len() || cpushare::thrifty() { ask() } else if let Err(e) = std::thread::Builder::new().name("aw-search".to_string()).spawn(ask) { tracing::debug!("resolve: no thread for a search: {e}"); transient = true; asked += 1; continue; }
            (asked, open, last) = (asked + 1, open + 1, Instant::now());
            continue;
        }
        if open == 0 { break; }
        let left = BUDGET.saturating_sub(t0.elapsed());
        let Ok((i, r)) = answers.recv_timeout(if asked < qs.len() { left.min(apart(last)) } else { left }) else { continue };
        open -= 1;
        match r {
            Ok(v) => {
                let cands: Vec<Cand> = v.iter().map(from_sc).collect();
                for c in ranked(&cands, pairs, full, len_ms, FROM_SOUNDCLOUD) { if !near.iter().any(|n| n.url == c.url && n.speed == c.speed) { near.push(c); } }
                *near = ranked(near, pairs, full, len_ms, FROM_SOUNDCLOUD);
                let named = if i < named { best(&cands, pairs, full, len_ms, MIN_SC) } else { None };
                for t in v.iter().filter(|t| near.iter().chain(named.map(|n| n.1)).any(|c| c.url == t.permalink)) { sc::expect(t); }
                tell(near);
                if let Some((s, c)) = named {
                    if s >= SURE { return Ok((c.url.clone(), true)); }
                    // of equal ones that of the first phrasing, whichever answered first
                    if found.as_ref().is_none_or(|(old, n, _)| (s, *n) > (*old, i)) { found = Some((s, i, c.url.clone())); }
                }
                as_long.extend(cands.into_iter().filter(|c| c.duration_ms.abs_diff(len_ms) <= STAND_IN_MS));
            }
            Err(e) => { tracing::debug!("resolve: soundcloud search failed: {e}"); transient = true; }
        }
    }

    if let Some((_, _, url)) = found { return Ok((url, !transient)); }

    // 2) Audius: only the two most specific phrasings, stricter threshold
    let mut tried_audius = false;
    if fallback_enabled() {
        tried_audius = true;
        for q in qs[..named].iter().take(2) {
            if t0.elapsed() > BUDGET { transient = true; break; }
            match audius_search(q) {
                Ok(cands) => {
                    if let Some((_, c)) = best(&cands, pairs, full, len_ms, MIN_AUDIUS) {
                        tracing::info!(easy = "", "resolve: no SoundCloud match for \"{}\", using Audius \"{}\"", qs[0], c.title);
                        return Ok((c.url.clone(), !transient));
                    }
                }
                Err(e) => { tracing::debug!("resolve: audius search failed: {e}"); transient = true; }
            }
        }
    }

    if let Some(c) = stand_in(&as_long, pairs, film, full, len_ms) {
        tracing::info!(icon = "🔎", easy = %say!(en: "\"{q}\" was not found by name, the closest is \"{f}\" by {a}", th: "ไม่เจอชื่อ \"{q}\" ตรงๆ ที่ใกล้ที่สุดคือ \"{f}\" ของ {a}", es: "\"{q}\" no se encontró por nombre, lo más parecido es \"{f}\" de {a}", q = qs[0], f = c.title, a = c.author), "resolve: nothing for \"{}\", \"{}\" by {} is the likeliest", qs[0], c.title, c.author);
        return Ok((c.url.clone(), !transient));
    }

    let shown = qs.first().cloned().unwrap_or_default();
    let also = if tried_audius { " (also tried Audius)" } else { "" };
    Err((format!("no playable SoundCloud match found for \"{shown}\"{also}"), !transient))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// How long a player waits for its audio, with the real services. One line per song: title, artist, length in ms.
    /// AW_LATENCY_SONGS=songs.tsv cargo test --release -p aw-server play_latency -- --ignored --nocapture
    #[test]
    #[ignore = "uses the network"]
    fn play_latency() {
        if std::env::var_os("AW_LATENCY_LOG").is_some() { let _ = tracing_subscriber::fmt().with_max_level(tracing::Level::DEBUG).with_ansi(false).try_init(); }
        let _ = sc::search_streamable("warm up", 1);
        let list = std::fs::read_to_string(std::env::var("AW_LATENCY_SONGS").expect("AW_LATENCY_SONGS")).unwrap();
        let mut took = Vec::new();
        for l in list.lines().filter(|l| !l.starts_with('#')) {
            let f: Vec<&str> = l.split('\t').collect();
            let url = play_url("deezer", f[0], f[1], f[2].parse().unwrap());
            let t = Instant::now();
            let r = resolve_play_url(&url).unwrap();
            let found = t.elapsed().as_secs_f32();
            // as the player does: open it and read the first second or so
            let opened = r.as_ref().map_err(String::clone).and_then(|u| aw_engine::sources::open_url(u)).and_then(|(mut s, _)| s.read_exact(&mut [0u8; 16 * 1024]).map_err(|e| e.to_string()));
            let s = t.elapsed().as_secs_f32();
            if opened.is_ok() { took.push(s); }
            println!("PLAY {s:5.2} s  found {found:.2}  {:?}  {} - {}  {}", verdict(&url[PREFIX.len()..]).map(|v| v.1), f[1], f[0], r.unwrap_or_else(|e| e));
            // longer than the comparison: what it finds after the answer counts for the next time
            std::thread::sleep(Duration::from_millis(500));
        }
        took.sort_by(f32::total_cmp);
        let at = |p: usize| took[(took.len() - 1) * p / 100];
        println!("TOTAL {} songs: median {:.2} s, 90 % {:.2} s, slowest {:.2} s, over 2 s: {}, over 3 s: {}", took.len(), at(50), at(90), at(100),
            took.iter().filter(|t| **t > 2.0).count(), took.iter().filter(|t| **t > 3.0).count());
    }

    #[test]
    fn youtube_title_is_cleaned_and_both_orders_are_tried() {
        let p = parse_pairs("youtube", "Artist - Song (Official Video) | Some Channel", "Artist VEVO");
        assert_eq!(p[0], ("Artist".to_string(), "Song".to_string()));
        assert_eq!(p[1], ("Song".to_string(), "Artist".to_string()));
    }

    #[test]
    fn feat_and_extra_artists_are_dropped_for_the_search() {
        let p = parse_pairs("spotify", "Song (feat. Guest)", "Main Artist, Guest");
        assert_eq!(p[0], ("Main Artist".to_string(), "Song".to_string()));
    }

    #[test]
    fn guests_in_a_bracket_with_something_else() {
        assert_eq!(core_song("Get Lucky (Radio Edit - feat. Pharrell Williams and Nile Rodgers)"), "Get Lucky (Radio Edit)");
        assert_eq!(core_song("Song [Club Mix feat. X]"), "Song [Club Mix]");
        for whole in ["Song (feat. X)", "Song [ft. X] ", "Song feat. X", "Song - feat. X"] { assert_eq!(core_song(whole), "Song"); }
        assert_eq!(core_song("Song (Live) (feat. X)"), "Song (Live)");
        // what Deezer answers to "spsearch:daft punk get lucky"
        let (title, author) = ("Get Lucky (Radio Edit - feat. Pharrell Williams and Nile Rodgers)", "Daft Punk");
        let (pairs, full) = names_of("deezer", title, author);
        let song = |s: &str| ("Daft Punk".to_string(), s.to_string());
        assert_eq!(pairs, [song("Get Lucky (Radio Edit)"), song("Get Lucky")]);
        assert_eq!(queries(&pairs)[..2], ["Daft Punk Get Lucky (Radio Edit)", "Daft Punk Get Lucky"]);
        // Spotify writes it like this
        assert_eq!(names_of("spotify", "Titanium - Radio Edit", "David Guetta, Sia").0, [("David Guetta".to_string(), "Titanium - Radio Edit".to_string()), ("David Guetta".into(), "Titanium".into())]);
        // uploads that do not say which version they are
        let c = |title: &str, ms| Cand { title: title.into(), author: "Uploader".into(), duration_ms: ms, preview_only: false, url: title.into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let cands = [c("Daft Punk - Get Lucky", 369_000), c("Daft Punk - Get Lucky (Original)", 246_400), c("Daft Punk - Get Lucky (Someone Remix)", 248_000)];
        let got = best(&cands, &pairs, &full, 248_000, i32::MIN).map(|(_, c)| c.title.as_str());
        assert_eq!(got, Some("Daft Punk - Get Lucky (Original)"), "the length tells the radio edit from the long version");
    }

    #[test]
    fn tail_noise_without_brackets_is_cut() {
        assert_eq!(cut_tail_noise("Song - Artist Official Music Video"), "Song - Artist");
        assert_eq!(cut_tail_noise("Video"), "Video");
    }

    #[test]
    fn queries_have_no_repeats() {
        let p = parse_pairs("youtube", "Artist - Song", "x");
        let q = queries(&p);
        assert_eq!(q.len(), 3, "{q:?}");
    }

    #[test]
    fn live_penalty_only_for_the_whole_word() {
        assert!(!has_word("alive again", "live"));
        assert!(has_word("song live at x", "live"));
        assert!(has_word("a sped up mix", "sped up"));
    }

    #[test]
    fn exact_title_and_artist_beats_a_remix() {
        let twins = |low: [bool; 3]| [0, 1, 2].map(|i| Cand { title: "Artist - Song".into(), author: "Uploader".into(), duration_ms: 200_000, preview_only: false, url: i.to_string(), doubtful: false, speed: 1.0, bytes: 0, low: low[i] as u8, hope: 0, cover: false });
        let pick = |low| { let c = twins(low); best(&c, &[("Artist".into(), "Song".into())], "song artist", 200_000, 0).unwrap().1.url.clone() };
        assert_eq!([pick([true, false, false]), pick([false, true, false]), pick([true; 3])], ["1", "0", "0"], "of equal names the one of better quality");
        let good = Cand { title: "Song".into(), author: "Artist".into(), duration_ms: 200_000, preview_only: false, url: "good".into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let remix = Cand { title: "Song (Some Remix)".into(), author: "Artist".into(), duration_ms: 200_000, preview_only: false, url: "remix".into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let pairs = vec![("Artist".to_string(), "Song".to_string())];
        let cands = vec![remix, good];
        let b = best(&cands, &pairs, &norm("Song Artist"), 200_000, MIN_SC).unwrap();
        assert_eq!(b.1.url, "good");
    }

    #[test]
    fn the_artist_or_the_length_alone_is_not_a_match() {
        let c = |title: &str, author: &str, ms| Cand { title: title.into(), author: author.into(), duration_ms: ms, preview_only: false, url: "u".into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let get = |c: &Cand| score(c, "Song", "Artist", "song artist", 200_000);
        assert_eq!(get(&c("Other Tune", "Artist", 200_000)), None, "same artist and length, different song");
        assert_eq!(get(&c("Song", "Someone Else", 150_000)), None, "same name, other artist and length");
        assert_eq!(get(&c("Songbird", "Artist", 200_000)), None, "part of a word");
        assert!(get(&c("Song", "Artist", 200_000)).unwrap() >= SURE);
        assert!(get(&c("Song", "Uploader", 201_000)).is_some(), "right name and length");
        assert_eq!(get(&c("Song (Some Remix)", "Artist", 200_000)), None);
        assert!(get(&c("Song (Radio Edit)", "Artist", 200_000)).is_some());
    }

    #[test]
    fn noise_words_are_whole_words() {
        for t in ["Song (Official Video)", "Song [Lyrics]", "Song (M/V)", "Song 【OFFICIAL MV】", "Song (OfficialMV)", "Song [4K HD]"] {
            assert_eq!(strip_noise(t), "Song", "{t}");
        }
        for t in ["Song (Birthday Remix)", "Song (Eclipse)", "Song (The Musical)", "Song (feat. X)"] { assert_eq!(strip_noise(t), t); }
    }

    #[test]
    fn a_missing_artist_is_not_searched_for() {
        let p = parse_pairs("youtube", "Some Song", "Unknown");
        assert_eq!(queries(&p), ["Some Song"]);
    }

    #[test]
    fn another_artist_with_the_same_length_is_another_song() {
        let get = |title: &str, song: &str, artist: &str| {
            let c = Cand { title: title.into(), author: "Uploader".into(), duration_ms: 201_000, preview_only: false, url: "u".into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
            score(&c, song, artist, &norm(&format!("{song} {artist}")), 200_000)
        };
        assert_eq!(get("DIE FOR YOU featuring Stevie Rain TRANCE ROCK", "Die For You", "The Weeknd"), None);
        assert_eq!(get("Somebody - Die For You", "Die For You", "The Weeknd"), None);
        assert!(get("Die For You (Official Audio)", "Die For You", "The Weeknd").is_some());
        assert!(get("แสงสุดท้าย - บอดี้สแลม", "แสงสุดท้าย", "Bodyslam").is_some(), "the artist in another script");
        assert!(get("แสง สุดท้าย", "แสงสุดท้าย", "บอดี้สแลม").is_some(), "spaces do not matter in Thai");
        assert_eq!(get("แสงสุดท้าย - วงอื่น", "แสงสุดท้าย", "บอดี้สแลม"), None);
    }

    #[test]
    fn versions_that_name_their_maker_are_not_the_song() {
        let get = |title: &str, song: &str, full: &str, ms| {
            let c = Cand { title: title.into(), author: "Uploader".into(), duration_ms: ms, preview_only: false, url: "u".into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
            score(&c, song, "Justin Bieber", &norm(full), 227_000).filter(|s| *s >= MIN_SC)
        };
        let beat = "Beauty and a Beat (feat. Nicki Minaj) Justin Bieber";
        for t in ["Justin Bieber, Nicki Minaj - Beauty And A Beat (KONSTRUKT REBUILD)", "Beauty And A Beat BALLAD - Justin bieber", "Justin Bieber - Beauty And A Beat (Some Body)", "Justin Bieber - Beauty And A Beat [FREE DL]"] {
            assert_eq!(get(t, "Beauty and a Beat", beat, 232_000), None, "{t}");
        }
        for t in ["Justin Bieber ft. Nicki Minaj - Beauty And A Beat (Official Video) HD", "01 Beauty And A Beat - Justin Bieber (mp3)"] {
            assert!(get(t, "Beauty and a Beat", beat, 228_000).is_some_and(|s| s >= SURE), "{t}");
        }
        assert_eq!(extra_words("Justin Bieber - Baby ft. Ludacris (Knight Club Mix)", "baby justin bieber"), 3, "the guest is not counted");
        assert_eq!(extra_words("The Weeknd - Starboy ft. Daft Punk Somebody Else", "starboy feat daft punk the weeknd"), 2, "known guests: the rest counts");
        assert_eq!(extra_words("แสงสุดท้าย - บอดี้สแลม [Official MV]", "แสงสุดท้าย bodyslam"), 0);
    }

    #[test]
    fn a_late_search_by_name_does_not_replace_the_true_copy() {
        let hit = |url: &str, sound| Hit { at: SystemTime::now(), url: url.into(), sound, cands: vec![] };
        cache_put("late-test", hit("https://true", Some(Verdict::TrueCopy)));
        cache_put("late-test", hit("https://name", None));
        assert_eq!(verdict("late-test"), Some(("https://true".to_string(), Verdict::TrueCopy)));
        forget(&format!("{PREFIX}late-test"));
        cache_put("late-test", hit("https://name", None));
        assert_eq!(verdict("late-test"), None, "matched by name only: not settled");
        assert!(known("late-test"));
    }

    #[test]
    fn a_song_is_known_again_when_its_last_resort_url_is_signed_anew() {
        let token = |f| play_url_with_fallback("deezer", "Signed", "Artist", 1000, f).strip_prefix(PREFIX).unwrap().to_string();
        let (a, b) = (token(Some("https://cdn.example/p.mp3?exp=1")), token(Some("https://cdn.example/p.mp3?exp=2")));
        assert_ne!(a, b);
        cache_put(&a, Hit { at: SystemTime::now(), url: "https://song".into(), sound: Some(Verdict::TrueCopy), cands: vec![] });
        assert_eq!(verdict(&b), Some(("https://song".to_string(), Verdict::TrueCopy)));
        assert_eq!(verdict(&token(None)).map(|v| v.1), Some(Verdict::TrueCopy));
        let other = play_url("deezer", "Signed", "Artist", 2000);
        assert_eq!(verdict(other.strip_prefix(PREFIX).unwrap()), None, "another length is another track");
        forget(&format!("{PREFIX}{b}"));
        assert_eq!(verdict(&a), None);
    }

    #[test]
    fn who_was_only_looked_for_by_name_is_still_listened_for() {
        // measured: a playlist is looked up by name ahead of time, and "Beauty and a Beat" failed for five minutes after that
        let t = play_url("deezer", "Name Only", "Nobody", 1000);
        let t = t.strip_prefix(PREFIX).unwrap();
        MISSES.lock().unwrap().get_or_insert_with(HashMap::new).insert(key_of(t), Miss { at: Instant::now(), why: "no match".into(), heard_until: None, cands: vec![upload("Name Only", "x", 1000)] });
        assert!(known(t) && !missed(t), "its name need not be looked for again, its sound has to be");
        let told = std::cell::Cell::new(0);
        assert_eq!((by_name(t, &|c| told.set(c.len())), told.get()), (Err("no match".to_string()), 1), "what was found is there to be heard");
        nothing_heard(t, true);
        assert!(missed(t));
    }

    #[test]
    fn the_next_tracks_of_a_playlist_are_known() {
        let t: Vec<String> = (0..5).map(|i| play_url("deezer", &format!("Follow {i}"), "Artist", 1000)[PREFIX.len()..].to_string()).collect();
        {
            let mut g = FOLLOWS.lock().unwrap();
            let m = g.get_or_insert_with(HashMap::new);
            for w in t.windows(2) { m.insert(hash_of(&w[0]), w[1].clone()); }
        }
        assert_eq!(following(&t[0], 3), t[1..4]);
        assert_eq!(following(&t[0], 3), t[1..4], "also when it is played again");
        assert_eq!(following(&t[3], 3), t[4..]);
        assert!(following(&t[4], 3).is_empty());
        // a list that begins again
        FOLLOWS.lock().unwrap().as_mut().unwrap().insert(hash_of(&t[4]), t[0].clone());
        assert_eq!(following(&t[3], 9).len(), 5);
    }

    #[test]
    fn a_track_is_compared_once_at_a_time() {
        let start = |token, max| Running::start(token, max, false).map(|(r, _)| r);
        let Some(Ok(a)) = start("run-test", usize::MAX) else { panic!("the first") };
        let Some(Err(same)) = start("run-test", 1) else { panic!("it is being compared") };
        assert!(Arc::ptr_eq(&a.1, &same));
        assert!(start("run-test-2", 1).is_none(), "no room");
        drop(a);
        let long = Duration::from_secs(9);
        assert!(same.best_in_time(Instant::now(), Patience { for_the_best: long, for_the_recording: long, for_a_respeeded_one: Duration::ZERO, for_a_copy: long, for_a_likely_one: long, for_a_hopeful_one: long, at_all: long, for_each: long }).is_none(), "who waits is told that it is over");
        assert!(matches!(start("run-test", usize::MAX), Some(Ok(_))));
    }

    #[test]
    fn music_to_sing_to_is_named_after_its_tempo() {
        for t in ["Rain Zone -  MAIYARAP 95.00", "Living Death - PUN L 102.00 -1"] { assert!(names_tempo(t, "rain zone maiyarap"), "{t}"); }
        for t in ["Kaytranada - 99.99", "Song 31.12.2026", "Song 3.45", "Song 320.00", "Song 24.7", "ก่อนตาย 95", "Song v1.50"] { assert!(!names_tempo(t, "99 99 kaytranada"), "{t}"); }
        let c = Cand { title: "Rain Zone - MAIYARAP 95.00".into(), author: "x".into(), duration_ms: 200_000, preview_only: false, url: "u".into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let pairs = [("Maiyarap".to_string(), "Rain Zone".to_string())];
        assert!(ranked(std::slice::from_ref(&c), &pairs, "rain zone maiyarap", 200_000, 9).is_empty());
        assert_eq!(ranked(&[Cand { title: "Rain Zone - MAIYARAP".into(), ..c }], &pairs, "rain zone maiyarap", 200_000, 9).len(), 1);
    }

    #[test]
    fn covers_are_offered_for_want_of_the_song() {
        let c = |title: &str, ms| Cand { title: title.into(), author: "Uploader".into(), duration_ms: ms, preview_only: false, url: title.into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let pairs = vec![("Palmy".to_string(), "หลุมอากาศ".to_string())];
        let all = [c("หลุมอากาศ Cover", 274_000), c("Palmy - หลุมอากาศ (Live)", 270_000), c("หลุมอากาศ 8D", 267_000), c("หลุมอากาศ remix", 180_000), c("EP.61 หลุมอากาศ cover", 860_000), c("อื่นๆ cover", 267_000)];
        let got = ranked(&all, &pairs, "หลุมอากาศ palmy", 267_000, 6);
        assert_eq!(got.iter().map(|c| c.title.as_str()).collect::<Vec<_>>(), ["Palmy - หลุมอากาศ (Live)", "หลุมอากาศ Cover"]);
        assert!(got.iter().all(|c| c.cover && c.doubtful && c.hope == 0));
        // known from the search before: still covers, and there once
        let again = ranked(&[got, all.to_vec()].concat(), &pairs, "หลุมอากาศ palmy", 267_000, 6);
        assert_eq!((again.len(), again.iter().filter(|c| c.cover).count()), (2, 2));
    }

    #[test]
    fn doubtful_uploads_are_heard_but_not_other_versions() {
        let c = |title: &str, ms| Cand { title: title.into(), author: "Uploader".into(), duration_ms: ms, preview_only: false, url: title.into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let pairs = vec![("Artist".to_string(), "Song".to_string())];
        let all = [c("Song Remix - Artist", 200_000), c("Artist Song Color Coded Words", 200_000), c("Artist - Song", 200_000), c("Other", 200_000)];
        let got = |n| ranked(&all, &pairs, "song artist", 200_000, n).into_iter().map(|c| c.title).collect::<Vec<_>>();
        assert_eq!(got(4), ["Artist - Song", "Artist Song Color Coded Words", "Song Remix - Artist"]);
        assert_eq!(got(1), ["Artist - Song", "Song Remix - Artist"]);
        assert!(best(&all[1..2], &pairs, "song artist", 200_000, MIN_AUDIUS).is_none(), "its name alone is not enough");
    }

    #[test]
    fn what_is_heard_need_not_name_the_artist_or_end_with_the_song() {
        let c = |title: &str, ms| Cand { title: title.into(), author: "Uploader".into(), duration_ms: ms, preview_only: false, url: title.into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let pairs = vec![("The Weeknd".to_string(), "Die For You".to_string())];
        let full = "die for you the weeknd";
        let heard = |title: &str, ms| !ranked(&[c(title, ms)], &pairs, full, 260_000, 9).is_empty();
        // measured: true copies that were never listened to
        assert!(heard("The Weekend - Die For You 13minutes ver", 781_000) && heard("1-07 Die For You", 258_000) && heard("Die For You ft. Somebody", 324_000));
        assert!(heard("Die For You//Starboy//Reminder - The Weeknd", 1_170_000), "an album in one piece");
        for (t, ms) in [("Die For You", 200_000), ("Die For You 1 hour", 3_600_000), ("The Weeknd mix: Die For You", 3_600_000), ("Starboy, Reminder, Secrets, Die For You - The Weeknd", 1_170_000), ("The Weeknd - Die For You (AI cover)", 260_000), ("The Weeknd - Die For You instrumental 1 hour", 3_600_000)] {
            assert!(!heard(t, ms), "{t}");
        }
        assert!(best(&[c("The Weekend - Die For You 13minutes ver", 781_000), c("Die For You ft. Somebody", 324_000)], &pairs, full, 260_000, 0).is_none(), "but not played on their names");
        // long ones take no place from the others
        let all: Vec<Cand> = (0..5).map(|i| c(&format!("The Weeknd - Die For You {i}"), 260_000 + i * 200_000)).collect();
        assert_eq!(ranked(&all, &pairs, full, 260_000, 1).iter().map(|c| c.duration_ms).collect::<Vec<_>>(), [260_000, 460_000, 660_000]);
    }

    #[test]
    fn a_name_may_have_a_letter_wrong() {
        for t in ["the weekend starboy", "x the weeknds", "the weekns", "the weeknd"] { assert!(nearly_named(t, "the weeknd"), "{t}"); }
        for t in ["the weekday", "weeknd", "", "the week"] { assert!(!nearly_named(t, "the weeknd"), "{t}"); }
        assert!(!nearly_named("adela", "adele"), "too short to be sure");
        assert_eq!(norm("Young Dumb & Broke"), norm("young dumb and broke"));
    }

    #[test]
    fn a_name_that_speaks_against_an_upload_leaves_it_to_the_sound() {
        let c = |title: &str, author: &str, ms| Cand { title: title.into(), author: author.into(), duration_ms: ms, preview_only: false, url: title.into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let heard = |title: &str, author: &str, ms, artist: &str, song: &str| {
            ranked(&[c(title, author, ms)], &parse_pairs("deezer", song, artist), &norm(&format!("{song} {artist}")), 192_000, 9).first().filter(|c| !c.cover).map(|c| c.doubtful)
        };
        // measured: true copies whose names were enough to refuse them
        let kasih = "DJ KASIH ARAHAN - LIKIN BREAT FULL SONG SLOW BASS STYLE TANTE V2 VIRAL 2026 _ KHARIS SOPAN";
        assert_eq!(heard(kasih, "Uploader", 192_100, "DJ Likin Breat & Kharis Sopan", "Kasih Arahan (Kharis Sopan Mix)"), Some(true));
        assert_eq!(heard("Ariana Grande - bye [Altare Remix] (Cover)", "Altare", 192_000, "Altare", "bye"), Some(true));
        assert_eq!(heard("Chaeroel - Masa Lalu (sped up)", "x", 192_000, "Chaeroel", "Masa Lalu (Speed Up)"), Some(false), "the same words");
        for (t, ms) in [("Altare - bye (cover)", 200_000), ("Altare - bye (8D)", 192_000), ("Altare - bye (live)", 192_000), ("Altare - bye (remix) bass boosted", 192_000)] { assert_eq!(heard(t, "x", ms, "Altare", "bye"), None, "{t}"); }
        // the name alone never lets one play, and the maker's own account comes before others
        let all = [c("bye - Altare remix one", "x", 192_000), c("bye - Altare remix two", "y", 192_000), c("Ariana Grande - bye [Altare Remix] (Cover)", "Altare", 192_000)];
        let pairs = parse_pairs("deezer", "bye", "Altare");
        assert!(best(&all, &pairs, "bye altare", 192_000, 0).is_none());
        let got = ranked(&all, &pairs, "bye altare", 192_000, 9);
        assert_eq!((got[0].author.as_str(), got.iter().map(|c| c.cover).collect::<Vec<_>>()), ("Altare", vec![false, false, true]));
        // offered again with the next search: still doubtful, still only two and the cover
        let again = ranked(&[got, all.to_vec()].concat(), &pairs, "bye altare", 192_000, 9);
        assert!(again.len() == 3 && again.iter().all(|c| c.doubtful));
    }

    #[test]
    fn an_upload_at_another_speed_is_heard_when_name_and_length_say_so() {
        let c = |title: &str, ms| Cand { title: title.into(), author: "Uploader".into(), duration_ms: ms, preview_only: false, url: title.into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let speed = |title: &str, ms, song: &str| {
            let (pairs, full) = (parse_pairs("spotify", song, "Altare.alt"), norm(&format!("{song} Altare.alt")));
            let v = ranked(&[c(title, ms)], &pairs, &full, 249_000, 9);
            // offered again with the next search it stays what it is
            assert_eq!(ranked(&v, &pairs, &full, 249_000, 9).iter().filter(|c| c.speed != 1.0).count(), v.iter().filter(|c| c.speed != 1.0).count(), "{title}");
            v.iter().find(|c| c.speed != 1.0).map(|c| (c.speed * 100.0).round() as i32)
        };
        // measured: the only uploads of the song, and its true copy when they are played 1.11 times as fast
        assert_eq!(speed("Altare.alt Into You (Slowed)", 276_700, "Into You"), Some(111));
        assert_eq!(speed("Altare.alt - Into You (super slowed)", 294_000, "Into You"), Some(118));
        assert_eq!(speed("Altare.alt - Into You (sped up)", 210_000, "Into You"), Some(84));
        assert_eq!(speed("Altare.alt - Into You", 280_000, "Into You - Sped Up"), Some(112), "the song itself, for its fast version");
        assert_eq!(speed("Altare.alt - Into You", 225_000, "Into You (Slowed)"), Some(90));
        assert_eq!(speed("Altare.alt - Into You (Slowed)", 276_700, "Into You (Super Slowed)"), Some(111), "both slowed, by different amounts");
        for (t, ms, song) in [("Altare.alt - Into You (slowed)", 210_000, "Into You"), ("Altare.alt - Into You (sped up)", 280_000, "Into You"), ("Altare.alt - Into You", 276_700, "Into You"), ("Altare.alt - Into You (slowed)", 251_000, "Into You"),
            ("Altare.alt - Into You (slowed + reverb)", 276_700, "Into You"), ("Altare.alt - Into You (slowed remix)", 276_700, "Into You"), ("Another Song (slowed)", 276_700, "Into You"), ("Altare.alt - Into You (slowed)", 500_000, "Into You")] {
            assert_eq!(speed(t, ms, song), None, "{t} for {song}");
        }
        assert_eq!((without_pace("into you super slowed"), without_pace("super song sped up"), pace("slow down"), pace("into you")), ("into you".into(), "super song".into(), -1, 0));
    }

    #[test]
    fn an_upload_that_was_renamed_is_not_trusted() {
        let c = |title: &str, author: &str, url: &str| Cand { title: title.into(), author: author.into(), duration_ms: 197_000, preview_only: false, url: format!("https://soundcloud.com/{url}"), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let get = |c: &Cand| score(c, "Danza Kuduro", "Boricua Boys", "danza kuduro boricua boys", 198_000);
        assert_eq!(get(&c("Danza Kuduro", "biyagi_44", "biyagi_44/hiya-hiya-ft-pitbull-prod-by-1")), None);
        for u in ["x/danza-kuduro-3", "x/danzakuduro", "x/dk-1", "x/kuduro-full-song", "x/user-123"] { assert!(get(&c("Danza Kuduro", "Uploader", u)).is_some(), "{u}"); }
        assert!(get(&c("Danza Kuduro", "Boricua Boys", "boricuaboys/te-robare-otra-vez")).is_some(), "the artist's own account");
        let thai = c("แสงสุดท้าย", "Uploader", "x/some-other-name");
        assert!(score(&thai, "แสงสุดท้าย", "บอดี้สแลม", "แสงสุดท้าย บอดี้สแลม", 198_000).is_some(), "a link cannot say it in Thai");
        assert_eq!(score(&c("Danza Kuduro - Boricua Boys", "Version Chipmunks", "x/danza-kuduro"), "Danza Kuduro", "Boricua Boys", "danza kuduro boricua boys", 198_000), None);
    }

    #[test]
    fn the_film_or_a_long_name_stands_in_for_the_artist() {
        let c = |title: &str, author: &str, ms| Cand { title: title.into(), author: author.into(), duration_ms: ms, preview_only: false, url: title.into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        assert_eq!(film_of("Danza Kuduro (From \"Fast & Furious 5\")", false).as_deref(), Some("fast and furious 5"));
        assert_eq!(film_of("Song - From \"Some Film\" / Soundtrack Version", false).as_deref(), Some("some film"));
        assert_eq!(film_of("Song (from the film Barbie)", false).as_deref(), Some("the film barbie"));
        for t in ["Song (From Up)", "Away From Home", "Song"] { assert_eq!(film_of(t, false), None, "{t}"); }
        let get = |cands: &[Cand], song: &str, artist: &str| {
            let t = strip_edition(song);
            stand_in(cands, &[(artist.to_string(), t)], film_of(song, false).as_deref(), &norm(&format!("{song} {artist}")), 198_000).map(|c| c.author.clone())
        };
        let song = "Danza Kuduro (From \"Fast & Furious 5\")";
        let all = [c("Danza Kuduro", "Somebody", 198_000), c("Danza Kuduro (Remix)", "Fast and Furious 5", 198_000), c("Don Omar - Danza Kuduro", "Fast and Furious 5 Soundtrack", 240_000), c("Don Omar Feat Lucenzo - Danza Kuduro", "Fast and Furious 5 Soundtrack", 197_000)];
        assert_eq!(get(&all, song, "Boricua Boys").as_deref(), Some("Fast and Furious 5 Soundtrack"));
        assert_eq!(get(&all[..3], song, "Boricua Boys"), None);
        let long = "hate that i made you love me x One Of The Girls - Sped Up";
        let all = [c("hate that i made you love me x one of the girls", "Normal", 199_000), c("hate that i made you love me x let me love you (sped up)", "Other", 199_000), c("hate that i made you love me x one of the girls (Sped u)", "HARAM", 199_000)];
        assert_eq!(get(&all[..2], long, "Ecra"), None);
        assert_eq!(get(&[c("hate that i made you love me x one of the girls (Sped up)", "Same", 199_000)], long, "Ecra").as_deref(), Some("Same"));
        assert_eq!(get(&all, long, "Ecra").as_deref(), Some("HARAM"));
        assert_eq!(get(&[c("Die For You", "x", 198_000)], "Die For You", "The Weeknd"), None, "a short name is that of many songs");
    }

    #[test]
    fn hidden_words_are_read() {
        assert_eq!(plain_letters("bye altare sl0wed n1ghtcore 8d 2011 mp3"), "bye altare slowed nightcore 8d 2011 mp3");
    }

    #[test]
    fn japanese_titles_name_the_song_in_quotes_or_after_a_slash() {
        let first = |t: &str, a: &str| { let p = parse_pairs("youtube", t, a); format!("{}/{}", p[0].0, p[0].1) };
        for (title, channel, want) in [
            ("YOASOBI「アイドル」 Official Music Video", "YOASOBI and Echoes", "YOASOBI/アイドル"),
            ("YOASOBI「アイドル」(Idol) from 『YOASOBI ARENA TOUR 2023』", "YOASOBI and Echoes", "YOASOBI/アイドル"),
            ("LiSA 『紅蓮華』 -MUSiC CLiP-", "LiSA Official YouTube", "LiSA/紅蓮華"),
            ("米津玄師  MV「Lemon」", "Kenshi Yonezu 米津玄師", "米津玄師/Lemon"),
            ("Aimer「残響散歌」MUSIC VIDEO", "Aimer Official YouTube Channel", "Aimer/残響散歌"),
            ("Official髭男dism「Pretender」Official Video", "Official髭男dism", "Official髭男dism/Pretender"),
            ("back number「水平線」Music Video", "back number", "back number/水平線"),
            ("TVアニメ「推しの子」OP YOASOBI「アイドル」", "x", "OP YOASOBI/アイドル"),
            ("「アイドル」", "YOASOBI", "YOASOBI/アイドル"),
            ("怪獣の花唄 / Vaundy：MUSIC VIDEO", "Vaundy", "Vaundy/怪獣の花唄"),
            ("Vaundy / 怪獣の花唄", "Vaundy", "Vaundy/怪獣の花唄"),
        ] { assert_eq!(first(title, channel), want, "{title}"); }
        // neither side is the channel: both orders
        let p = parse_pairs("youtube", "怪獣の花唄 / Vaundy", "Some Label");
        assert!(p.contains(&("Vaundy".into(), "怪獣の花唄".into())) && p.contains(&("怪獣の花唄".into(), "Vaundy".into())));
        // as before: two songs in one, a dash, an open quote, and what is not the title of a video
        assert_eq!(first("Brain Damage / Eclipse", "Pink Floyd"), "Pink Floyd/Brain Damage / Eclipse");
        assert_eq!(first("YOASOBI - アイドル", "x"), "YOASOBI/アイドル");
        assert_eq!(first("Song 「open", "A"), "A/Song 「open");
        assert_eq!(parse_pairs("spotify", "曲「副題」", "A")[0], ("A".to_string(), "曲「副題」".to_string()));
        // the whole title stays a guess
        assert!(parse_pairs("youtube", "残酷な天使のテーゼ「新世紀エヴァンゲリオン」", "高橋洋子").iter().any(|(a, s)| a == "高橋洋子" && s.starts_with("残酷")));
        assert_eq!(cut_tail_noise("Song：MUSIC VIDEO"), "Song");
        assert_eq!(cut_tail_noise("Unofficial Audio"), "Unofficial Audio");
    }

    #[test]
    fn names_are_read_as_people_write_them() {
        let first = |src: &str, t: &str, a: &str| { let p = parse_pairs(src, t, a); (p[0].0.clone(), p[0].1.clone()) };
        let own = |a: &str, s: &str| (a.to_string(), s.to_string());
        assert_eq!(first("youtube", "เธอ ๆ เพื่อนเราชอบ (Guess Who?) – SERIOUS BACON [Official MV]", "BOXX MUSIC"), own("เธอ ๆ เพื่อนเราชอบ", "SERIOUS BACON"));
        assert_eq!(parse_pairs("youtube", "ส้ม มารี (Zom Marie) - หรือฉันคิดไปเอง | (OFFICIAL MV)", "Spicydisc").iter().map(|(a, s)| format!("{a}/{s}")).collect::<Vec<_>>(),
            ["ส้ม มารี/หรือฉันคิดไปเอง", "หรือฉันคิดไปเอง/ส้ม มารี (Zom Marie)", "Zom Marie/หรือฉันคิดไปเอง", "หรือฉันคิดไปเอง/ส้ม มารี"]);
        assert_eq!(first("youtube", "A - Song (Rock Version)| Channel", "x"), own("A", "Song (Rock Version)"));
        assert_eq!(first("youtube", "PiXXiE - เกินต้าน (Too Cute) Special Video", "x").1, "เกินต้าน (Too Cute)");
        assert_eq!(cut_tail_noise("A|B"), "A|B");
        assert_eq!(first("applemusic", "Bのリベンジ", "B小町 ルビー（CV：伊駒ゆりえ）、有馬かな（CV：潘めぐみ）").0, "B小町 ルビー");
        // the other ways to write a name are no further searches
        assert_eq!(queries(&parse_pairs("applemusic", "ติดฝน (rain)", "PiXXiE")).len(), 4);
        assert!(parse_pairs("spotify", "Danza Kuduro - Version MTO", "Lucenzo, Don Omar").contains(&own("Lucenzo", "Danza Kuduro")));
        assert_eq!(parse_pairs("spotify", "Old Town - Remix", "A").len(), 1, "a remix is not the song");
        assert_eq!(parse_pairs("spotify", "ติดฝน (Live)", "A").len(), 1);
    }

    fn upload(title: &str, author: &str, ms: u64) -> Cand { Cand { title: title.into(), author: author.into(), duration_ms: ms, preview_only: false, url: "u".into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false } }
    /// is the upload (title, account, length) taken for the song?
    fn takes(src: &str, title: &str, artist: &str, ms: u64, c: (&str, &str, u64)) -> bool {
        best(&[upload(c.0, c.1, c.2)], &parse_pairs(src, title, artist), &norm(&format!("{title} {artist}")), ms, MIN_SC).is_some()
    }

    #[test]
    fn what_follows_the_only_dash_of_a_video_is_the_song() {
        for (title, artist, song) in [("Linkin Park - With You", "Linkin Park", "With You"), ("The Beatles - From Me To You", "The Beatles", "From Me To You"),
            ("U2 - With Or Without You (Official Music Video)", "U2", "With Or Without You"), ("Hozier - From Eden", "Hozier", "From Eden"),
            ("Pink Floyd - Time (2011 Remastered)", "Pink Floyd", "Time"), ("The Beatles - Something Remastered 2009", "The Beatles", "Something"),
            ("Queen - Radio Ga Ga - Remastered 2011", "Queen", "Radio Ga Ga"), ("Taylor Swift - 1989", "Taylor Swift", "1989")] {
            assert_eq!(parse_pairs("youtube", title, "x")[0], (artist.to_string(), song.to_string()), "{title}");
        }
        assert!(takes("youtube", "Linkin Park - With You", "Linkin Park", 203_000, ("With You", "Linkin Park", 203_000)));
        assert!(!takes("youtube", "Linkin Park - With You", "Linkin Park", 203_000, ("Linkin Park - Numb", "fan", 187_000)));
        assert_eq!(film_of("Hozier - From Eden", true), None);
        assert!(!takes("youtube", "U2 - With Or Without You", "U2", 298_000, ("With Or Without You", "L.A.vation-U2 Tribute", 299_000)), "a tribute band");
        // a film in quotes, and what the services write
        assert_eq!(strip_edition_of_upload("Naatu Naatu - From \"RRR\""), "Naatu Naatu");
        assert_eq!(film_of("Naatu Naatu - From \"RRR Film\"", true).as_deref(), Some("rrr film"));
        for t in ["Song - From \"Film\"", "Song - with Guest", "Song - Remastered 2011", "Song - 2011 Remaster", "Song (2011 Remaster)"] { assert_eq!(strip_edition(t), "Song", "{t}"); }
        assert_eq!(strip_edition("Song - Live (Remastered)"), "Song - Live");
        for t in ["Remastered", "2009", "Remaster 2009"] { assert_eq!(strip_edition_of_upload(t), t); }
    }

    #[test]
    fn korean_titles_name_the_song_in_quotes_or_in_two_alphabets() {
        for (title, channel, ms, c) in [("BLACKPINK - 'How You Like That' M/V", "BLACKPINK", 184_000, ("How You Like That", "BLACKPINK", 181_000)),
            ("PSY - GANGNAM STYLE(강남스타일) M/V", "officialpsy", 252_000, ("PSY - Gangnam Style", "PSY", 219_000)),
            ("BTS (방탄소년단) 'Dynamite' Official MV", "HYBE LABELS", 223_000, ("BTS - Dynamite", "fan", 199_000)),
            ("BTS (방탄소년단) '봄날 (Spring Day)' Official MV", "HYBE LABELS", 285_000, ("방탄소년단 - 봄날", "fan", 274_000)),
            ("NewJeans (뉴진스) 'Ditto' Official MV (side A)", "HYBE LABELS", 187_000, ("Ditto", "NewJeans", 185_000)),
            ("aespa 에스파 'Supernova' MV", "SMTOWN", 187_000, ("Supernova", "aespa", 178_000)),
            ("[MV] IU(아이유) _ Palette(팔레트) (Feat. G-DRAGON)", "1theK", 230_000, ("IU - Palette", "fan", 217_000)),
            ("TWICE \u{201c}FANCY\u{201d} M/V", "JYP Entertainment", 215_000, ("FANCY", "TWICE", 213_000))] {
            assert!(takes("youtube", title, channel, ms, c), "{title}: {:?}", parse_pairs("youtube", title, channel));
        }
        assert_eq!(queries(&parse_pairs("youtube", "BLACKPINK - 'How You Like That' M/V", "x"))[0], "BLACKPINK How You Like That");
        // these are no song in quotes
        for t in ["Joan Jett Rock 'n' Roll", "\"Weird Al\" Yankovic Eat It", "Ridin' 'Til the Dreamin' End", "Don't Stop 'Til You Get Enough", "Theme from \"Shaft\"", "Rockin' 'Round"] {
            assert_eq!(plainly_quoted_song(t), None, "{t}");
        }
        assert_eq!(plainly_quoted_song("A 'Don't Stop' MV"), Some(("A", "Don't Stop".to_string())));
    }

    #[test]
    fn a_version_asked_for_is_not_the_plain_song() {
        for (title, artist, plain) in [("Just The Way You Are (Acoustic)", "Bruno Mars", "Just The Way You Are"), ("All I Want for Christmas Is You (Karaoke)", "Mariah Carey", "All I Want for Christmas Is You"),
            ("Someone Like You (Live)", "Adele", "Someone Like You"), ("Perfect (Acoustic)", "Ed Sheeran", "Perfect"), ("Someone Like You - Live at the Royal Albert Hall", "Adele", "Someone Like You")] {
            assert!(!takes("spotify", title, artist, 220_000, (plain, artist, 221_000)), "{title}");
        }
        for (title, artist, same) in [("Just The Way You Are (Acoustic)", "Bruno Mars", "Just The Way You Are [Acoustic Version]"), ("Live Forever (Remastered)", "Oasis", "Oasis - Live Forever"),
            ("Get Lucky - Radio Edit", "Daft Punk", "Daft Punk - Get Lucky"), ("Song Of The Year - Edit", "A", "Song Of The Year"), ("Song Of The Year (slowed + reverb)", "A", "Song Of The Year (slowed)"),
            ("Song Of The Year (cover)", "A", "Song Of The Year")] {
            assert!(takes("spotify", title, artist, 220_000, (same, artist, 221_000)), "{title}");
        }
        // it may still be heard: the sound knows the version
        let (title, artist) = ("Just The Way You Are (Acoustic)", "Bruno Mars");
        assert_eq!(ranked(&[upload("Just The Way You Are", artist, 221_000)], &parse_pairs("spotify", title, artist), &norm(&format!("{title} {artist}")), 220_000, 9).len(), 1);
    }

    #[test]
    fn a_short_name_is_not_a_part_of_another_one() {
        for (song, artist, ms, c) in [("เธอ", "COCKTAIL", 240_000, ("รักเธอ", "someone", 241_000)), ("เธอ", "COCKTAIL", 240_000, ("ค็อกเทล - รักเธอ", "COCKTAIL", 241_000)),
            ("夜", "YOASOBI", 240_000, ("夜に駆ける", "YOASOBI", 261_000)), ("คิดถึง", "A", 240_000, ("คิดถึงเธอ", "A", 241_000))] {
            assert!(!takes("spotify", song, artist, ms, c), "{} for {song}", c.0);
        }
        for (song, artist, title) in [("เธอ", "COCKTAIL", "เธอ - ค็อกเทล"), ("เธอ", "COCKTAIL", "เพลงเธอ COCKTAIL"), ("เธอ", "ค็อกเทล", "ค็อกเทลเธอ"),
            ("夜", "YOASOBI", "YOASOBI「夜」"), ("รักเธอ", "A", "A - รัก เธอ"), ("แสงสุดท้าย", "Bodyslam", "เพลงแสงสุดท้ายบอดี้สแลม")] {
            assert!(takes("spotify", song, artist, 240_000, (title, "u", 241_000)), "{title}");
        }
        assert!(names_song("cocktailเธอ official mv", "เธอ", "cocktail") && names_song("yoasobiアイドル", "アイドル", "yoasobi"), "beside other letters");
    }

    #[test]
    fn a_video_is_listed_under_the_name_of_its_song() {
        let c = |title: &str, author: &str| Cand { title: title.into(), author: author.into(), duration_ms: 204_000, preview_only: false, url: format!("{title}{author}"), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        let by = |t: &str, ch: &str, found: &[Cand]| same_song(found, t, ch).map(|c| c.author.clone());
        let fault = "คนขี้น้อยใจ (My Fault)";
        assert_eq!(by("คนขี้น้อยใจ (My Fault) - Cake SERIOUS BACON feat. PP KRIT [Official MV]", "BOXX MUSIC", &[c("Piggy", "Lankybox"), c(fault, "SERIOUS BACON & PP KRIT")]).as_deref(), Some("SERIOUS BACON & PP KRIT"));
        let ask = [c("ถามคำ", "URBOYTJ"), c("ถามคำ", "Faye FangKaew")];
        assert_eq!(by("ถามคำ (Question?) - FayeFangKaew (cover URBOYTJ)", "FayeFangKaewofficial", &ask).as_deref(), Some("Faye FangKaew"));
        assert_eq!(by("ถามคำ - URBOYTJ (cover Somebody)", "Somebody", &ask), None, "somebody's cover is not the song");
        assert_eq!(by("Starboy - The Weeknd guitar lesson for beginners", "Teacher", &[c("Starboy", "The Weeknd")]), None);
    }

    #[test]
    fn a_match_that_cannot_be_opened_is_forgotten() {
        let token = "forget-test";
        CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(token.into(), Hit { at: SystemTime::now(), url: "https://x".into(), sound: None, cands: vec![] });
        assert_eq!(resolve_core(&format!("{PREFIX}{token}")), Some(Ok("https://x".into())));
        forget(&format!("aw-youtube:dQw4w9WgXcQ:{PREFIX}{token}"));
        assert!(!known(token));
    }

    #[test]
    fn release_notes_are_not_part_of_the_name() {
        for t in ["Song - Remastered 2011", "Song (2013 Remaster)", "Song (with Guest)", "Song (From \"Film\")", "Song (Single Version)"] {
            assert_eq!(strip_edition(t), "Song", "{t}");
        }
        assert_eq!(strip_edition("Song (Part 2)"), "Song (Part 2)");
        let c = Cand { title: "Song".into(), author: "Artist".into(), duration_ms: 200_000, preview_only: false, url: "https://soundcloud.com/x/song-remix".into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 0, cover: false };
        assert_eq!(score(&c, "Song", "Artist", "song artist", 200_000), None, "the link says remix");
    }

    #[test]
    fn thai_names_keep_their_marks_and_may_be_spaced_differently() {
        assert_eq!(norm("ไม่รู้"), "ไม่รู้");
        assert!(has_phrase(&norm("เพลง ไม่ รู้ - ศิลปิน"), &norm("ไม่รู้")));
    }

    #[test]
    fn a_last_resort_url_travels_in_the_token_and_only_http_is_accepted() {
        let with = play_url_with_fallback("deezer", "Song", "Artist", 1000, Some("https://cdn.example/p.mp3"));
        assert_eq!(fallback_of(with.strip_prefix(PREFIX).unwrap()).as_deref(), Some("https://cdn.example/p.mp3"));
        let without = play_url("deezer", "Song", "Artist", 1000);
        assert_eq!(fallback_of(without.strip_prefix(PREFIX).unwrap()), None);
        let odd = play_url_with_fallback("deezer", "Song", "Artist", 1000, Some("file:///etc/passwd"));
        assert_eq!(fallback_of(odd.strip_prefix(PREFIX).unwrap()), None);
        assert_eq!(fallback_of("not base64 !!"), None);
    }
}
