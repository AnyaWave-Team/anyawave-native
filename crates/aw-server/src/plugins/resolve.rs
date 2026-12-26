//! Finds a playable audio source for a metadata-only track (title, artist, length), at the moment it is played.
//! By name: SoundCloud (several search phrasings) -> Audius (free, full tracks; can be turned off).
//! By sound (soundcheck.rs, AW_SOUND_CHECK): names cannot tell a cover from the song, so the best candidates of both are
//! compared with the official preview, and a true copy replaces the match by name. That runs on threads of its own, all
//! searches and all uploads at once (contest.rs); the player waits less than two seconds for it, and it starts early for a
//! loaded track and for the next one of a playlist.
//! Runs on the producer thread (blocking). A match is reused, also after a restart (matchfile.rs), until it is old or cannot be
//! opened. Misses are remembered for a few minutes so a
//! retry storm (the same unavailable song asked again and again) does not hammer SoundCloud and Audius.
use super::{archive, contest::{Contest, Patience, Rules, Search}, matchfile, soundcheck::{self, Found, Mode, Verdict}, util, youtubemusic};
use aw_engine::{cpushare, sources::{shortcut, slimjson, soundcloud::{self as sc, ScTrack}}};
use base64::{engine::general_purpose::STANDARD_NO_PAD as B64, Engine};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}, Arc, Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

pub const PREFIX: &str = "aw-resolve:";
static CACHE: Mutex<Option<HashMap<String, Hit>>> = Mutex::new(None);
static MISSES: Mutex<Option<HashMap<String, (Instant, String)>>> = Mutex::new(None);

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
/// stop trying new searches after this long (the player is waiting for audio)
const BUDGET: Duration = Duration::from_secs(8);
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

/// the last-resort URL stored in a token, if any (http / https only)
fn fallback_of(token: &str) -> Option<String> {
    let bytes = B64.decode(token).ok()?;
    let j: Value = serde_json::from_slice(&bytes).ok()?;
    j["f"].as_str().filter(|u| u.starts_with("https://") || u.starts_with("http://")).map(|s| s.to_string())
}

/// engine hook: Some(..) when `u` is one of our tokens, None for every other URL
pub fn resolve_play_url(u: &str) -> Option<Result<String, String>> {
    let token = u.strip_prefix(PREFIX)?;
    let found = if soundcheck::mode() == Mode::Off { resolve_core(u)? } else { by_sound(token) };
    match found {
        Ok(url) => Some(Ok(url)),
        Err(e) => match fallback_of(token) {
            Some(f) => {
                tracing::info!("resolve: no full-length match found, playing the last-resort URL instead");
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
        if let Some((t, msg)) = g.as_ref().and_then(|m| m.get(&key)) {
            if t.elapsed() < MISS_TTL { return Err(msg.clone()); }
        }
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
                    if m.len() >= 500 { m.retain(|_, (t, _)| t.elapsed() < MISS_TTL); }
                    if m.len() >= 500 { m.clear(); }
                    m.insert(key, (Instant::now(), msg.clone()));
                }
            }
        }
    }
    r.map(|(url, _)| url).map_err(|(m, _)| m)
}

// ------------------------------------------------------------------ matching by sound
/// How long a player waits for the comparison. After that the best so far plays, and the comparison finishes for the next
/// time. Opening the audio takes another moment, and somebody has asked for a song and hears nothing.
const PATIENCE: Patience = Patience { for_the_best: Duration::from_millis(1300), for_a_copy: Duration::from_millis(1700), at_all: Duration::from_secs(7) };
/// strict mode would rather wait than play another version
const PATIENCE_STRICT: Duration = Duration::from_secs(12);
fn patience() -> Patience {
    let all = |d| Patience { for_the_best: d, for_a_copy: d, at_all: d };
    if soundcheck::mode() == Mode::Strict { all(PATIENCE_STRICT) } else { PATIENCE }
}
/// On a small host the comparison takes a minute or so: the match by name plays, and only the next track is compared.
fn compares_at_once() -> bool { !cpushare::small() || soundcheck::mode() == Mode::Strict }
/// comparisons at once, and how many of them may be for tracks nobody waits for
const SOUND_JOBS: usize = 4;
const SOUND_JOBS_AHEAD: usize = 1;
/// with more than this many comparisons running each gets fewer listeners
const FEW_JOBS: usize = 2;
/// the next track of a playlist is compared this long after the one before it was opened, when that one has its audio
const NEXT_DELAY: Duration = Duration::from_secs(8);

/// what is being compared, by key
static RUNNING: Mutex<Option<HashMap<String, Arc<Contest>>>> = Mutex::new(None);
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
        let c = Contest::new(soundcheck::hear, soundcheck::listeners(hurried && few), soundcheck::budget());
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

fn missed(token: &str) -> bool {
    MISSES.lock().is_ok_and(|g| g.as_ref().is_some_and(|m| m.get(&key_of(token)).is_some_and(|(t, _)| t.elapsed() < MISS_TTL)))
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
    std::thread::Builder::new().name("aw-sound".to_string()).spawn(move || compare_sound(run, &token)).ok()?;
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

/// The song in the Internet Archive. Ok(None): there is none. Err: it could not be asked, or not all of it was heard.
fn in_archive(rules: &Arc<Rules>, pairs: &[(String, String)], full: &str, title: &str) -> Result<Option<Found>, String> {
    static JOBS: AtomicUsize = AtomicUsize::new(0);
    struct Job;
    impl Drop for Job { fn drop(&mut self) { JOBS.fetch_sub(1, Relaxed); } }
    let before = JOBS.fetch_add(1, Relaxed);
    let _job = Job;
    if before >= ARCHIVE_JOBS { return Err("enough others are being looked for".to_string()); }
    let Some((artist, song)) = pairs.first() else { return Ok(None) };
    let found = ranked(&archive::search(artist, song)?, pairs, full, rules.len_ms, FROM_ARCHIVE);
    let contest = Contest::new(soundcheck::hear, soundcheck::listeners(false), archive::TIME.max(soundcheck::budget()));
    let search = contest.search();
    search.offer(&found);
    search.done();
    contest.begin(rules.clone());
    let o = contest.outcome();
    if o.copy.is_none() && o.unsure { return Err("too much could not be heard".to_string()); }
    if o.copy.is_none() { tracing::debug!("resolve: \"{title}\": none of {} files of the Internet Archive is a true copy", o.heard); }
    Ok(o.copy)
}

fn compare_sound(run: Running, token: &str) {
    soundcheck::be_nice();
    let contest = run.1.clone();
    let Ok(want) = wanted(token) else { return };
    let pairs = Arc::new(parse_pairs(&want.src, &want.title, &want.author));
    let full = norm(&format!("{} {}", want.title, want.author));
    search_audius(&contest, &pairs, &full, want.len_ms);
    let settle = |url: String, sound, at| cache_put(token, Hit { at, url, sound: Some(sound), cands: Vec::new() });
    let reference = match soundcheck::reference(&pairs, &full, want.len_ms) {
        Ok(Some(r)) => r,
        // without a match by name the track stays a miss
        Ok(None) => { if let Ok(url) = contest.named() { settle(url, Verdict::NoPreview, SystemTime::now()); } return }
        // a network problem says nothing about the song: compare again next time
        Err(e) => { tracing::debug!("resolve: no preview to compare \"{}\" with: {e}", want.title); return }
    };
    let rules = Arc::new(Rules { reference, len_ms: want.len_ms });
    contest.begin(rules.clone());
    let o = contest.outcome();
    let copy = |c: Found| {
        let from = if c.lead_ms > 0 { format!(", the song begins at {:.1} s", c.lead_ms as f32 / 1000.0) } else { String::new() };
        let place = if c.url.starts_with(archive::FILES) { " in the Internet Archive" } else { "" };
        tracing::info!("resolve: \"{}\": true copy \"{}\"{place} (difference {:.2}{from})", want.title, c.title, c.distance);
        settle(c.url, Verdict::TrueCopy, SystemTime::now());
    };
    if let Some(c) = o.copy { return copy(c); }
    let mut other = None;
    if !o.unsure {
        tracing::info!("resolve: \"{}\": none of {} uploads is a true copy", want.title, o.heard);
        if let Some(n) = &o.near { tracing::info!("resolve: \"{}\": \"{}\" is close (difference {:.2})", want.title, n.title, n.distance); }
        other = o.near.map(|n| n.url).or_else(|| contest.named().ok());
    }
    let settle_other = |at| if let Some(url) = &other { settle(url.clone(), Verdict::NoTrueCopy, at) };
    if !archive::on() { return settle_other(SystemTime::now()); }
    // Something to play is there: the player need not wait for the archive, the next time counts. Otherwise it waits.
    let waits = soundcheck::mode() == Mode::Strict || contest.named().is_err() && other.is_none();
    let run = if waits { Some(run) } else { settle_other(SystemTime::now()); drop(run); None };
    match in_archive(&rules, &pairs, &full, &want.title) {
        Ok(Some(c)) => copy(c),
        Ok(None) => if waits { settle_other(SystemTime::now()) },
        Err(e) => {
            tracing::debug!("resolve: \"{}\": the Internet Archive: {e}", want.title);
            // ask it again before long
            settle_other(SystemTime::now() - (OTHER_TTL - ARCHIVE_AGAIN));
        }
    }
    drop(run);
}

/// play time: the true copy if it is known or found in time, else the match by name
fn by_sound(token: &str) -> Result<String, String> {
    prepare_next(token);
    let t0 = Instant::now();
    let strict = soundcheck::mode() == Mode::Strict;
    let answer = |url: String, v: Verdict| {
        if strict && v == Verdict::NoTrueCopy { Err("resolve: only other versions of this song were found (AW_SOUND_CHECK=strict)".to_string()) } else { Ok(url) }
    };
    if let Some((url, v)) = verdict(token) { return answer(url, v); }
    if missed(token) || !compares_at_once() { return by_name(token, &|_| {}); }
    // no room for a comparison: then by name
    let Some(contest) = comparison(token, SOUND_JOBS, true) else { return by_name(token, &|_| {}) };
    if let Some(f) = contest.best_in_time(t0, patience()).filter(|f| f.copy || !strict) {
        tracing::info!("resolve: \"{}\" plays after {:.1} s, the comparison goes on for the next time", f.title, t0.elapsed().as_secs_f32());
        return Ok(f.url);
    }
    match verdict(token) {
        Some((url, v)) => answer(url, v),
        None => contest.named(),
    }
}

/// Compare this play URL in the background, so that playing it needs no wait. Never blocks.
pub fn prepare(url: &str) {
    let Some(token) = url.find(PREFIX).map(|i| url[i + PREFIX.len()..].to_string()) else { return };
    if soundcheck::mode() == Mode::Off || !looks_ahead() || missed(&token) || verdict(&token).is_some() { return; }
    comparison(&token, SOUND_JOBS_AHEAD, false);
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
    let Some(next) = FOLLOWS.lock().ok().and_then(|mut g| g.as_mut()?.remove(&hash_of(token))) else { return };
    let _ = std::thread::Builder::new().name("aw-sound-next".to_string()).spawn(move || {
        std::thread::sleep(NEXT_DELAY);
        prepare(&format!("{PREFIX}{next}"));
    });
}

/// engine hook: the audio matched for `u` could not be opened (deleted, made private, ...), so search again next time
pub fn forget(u: &str) {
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
fn file_settings() -> String { format!("sound={} audius={} archive={}", soundcheck::mode() != Mode::Off, fallback_enabled(), archive::on()) }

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
    if let Err(e) = matchfile::write(path, &text) { tracing::warn!("resolve: cannot write {}: {e}", path.display()); }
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
/// A small host does not search for a whole playlist, only for its next track.
fn prefetch_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("AW_PREFETCH").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(if cpushare::small() { 0 } else { PREFETCH_DEFAULT }).min(PREFETCH_MAX_WORKERS))
}

/// may anything be looked for before it is played?
fn looks_ahead() -> bool { prefetch_workers() > 0 || (cpushare::small() && std::env::var_os("AW_PREFETCH").is_none()) }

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
        || missed(token)
}

fn prefetch_worker() {
    cpushare::set_background();
    loop {
        let url = {
            let Ok(mut p) = AHEAD.lock() else { return };
            match p.queue.pop_front() {
                Some(u) => u,
                None => {
                    p.workers -= 1;
                    if p.workers == 0 { tracing::info!("resolve: background matching finished"); }
                    return;
                }
            }
        };
        let failed = matches!(resolve_core(&url), Some(Err(_)));
        let network = failed && url.strip_prefix(PREFIX).is_some_and(|t| !known(t));
        let Ok(mut p) = AHEAD.lock() else { return };
        p.errors = if network { p.errors + 1 } else { 0 };
        if p.errors >= PREFETCH_GIVE_UP {
            tracing::warn!("resolve: {PREFETCH_GIVE_UP} searches failed in a row, {} tracks will be matched when played", p.queue.len());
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
}

fn decode_token(token: &str) -> Result<Want, String> {
    let bytes = B64.decode(token).map_err(|e| format!("bad resolve token: {e}"))?;
    let j: Value = serde_json::from_slice(&bytes).map_err(|e| format!("bad resolve token: {e}"))?;
    let text = |k: &str| j[k].as_str().unwrap_or("").to_string();
    let w = Want { src: text("s"), title: text("t"), author: text("a"), len_ms: j["d"].as_u64().unwrap_or(0) };
    if w.title.is_empty() { Err("resolve: track has no title".to_string()) } else { Ok(w) }
}

/// The track a token asks for. A music video stands for its song: that has another length, and often a cleaner title.
fn wanted(token: &str) -> Result<Want, String> {
    let w = decode_token(token)?;
    let song = if w.src == youtubemusic::VIDEO { youtubemusic::song_of(&w.title, &w.author) } else { None };
    Ok(match song {
        Some(s) => Want { src: "youtubemusic".to_string(), title: s.title, author: s.author, len_ms: s.len_ms },
        None => w,
    })
}

/// Both ways the flag says whether the answer may be remembered: not when a network problem had a part in it.
fn decode_and_find(token: &str, near: &mut Vec<Cand>, tell: &dyn Fn(&[Cand])) -> Result<(String, bool), (String, bool)> {
    let w = wanted(token).map_err(|e| (e, false))?;
    find_audio(&w.src, &w.title, &w.author, w.len_ms, near, tell)
}

// ------------------------------------------------------------------ title cleaning
/// whole words, as `norm` writes them ("m/v" -> "m v")
const NOISE: [&str; 18] = ["video", "videos", "audio", "lyric", "lyrics", "visualizer", "visualiser", "mv", "m v", "hd", "hq", "4k", "explicit", "clip", "music", "videoclip", "oficial", "musicvideo"];

/// "Official Video", "OfficialMV", "Lyrics", "4K" ... but not "Birthday Remix" (hd) or "Eclipse" (clip)
fn is_noise(group: &str) -> bool {
    let g = norm(group);
    NOISE.iter().any(|n| has_word(&g, n)) || g.split(' ').any(|w| w.starts_with("official"))
}
const BAD: [&str; 68] = ["remixed", "versao", "free dl", "free download", "reroll", "reggae", "festival mix", "club mix", "jersey", "rebuild", "remake", "refix", "rmx", "flip", "mash", "restructured", "ballad", "orchestra", "orchestral", "chipmunk", "chipmunks",
    "16d", "slow", "earrape", "parody", "acapella", "acappella", "koplo", "dubstep", "drill", "รีมิกซ์", "แดนซ์", "สายย่อ", "3ช่า", "บรรเลง",
    "inst", "インスト", "hard mix", "pop punk", "remix", "rework", "edit", "mashup", "blend", "bootleg", "hardstyle", "amapiano", "techno", "salsa", "afro house",
    "cover", "karaoke", "instrumental", "sped up", "speed up", "slowed", "nightcore", "8d", "8bit", "reverb", "bass boosted", "live",
    "acoustic", "piano", "tribute", "reaction", "คัฟเวอร์", "คาราโอเกะ"];
/// endings that are not part of a song name ("Song - Artist Official Music Video")
const TAILS: [&str; 7] = ["official music video", "official lyric video", "official video", "official audio", "official visualizer", "lyric video", "lyrics"];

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
    for sep in [" | ", " \u{ff5c} ", " // "] {
        if let Some((a, _)) = t.split_once(sep) { t = a.trim().to_string(); }
    }
    loop {
        let low = t.to_ascii_lowercase();
        let mut cut: Option<usize> = None;
        for n in TAILS {
            if low.ends_with(n) && t.len() > n.len() {
                let k = t.len() - n.len();
                if t.is_char_boundary(k) && low.as_bytes()[k - 1] == b' ' { cut = Some(k); break; }
            }
        }
        match cut {
            Some(k) => {
                t.truncate(k);
                t = t.trim().trim_end_matches(|c: char| c == '-' || c == '\u{2013}' || c == '\u{2014}').trim().to_string();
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
fn strip_edition(s: &str) -> String {
    let mut t = s.to_string();
    if let Some((a, b)) = t.rsplit_once(" - ") {
        if is_edition(b) { t = a.to_string(); }
    }
    for (open, close) in [('(', ')'), ('[', ']')] {
        let Some(i) = t.rfind(open) else { continue };
        let Some(j) = t[i..].find(close).map(|j| i + j) else { continue };
        if i > 0 && is_edition(&t[i + 1..j]) { t = format!("{}{}", &t[..i], &t[j + 1..]); }
    }
    t.trim().to_string()
}

/// "Song (feat. X)" / "Song ft. X" -> "Song"
fn core_song(s: &str) -> String {
    let low = s.to_ascii_lowercase();
    let mut cut = s.len();
    for m in [" feat.", " feat ", " ft.", " ft ", " featuring ", "(feat", "(ft.", "(ft ", "[feat", "[ft.", "[ft "] {
        if let Some(i) = low.find(m) { cut = cut.min(i); }
    }
    let c = s[..cut].trim().trim_end_matches(|c: char| c == '-' || c == '\u{2013}' || c == '\u{2014}' || c == '(' || c == '[').trim().to_string();
    if c.is_empty() { s.trim().to_string() } else { c }
}

/// "Artist A, Artist B" / "A feat. B" -> "Artist A"
fn first_artist(a: &str) -> String {
    let low = a.to_ascii_lowercase();
    let mut cut = a.len();
    for m in [",", "&", ";", " feat", " ft.", " ft ", " x "] {
        if let Some(i) = low.find(m) { cut = cut.min(i); }
    }
    a[..cut].trim().to_string()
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

fn norm(s: &str) -> String {
    s.to_lowercase().replace('&', " and ").chars().map(|c| if c.is_alphanumeric() || ('\u{0E00}'..='\u{0E4E}').contains(&c) && c != '\u{0E3F}' { c } else { ' ' }).collect::<String>()
        .split_whitespace().collect::<Vec<_>>().join(" ")
}

/// whole-word / whole-phrase test on normalised text ("alive" does not contain "live")
fn has_word(hay_norm: &str, w: &str) -> bool {
    format!(" {hay_norm} ").contains(&format!(" {w} "))
}

/// (artist, song) guesses, best first. YouTube titles are "Artist - Song" or "Song - Artist": both are tried.
fn parse_pairs(src: &str, title: &str, author: &str) -> Vec<(String, String)> {
    let t = strip_edition(&cut_tail_noise(&strip_noise(title)));
    let mut pairs: Vec<(String, String)> = Vec::new();
    match (src == "youtube" || src == youtubemusic::VIDEO, t.split_once(" - ")) {
        (true, Some((l, r))) => {
            pairs.push((first_artist(l.trim()), core_song(r.trim())));
            pairs.push((first_artist(r.trim()), core_song(l.trim())));
        }
        _ => pairs.push((first_artist(&clean_artist(author)), core_song(&t))),
    }
    pairs.retain(|(_, s)| !norm(s).is_empty());
    pairs
}

/// search phrasings, most specific first, without repeats (word order does not matter for the repeat check)
fn queries(pairs: &[(String, String)]) -> Vec<String> {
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
}

fn from_sc(t: &ScTrack) -> Cand {
    Cand { title: t.title.clone(), author: t.author.clone(), duration_ms: t.duration_ms, preview_only: t.preview_only, url: t.permalink.clone() }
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

/// Can a candidate that does not name the artist still be the song? Many songs share a name and even a length, so its
/// title must say nothing else (other names mean another song), or say it in another script ("Bodyslam" / "บอดี้สแลม").
fn nameless_match(title: &str, song_n: &str, art_n: &str) -> bool {
    let (mut t, mut song) = (norm(&strip_edition(&cut_tail_noise(&strip_noise(title)))), song_n.to_string());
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
    if song_n.is_empty() { return None; }
    let mut s = if has_phrase(&ct, &song_n) {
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
        if !by_ear || !longer || !first || !(artist_ok || nearly_named(&ct, &art_n)) || MIXES.iter().any(|w| has_phrase(&ct, w) && !has_phrase(full, w)) { return None; }
        s -= 30;
    }
    if by_ear && !artist_ok {
        if diff.is_some_and(|d| d > 6_000 && !longer) { return None; }
        s -= 5;
    } else if !artist_ok {
        let same_length = diff.is_some_and(|d| d <= if art_n.is_empty() { 5_000 } else { 3_000 });
        if !same_length || !(art_n.is_empty() || nameless_match(&c.title, &song_n, &art_n)) { return None; }
    }
    // another version of the song is the wrong audio, however well the rest agrees ("radio edit" is the normal one)
    let slug = if c.url.starts_with("https://soundcloud.com/") { norm(c.url.rsplit('/').next().unwrap_or("")) } else { String::new() };
    let version = format!("{ct} | {slug}").replace("radio edit", "");
    if BAD.iter().any(|w| has_phrase(&version, w) && !has_phrase(full, w)) || (ct.contains("ฝึกร้อง") && !full.contains("ฝึกร้อง")) {
        return None;
    }
    if artist_ok { s += 25; }
    // uploaded by the artist's own account
    if !art_n.is_empty() && ca == art_n { s += 10; }
    if let Some(d) = diff {
        s += if d <= 3_000 { 30 } else if d <= 8_000 { 20 } else if d <= 20_000 { 8 } else if d > 60_000 { -20 } else { 0 };
    }
    if c.preview_only { s -= 60; }
    // in a much longer upload those are the names of the other songs
    let much_longer = by_ear && diff.is_some_and(|d| d > MUCH_LONGER_MS);
    s -= if much_longer { 0 } else { 20 * extra_words(&c.title, full).min(3) as i32 };
    Some(s)
}

pub(super) fn best<'a>(cands: &'a [Cand], pairs: &[(String, String)], full: &str, len_ms: u64, min: i32) -> Option<(i32, &'a Cand)> {
    cands.iter()
        .filter_map(|c| pairs.iter().filter_map(|(a, s)| score(c, s, a, full, len_ms)).max().map(|s| (s, c)))
        .filter(|(s, _)| *s >= min)
        // equal scores: keep the search engine's order (its first answer is the popular one)
        .rev()
        .max_by_key(|(s, _)| *s)
}

/// Which of `cands` is the song of the video `title`, whatever their lengths: neither may name a version that the other does not.
pub(super) fn same_song<'a>(cands: &'a [Cand], title: &str, author: &str) -> Option<&'a Cand> {
    let pairs = parse_pairs(youtubemusic::VIDEO, title, author);
    let full = norm(&format!("{title} {author}"));
    let video = Cand { title: title.to_string(), author: author.to_string(), duration_ms: 0, preview_only: false, url: String::new() };
    cands.iter().find(|c| {
        let named = pairs.iter().any(|(a, s)| !a.is_empty() && score(c, s, a, &full, 0).is_some_and(|n| n >= SAME_SONG));
        named && parse_pairs("youtubemusic", &c.title, &c.author).iter().any(|(a, s)| score(&video, s, a, &norm(&format!("{} {}", c.title, c.author)), 0).is_some())
    })
}

/// Uploads of each service that are compared by sound. Measured on 72 songs: the first true copy is among the first five.
const FROM_SOUNDCLOUD: usize = 6;
const FROM_AUDIUS: usize = 6;
const FROM_ARCHIVE: usize = 8;
/// and as many that are much longer than the song
const MUCH_LONGER: usize = 2;
/// songs looked for in the Internet Archive at once
const ARCHIVE_JOBS: usize = 3;

/// the `n` most likely uploads, also ones too doubtful to be played on their name alone
fn ranked(cands: &[Cand], pairs: &[(String, String)], full: &str, len_ms: u64, n: usize) -> Vec<Cand> {
    let mut v: Vec<(i32, &Cand)> = cands.iter().filter(|c| !c.preview_only)
        .filter_map(|c| pairs.iter().filter_map(|(a, s)| rate(c, s, a, full, len_ms, true)).max().map(|s| (s, c)))
        .filter(|(s, _)| *s > 0)
        .collect();
    v.sort_by_key(|(s, _)| -s);
    let (long, usual): (Vec<_>, Vec<_>) = v.into_iter().map(|(_, c)| c.clone()).partition(|c| len_ms > 0 && c.duration_ms > len_ms + MUCH_LONGER_MS);
    usual.into_iter().take(n).chain(long.into_iter().take(MUCH_LONGER)).collect()
}

// ------------------------------------------------------------------ Audius
/// The comparison and the search by name ask the same, often at the same moment: Audius gets the question once a minute.
fn audius_search(q: &str) -> Result<Vec<Cand>, String> {
    type Answer = Arc<Mutex<Option<Vec<Cand>>>>;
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
    if let Some(v) = &*g { return Ok(v.clone()); }
    let v = ask_audius(q)?;
    *g = Some(v.clone());
    Ok(v)
}

/// Audius full-length tracks. Skips anything gated, hidden or deleted. Never panics, errors are text.
fn ask_audius(q: &str) -> Result<Vec<Cand>, String> {
    let a = sc::agent();
    let url = format!("{AUDIUS_API}/tracks/search?query={}&limit=15&app_name={AUDIUS_APP}", sc::enc(q));
    let v = slimjson::parse(&util::get(&a, &url, &[])?, &["data", "id", "is_streamable", "is_stream_gated", "access", "stream", "is_delete", "is_unlisted",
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
        });
    }
    Ok(out)
}

// ------------------------------------------------------------------ the search itself
/// `near` and `tell` get the SoundCloud uploads that are worth comparing by sound, the likeliest first.
fn find_audio(src: &str, title: &str, author: &str, len_ms: u64, near: &mut Vec<Cand>, tell: &dyn Fn(&[Cand])) -> Result<(String, bool), (String, bool)> {
    let pairs = parse_pairs(src, title, author);
    if pairs.is_empty() { return Err(("resolve: nothing to search for".to_string(), false)); }
    let full = norm(&format!("{title} {author}"));
    let qs = queries(&pairs);
    let t0 = Instant::now();
    let mut transient = false;

    // 1) SoundCloud: stop at a sure match, else keep the best one of all phrasings
    let mut found: Option<(i32, String)> = None;
    for q in &qs {
        if t0.elapsed() > BUDGET { transient = true; break; }
        match sc::search_streamable(q, SEARCH_RESULTS) {
            Ok(v) => {
                let cands: Vec<Cand> = v.iter().map(from_sc).collect();
                for c in ranked(&cands, &pairs, &full, len_ms, FROM_SOUNDCLOUD) { if !near.iter().any(|n| n.url == c.url) { near.push(c); } }
                *near = ranked(near, &pairs, &full, len_ms, FROM_SOUNDCLOUD);
                let named = best(&cands, &pairs, &full, len_ms, MIN_SC);
                for t in v.iter().filter(|t| near.iter().chain(named.map(|n| n.1)).any(|c| c.url == t.permalink)) { sc::expect(t); }
                tell(near);
                if let Some((s, c)) = named {
                    if s >= SURE { return Ok((c.url.clone(), true)); }
                    if found.as_ref().is_none_or(|(old, _)| s > *old) { found = Some((s, c.url.clone())); }
                }
            }
            Err(e) => { tracing::debug!("resolve: soundcloud search failed: {e}"); transient = true; }
        }
    }

    if let Some((_, url)) = found { return Ok((url, !transient)); }

    // 2) Audius: only the two most specific phrasings, stricter threshold
    let mut tried_audius = false;
    if fallback_enabled() {
        tried_audius = true;
        for q in qs.iter().take(2) {
            if t0.elapsed() > BUDGET { transient = true; break; }
            match audius_search(q) {
                Ok(cands) => {
                    if let Some((_, c)) = best(&cands, &pairs, &full, len_ms, MIN_AUDIUS) {
                        tracing::info!("resolve: no SoundCloud match for \"{}\", using Audius \"{}\"", qs[0], c.title);
                        return Ok((c.url.clone(), !transient));
                    }
                }
                Err(e) => { tracing::debug!("resolve: audius search failed: {e}"); transient = true; }
            }
        }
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
        let good = Cand { title: "Song".into(), author: "Artist".into(), duration_ms: 200_000, preview_only: false, url: "good".into() };
        let remix = Cand { title: "Song (Some Remix)".into(), author: "Artist".into(), duration_ms: 200_000, preview_only: false, url: "remix".into() };
        let pairs = vec![("Artist".to_string(), "Song".to_string())];
        let cands = vec![remix, good];
        let b = best(&cands, &pairs, &norm("Song Artist"), 200_000, MIN_SC).unwrap();
        assert_eq!(b.1.url, "good");
    }

    #[test]
    fn the_artist_or_the_length_alone_is_not_a_match() {
        let c = |title: &str, author: &str, ms| Cand { title: title.into(), author: author.into(), duration_ms: ms, preview_only: false, url: "u".into() };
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
            let c = Cand { title: title.into(), author: "Uploader".into(), duration_ms: 201_000, preview_only: false, url: "u".into() };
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
            let c = Cand { title: title.into(), author: "Uploader".into(), duration_ms: ms, preview_only: false, url: "u".into() };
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
    fn a_track_is_compared_once_at_a_time() {
        let start = |token, max| Running::start(token, max, false).map(|(r, _)| r);
        let Some(Ok(a)) = start("run-test", usize::MAX) else { panic!("the first") };
        let Some(Err(same)) = start("run-test", 1) else { panic!("it is being compared") };
        assert!(Arc::ptr_eq(&a.1, &same));
        assert!(start("run-test-2", 1).is_none(), "no room");
        drop(a);
        let long = Duration::from_secs(9);
        assert!(same.best_in_time(Instant::now(), Patience { for_the_best: long, for_a_copy: long, at_all: long }).is_none(), "who waits is told that it is over");
        assert!(matches!(start("run-test", usize::MAX), Some(Ok(_))));
    }

    #[test]
    fn doubtful_uploads_are_heard_but_not_other_versions() {
        let c = |title: &str, ms| Cand { title: title.into(), author: "Uploader".into(), duration_ms: ms, preview_only: false, url: title.into() };
        let pairs = vec![("Artist".to_string(), "Song".to_string())];
        let all = [c("Song Remix - Artist", 200_000), c("Artist Song Color Coded Words", 200_000), c("Artist - Song", 200_000), c("Other", 200_000)];
        let got = |n| ranked(&all, &pairs, "song artist", 200_000, n).into_iter().map(|c| c.title).collect::<Vec<_>>();
        assert_eq!(got(4), ["Artist - Song", "Artist Song Color Coded Words"]);
        assert_eq!(got(1), ["Artist - Song"]);
        assert!(best(&all[1..2], &pairs, "song artist", 200_000, MIN_AUDIUS).is_none(), "its name alone is not enough");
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
        let c = Cand { title: "Song".into(), author: "Artist".into(), duration_ms: 200_000, preview_only: false, url: "https://soundcloud.com/x/song-remix".into() };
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
