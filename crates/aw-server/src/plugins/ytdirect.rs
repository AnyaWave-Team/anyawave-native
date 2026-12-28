//! Optional: play a YouTube track's own audio (through yt-dlp) instead of a SoundCloud match, on a small quota.
//! Off unless AW_YOUTUBE_DIRECT=1. After AW_YOUTUBE_DIRECT_LIMIT plays (default 3) the whole server rests for
//! AW_YOUTUBE_DIRECT_REST_SECS (default 7200); meanwhile, and whenever yt-dlp fails, the normal matching is used.
//! Songs of other services (Spotify, Deezer, ...) use the same quota: when no true copy of one was found elsewhere, its own
//! audio is looked up in YouTube Music by name, artist and length (resolve.rs).
//! A "not a bot" answer from YouTube starts a rest at once. The quota is kept in memory: a restart clears it. YouTube's terms do not allow this and it can get the
//! server's address blocked.
use aw_engine::say;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{
    io::{Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const PREFIX: &str = "aw-youtube:";
const COOKIES: &str = "AW_YOUTUBE_COOKIES";
const COOKIES_FILE: &str = "AW_YOUTUBE_COOKIES_FILE";
const MAX_COOKIE_BYTES: usize = 256 * 1024;
const DEADLINE: Duration = Duration::from_secs(20);
/// opening the same video again this soon is the same play (the engine retries a failed open)
const SAME_PLAY: Duration = Duration::from_secs(60);
const FORMAT: &str = "bestaudio[acodec=opus][protocol=https]/bestaudio[ext=m4a][protocol=https]";

struct Config {
    limit: u32,
    rest: Duration,
    program: String,
    /// cookies.txt text; replaced by what yt-dlp writes back, because YouTube rotates cookies
    cookies: Option<Mutex<String>>,
    cookie_problem: Option<String>,
}

// ------------------------------------------------------------------ cookies
/// Netscape cookies.txt -> only the YouTube / Google lines. Values are never put in a message.
fn clean_cookies(text: &str) -> Result<String, String> {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    let mut kept = 0;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let entry = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        if entry.starts_with('#') { continue; }
        let fields: Vec<&str> = entry.split('\t').collect();
        if fields.len() != 7 { continue; }
        let domain = fields[0].trim_start_matches('.');
        if ["youtube.com", "google.com"].iter().any(|d| domain == *d || domain.ends_with(&format!(".{d}"))) {
            out.push_str(line);
            out.push('\n');
            kept += 1;
        }
    }
    if kept == 0 { return Err("no YouTube cookies found: it must be a cookies.txt (Netscape format, tab separated)".into()); }
    Ok(out)
}

/// the variable holds the file's text, or that text in base64 (safer: tabs and new lines survive every host)
fn decode_cookies(value: &str) -> Result<String, String> {
    if value.len() > MAX_COOKIE_BYTES { return Err("the cookies are larger than 256 KiB".into()); }
    if value.contains('\t') { return clean_cookies(value); }
    let packed: String = value.split_whitespace().collect();
    let bytes = STANDARD.decode(packed).map_err(|_| "neither cookies.txt text nor base64".to_string())?;
    clean_cookies(&String::from_utf8(bytes).map_err(|_| "the base64 does not hold text".to_string())?)
}

fn load_cookies() -> Result<Option<String>, String> {
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    if let Some(v) = set(COOKIES) { return decode_cookies(&v).map(Some).map_err(|e| format!("{COOKIES}: {e}")); }
    let Some(path) = set(COOKIES_FILE) else { return Ok(None) };
    let mut text = String::new();
    std::fs::File::open(path.trim()).and_then(|f| f.take(MAX_COOKIE_BYTES as u64).read_to_string(&mut text))
        .map_err(|e| format!("{COOKIES_FILE}: cannot read ({e})"))?;
    clean_cookies(&text).map(Some).map_err(|e| format!("{COOKIES_FILE}: {e}"))
}

/// a private copy for one yt-dlp run, removed when dropped
struct CookieFile(PathBuf);
impl CookieFile {
    fn create(text: &str) -> Result<Self, String> {
        let mut r = [0u8; 12];
        getrandom::getrandom(&mut r).map_err(|e| format!("no random name for the cookie file ({e})"))?;
        let name: String = r.iter().map(|b| format!("{b:02x}")).collect();
        let path = std::env::temp_dir().join(format!("aw-cookies-{name}.txt"));
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        { use std::os::unix::fs::OpenOptionsExt; o.mode(0o600); }
        let mut f = o.open(&path).map_err(|e| format!("cannot create the cookie file ({e})"))?;
        let file = CookieFile(path);
        f.write_all(text.as_bytes()).map_err(|e| format!("cannot write the cookie file ({e})"))?;
        Ok(file)
    }
}
impl Drop for CookieFile {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
}

/// yt-dlp can quote a broken cookie line in its message: blank every cookie value before logging
fn redact(message: &str, cookies: &str) -> String {
    cookies.lines().filter_map(|l| l.split('\t').nth(6)).filter(|v| v.len() >= 6)
        .fold(message.to_string(), |m, v| m.replace(v, "<cookie>"))
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).filter(|n| *n > 0).unwrap_or(default)
}

fn config() -> Option<&'static Config> {
    static CFG: OnceLock<Option<Config>> = OnceLock::new();
    CFG.get_or_init(|| {
        let on = std::env::var("AW_YOUTUBE_DIRECT").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"));
        let (cookies, cookie_problem) = match load_cookies() {
            Ok(c) => (c.map(Mutex::new), None),
            Err(e) => (None, Some(e)),
        };
        on.then(|| Config {
            cookies,
            cookie_problem,
            limit: number("AW_YOUTUBE_DIRECT_LIMIT", 3).min(1000) as u32,
            rest: Duration::from_secs(number("AW_YOUTUBE_DIRECT_REST_SECS", 7200).min(7 * 86400)),
            program: std::env::var("AW_YTDLP").unwrap_or_else(|_| "yt-dlp".into()),
        })
    }).as_ref()
}

/// one line for the start-up log; None = the feature is off
pub fn describe() -> Option<(bool, String)> {
    let c = config()?;
    let found = Command::new(&c.program).arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
    Some(if let Some(problem) = &c.cookie_problem {
        (false, format!("{problem}; continuing without cookies"))
    } else if found {
        let with = if c.cookies.is_some() { "with cookies" } else { "no cookies" };
        (true, format!("{} play(s), then {} s rest, {with}", c.limit, c.rest.as_secs()))
    } else {
        (false, format!("on, but \"{}\" cannot be run: matching is used instead", c.program))
    })
}

#[derive(Default)]
struct Quota { used: u32, until: Option<Instant> }

impl Quota {
    /// reserve one play
    fn take(&mut self, now: Instant, limit: u32, rest: Duration) -> bool {
        if let Some(t) = self.until {
            if now < t { return false; }
            (self.used, self.until) = (0, None);
        }
        self.used += 1;
        if self.used >= limit { self.until = Some(now + rest); }
        true
    }
    fn open(&self, now: Instant) -> bool { self.until.is_none_or(|t| now >= t) }
    /// stop asking for a whole rest period (YouTube is refusing this server)
    fn pause(&mut self, now: Instant, rest: Duration) { (self.used, self.until) = (0, Some(now + rest)); }
    /// the reserved play did not happen
    fn give_back(&mut self) {
        self.used = self.used.saturating_sub(1);
        self.until = None;
    }
}

static QUOTA: Mutex<Quota> = Mutex::new(Quota { used: 0, until: None });
static LAST: Mutex<Vec<(String, String, Instant)>> = Mutex::new(Vec::new());

fn valid_id(id: &str) -> bool {
    id.len() == 11 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// wrap a YouTube track's play token; unchanged when the feature is off
pub fn wrap(video_id: &str, matched: String) -> String {
    if config().is_some() && valid_id(video_id) { format!("{PREFIX}{video_id}:{matched}") } else { matched }
}

/// run yt-dlp (or any program) for at most `limit`: (exit status, stdout, stderr)
pub(super) fn run_with_limit(mut command: Command, limit: Duration) -> Result<(std::process::ExitStatus, String, String), String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().map_err(|e| format!("cannot run {program}: {e}"))?;
    // read both pipes while waiting, so a long message cannot block the program
    let drain = |p: Option<Box<dyn Read + Send>>| std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(p) = p { let _ = p.take(64 * 1024).read_to_string(&mut s); }
        s
    });
    let out = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() < limit => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("yt-dlp took too long".into());
            }
        }
    };
    Ok((status, out.join().unwrap_or_default(), err.join().unwrap_or_default()))
}

/// ask yt-dlp for the address of the audio stream
fn audio_url(c: &Config, id: &str) -> Result<String, String> {
    let program = &c.program;
    let held = || c.cookies.as_ref().map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
    let text = held().map(|g| g.clone());
    let file = match &text { Some(t) => Some(CookieFile::create(t)?), None => None };
    let mut command = Command::new(program);
    // the program gets the cookies as a file only, never through its environment
    command.env_remove(COOKIES).env_remove(COOKIES_FILE)
        .args(["--ignore-config", "--no-playlist", "--no-warnings", "--no-progress", "-f", FORMAT, "--print", "urls"]);
    if let Some(f) = &file { command.arg("--cookies").arg(&f.0); }
    command.arg("--").arg(format!("https://www.youtube.com/watch?v={id}"));
    let (status, out, err) = run_with_limit(command, DEADLINE)?;
    // keep the cookies yt-dlp wrote back (not after a failure: that could replace good ones)
    if status.success() {
        if let Some(new) = file.as_ref().and_then(|f| std::fs::read_to_string(&f.0).ok()).and_then(|t| clean_cookies(&t).ok()) {
            if let Some(mut g) = held() { *g = new; }
        }
    }
    if !status.success() {
        let last = redact(err.lines().last().unwrap_or("yt-dlp failed"), text.as_deref().unwrap_or(""));
        return Err(last.chars().take(200).collect());
    }
    out.lines().find(|l| l.starts_with("https://")).map(str::to_string).ok_or_else(|| "yt-dlp gave no address".into())
}

/// the direct address while the quota allows it, else None
fn direct(c: &Config, id: &str) -> Option<String> {
    let lock = |m: &'static Mutex<Vec<(String, String, Instant)>>| m.lock().unwrap_or_else(|e| e.into_inner());
    {
        let mut last = lock(&LAST);
        last.retain(|(_, _, t)| t.elapsed() < SAME_PLAY);
        if let Some((_, url, _)) = last.iter().find(|(i, _, _)| i == id) { return Some(url.clone()); }
    }
    let quota = || QUOTA.lock().unwrap_or_else(|e| e.into_inner());
    if !quota().take(Instant::now(), c.limit, c.rest) {
        tracing::info!(easy = "", "youtube direct: resting, using the matched audio for {id}");
        return None;
    }
    match audio_url(c, id) {
        Ok(url) => {
            tracing::info!(icon = "▶️", easy = %say!(en: "This song plays straight from YouTube", th: "เพลงนี้เล่นจาก YouTube โดยตรง", es: "Esta canción suena directamente de YouTube"), "youtube direct: playing {id} from YouTube");
            lock(&LAST).push((id.to_string(), url.clone(), Instant::now()));
            Some(url)
        }
        Err(e) if e.contains("not a bot") => {
            quota().pause(Instant::now(), c.rest);
            tracing::warn!(easy = %say!(en: "YouTube blocks this server, no songs from there for {m} minutes", th: "YouTube บล็อกเครื่องนี้ จะไม่ดึงเพลงจากที่นั่น {m} นาที", es: "YouTube bloquea este servidor, sin canciones de allí durante {m} minutos", m = c.rest.as_secs() / 60), "youtube direct: YouTube is asking this server to prove it is not a bot; resting {} s", c.rest.as_secs());
            None
        }
        Err(e) => {
            quota().give_back();
            tracing::warn!(easy = %say!(en: "YouTube did not give this song, another source plays it: {why}", th: "ดึงเพลงนี้จาก YouTube ไม่ได้ จะเล่นจากแหล่งอื่น: {why}", es: "YouTube no dio esta canción, suena de otra fuente: {why}", why = say::why(&e)), "youtube direct: {id}: {e}; using the matched audio");
            None
        }
    }
}

/// Would `play` ask YouTube now? false: the feature is off or resting.
pub fn ready() -> bool {
    config().is_some() && QUOTA.lock().unwrap_or_else(|e| e.into_inner()).open(Instant::now())
}

/// the address of this video's audio while the quota allows it. Blocking.
pub fn play(id: &str) -> Option<String> { config().filter(|_| valid_id(id)).and_then(|c| direct(c, id)) }

/// engine hook: Some(..) for our tokens, None for every other URL
pub fn resolve_play(u: &str) -> Option<Result<String, String>> {
    let (id, matched) = u.strip_prefix(PREFIX)?.split_once(':')?;
    if let Some(url) = play(id) { return Some(Ok(url)); }
    super::resolve::resolve_play_url(matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_plays_then_two_hours_of_rest() {
        let (mut q, t, rest) = (Quota::default(), Instant::now(), Duration::from_secs(7200));
        assert!((0..3).all(|_| q.take(t, 3, rest)));
        assert!(!q.take(t, 3, rest));
        assert!(!q.take(t + Duration::from_secs(7199), 3, rest));
        assert!((0..3).all(|_| q.take(t + rest, 3, rest)));
        assert!(!q.take(t + rest, 3, rest));
    }

    #[test]
    fn a_failed_play_is_not_counted() {
        let (mut q, t, rest) = (Quota::default(), Instant::now(), Duration::from_secs(10));
        assert!(q.take(t, 2, rest) && q.take(t, 2, rest));
        q.give_back();
        assert!(q.take(t, 2, rest));
        assert!(!q.take(t, 2, rest));
    }

    #[test]
    fn a_block_starts_a_rest_at_once() {
        let (mut q, t, rest) = (Quota::default(), Instant::now(), Duration::from_secs(10));
        assert!(q.take(t, 3, rest));
        q.pause(t, rest);
        assert!(!q.open(t + Duration::from_secs(9)) && q.open(t + rest));
        assert!(!q.take(t + Duration::from_secs(9), 3, rest));
        assert!(q.take(t + rest, 3, rest));
    }

    #[test]
    fn only_youtube_cookies_are_kept_in_text_or_base64() {
        let line = |d: &str| format!("{d}\tTRUE\t/\tTRUE\t0\tSID\tsecretvalue");
        let raw = format!("# Netscape HTTP Cookie File\r\n{}\r\n#HttpOnly_{}\n{}\n{}\n",
            line(".youtube.com"), line(".google.com"), line(".bank.example"), line("evilyoutube.com"));
        let got = decode_cookies(&raw).unwrap();
        assert_eq!(got.lines().count(), 3);
        assert!(got.contains("#HttpOnly_.google.com") && !got.contains("bank") && !got.contains("evil"));
        assert_eq!(decode_cookies(&STANDARD.encode(&raw)).unwrap(), got);
        for bad in ["", "SID=abc; HSID=def", "bm90IGNvb2tpZXM="] { assert!(decode_cookies(bad).is_err(), "{bad}"); }
    }

    #[test]
    fn cookie_values_never_reach_the_log() {
        let c = ".youtube.com\tTRUE\t/\tTRUE\t0\tSID\tsecretvalue\n";
        assert_eq!(redact("bad line: secretvalue", c), "bad line: <cookie>");
    }

    #[test]
    fn the_cookie_copy_is_private_and_removed() {
        let f = CookieFile::create("x").unwrap();
        let path = f.0.clone();
        #[cfg(unix)]
        { use std::os::unix::fs::PermissionsExt; assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600); }
        drop(f);
        assert!(!path.exists());
    }

    #[test]
    fn only_real_video_ids_reach_the_command_line() {
        assert!(valid_id("dQw4w9WgXcQ"));
        for bad in ["", "--exec=calc", "dQw4w9WgXc", "dQw4w9WgXcQ&x", "abc def ghi"] { assert!(!valid_id(bad), "{bad}"); }
    }
}
