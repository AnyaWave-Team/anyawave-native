//! Finds a playable audio source for a metadata-only track (title, artist, length), at the moment it is played.
//! Order: SoundCloud (several search phrasings) -> Audius (free, full tracks; can be turned off).
//! Runs on the producer thread (blocking). A match is reused for some hours, or until it cannot be opened. Misses are remembered for a few minutes so a
//! retry storm (the same unavailable song asked again and again) does not hammer SoundCloud and Audius.
use super::util;
use aw_engine::sources::soundcloud::{self as sc, ScTrack};
use base64::{engine::general_purpose::STANDARD_NO_PAD as B64, Engine};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

pub const PREFIX: &str = "aw-resolve:";
static CACHE: Mutex<Option<HashMap<String, (Instant, String)>>> = Mutex::new(None);
static MISSES: Mutex<Option<HashMap<String, (Instant, String)>>> = Mutex::new(None);

/// how long a match is reused
const HIT_TTL: Duration = Duration::from_secs(6 * 3600);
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

const AUDIUS_API: &str = "https://api.audius.co/v1";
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
    if fallback_enabled() {
        "SoundCloud first, then Audius (AW_AUDIO_FALLBACK=off to disable)".to_string()
    } else {
        "SoundCloud only (Audius fallback is off)".to_string()
    }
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
    match resolve_core(u)? {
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
    let rest = u.strip_prefix(PREFIX)?;
    if let Ok(g) = CACHE.lock() {
        if let Some((_, hit)) = g.as_ref().and_then(|m| m.get(rest)).filter(|(t, _)| t.elapsed() < HIT_TTL) { return Some(Ok(hit.clone())); }
    }
    if let Ok(g) = MISSES.lock() {
        if let Some((t, msg)) = g.as_ref().and_then(|m| m.get(rest)) {
            if t.elapsed() < MISS_TTL { return Some(Err(msg.clone())); }
        }
    }
    let r = decode_and_find(rest);
    match &r {
        // a stand-in found while SoundCloud was not answering: look again next time
        Ok((_, false)) => {}
        Ok((url, true)) => {
            if let Ok(mut g) = CACHE.lock() {
                let m = g.get_or_insert_with(HashMap::new);
                if m.len() >= CACHE_MAX { m.retain(|_, (t, _)| t.elapsed() < HIT_TTL); }
                if m.len() >= CACHE_MAX { m.clear(); }
                m.insert(rest.to_string(), (Instant::now(), url.clone()));
            }
        }
        Err((msg, cacheable)) => {
            if *cacheable {
                if let Ok(mut g) = MISSES.lock() {
                    let m = g.get_or_insert_with(HashMap::new);
                    if m.len() >= 500 { m.retain(|_, (t, _)| t.elapsed() < MISS_TTL); }
                    if m.len() >= 500 { m.clear(); }
                    m.insert(rest.to_string(), (Instant::now(), msg.clone()));
                }
            }
        }
    }
    Some(r.map(|(url, _)| url).map_err(|(m, _)| m))
}

/// engine hook: the audio matched for `u` could not be opened (deleted, made private, ...), so search again next time
pub fn forget(u: &str) {
    let Some(token) = u.find(PREFIX).map(|i| &u[i + PREFIX.len()..]) else { return };
    if let Ok(mut g) = CACHE.lock() { if let Some(m) = g.as_mut() { m.remove(token); } }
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

/// AW_PREFETCH = searches running at once (default 16, at most 32, 0 = match only when a track is played)
fn prefetch_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("AW_PREFETCH").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(PREFETCH_DEFAULT).min(PREFETCH_MAX_WORKERS))
}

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
    CACHE.lock().is_ok_and(|g| g.as_ref().is_some_and(|m| m.get(token).is_some_and(|(t, _)| t.elapsed() < HIT_TTL)))
        || MISSES.lock().is_ok_and(|g| g.as_ref().is_some_and(|m| m.get(token).is_some_and(|(t, _)| t.elapsed() < MISS_TTL)))
}

fn prefetch_worker() {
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

/// Both ways the flag says whether the answer may be remembered: not when a network problem had a part in it.
fn decode_and_find(token: &str) -> Result<(String, bool), (String, bool)> {
    let bytes = B64.decode(token).map_err(|e| (format!("bad resolve token: {e}"), false))?;
    let j: Value = serde_json::from_slice(&bytes).map_err(|e| (format!("bad resolve token: {e}"), false))?;
    let title = j["t"].as_str().unwrap_or("");
    if title.is_empty() { return Err(("resolve: track has no title".to_string(), false)); }
    find_audio(j["s"].as_str().unwrap_or(""), title, j["a"].as_str().unwrap_or(""), j["d"].as_u64().unwrap_or(0))
}

// ------------------------------------------------------------------ title cleaning
/// whole words, as `norm` writes them ("m/v" -> "m v")
const NOISE: [&str; 18] = ["video", "videos", "audio", "lyric", "lyrics", "visualizer", "visualiser", "mv", "m v", "hd", "hq", "4k", "explicit", "clip", "music", "videoclip", "oficial", "musicvideo"];

/// "Official Video", "OfficialMV", "Lyrics", "4K" ... but not "Birthday Remix" (hd) or "Eclipse" (clip)
fn is_noise(group: &str) -> bool {
    let g = norm(group);
    NOISE.iter().any(|n| has_word(&g, n)) || g.split(' ').any(|w| w.starts_with("official"))
}
const BAD: [&str; 67] = ["versao", "free dl", "free download", "reroll", "reggae", "festival mix", "club mix", "jersey", "rebuild", "remake", "refix", "rmx", "flip", "mash", "restructured", "ballad", "orchestra", "orchestral", "chipmunk", "chipmunks",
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
    s.to_lowercase().chars().map(|c| if c.is_alphanumeric() || ('\u{0E00}'..='\u{0E4E}').contains(&c) && c != '\u{0E3F}' { c } else { ' ' }).collect::<String>()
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
    match (src == "youtube", t.split_once(" - ")) {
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
struct Cand {
    title: String,
    author: String,
    duration_ms: u64,
    preview_only: bool,
    url: String,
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
fn score(c: &Cand, song: &str, artist: &str, full: &str, len_ms: u64) -> Option<i32> {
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
    if diff.is_some_and(|d| d > 90_000) { return None; }
    if !artist_ok {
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
    s -= 20 * extra_words(&c.title, full).min(3) as i32;
    Some(s)
}

fn best<'a>(cands: &'a [Cand], pairs: &[(String, String)], full: &str, len_ms: u64, min: i32) -> Option<(i32, &'a Cand)> {
    cands.iter()
        .filter_map(|c| pairs.iter().filter_map(|(a, s)| score(c, s, a, full, len_ms)).max().map(|s| (s, c)))
        .filter(|(s, _)| *s >= min)
        // equal scores: keep the search engine's order (its first answer is the popular one)
        .rev()
        .max_by_key(|(s, _)| *s)
}

// ------------------------------------------------------------------ Audius
/// Audius full-length tracks. Skips anything gated, hidden or deleted. Never panics, errors are text.
fn audius_search(q: &str) -> Result<Vec<Cand>, String> {
    let a = sc::agent();
    let url = format!("{AUDIUS_API}/tracks/search?query={}&limit=15&app_name={AUDIUS_APP}", sc::enc(q));
    let v = util::get_json(&a, &url)?;
    let mut out = Vec::new();
    for t in v["data"].as_array().into_iter().flatten() {
        let Some(id) = t["id"].as_str() else { continue };
        if t["is_streamable"] == false || t["is_stream_gated"] == true || t["access"]["stream"] == false { continue; }
        if t["is_delete"] == true || t["is_unlisted"] == true { continue; }
        out.push(Cand {
            title: t["title"].as_str().unwrap_or("").to_string(),
            author: t["user"]["name"].as_str().unwrap_or("").to_string(),
            duration_ms: t["duration"].as_u64().unwrap_or(0) * 1000,
            preview_only: false,
            url: format!("{AUDIUS_API}/tracks/{id}/stream?app_name={AUDIUS_APP}"),
        });
    }
    Ok(out)
}

// ------------------------------------------------------------------ the search itself
fn find_audio(src: &str, title: &str, author: &str, len_ms: u64) -> Result<(String, bool), (String, bool)> {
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
                if let Some((s, c)) = best(&cands, &pairs, &full, len_ms, MIN_SC) {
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
    fn a_match_that_cannot_be_opened_is_forgotten() {
        let token = "forget-test";
        CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(token.into(), (Instant::now(), "https://x".into()));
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
