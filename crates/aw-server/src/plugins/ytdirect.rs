//! Optional: play a YouTube track's own audio (through yt-dlp) instead of a SoundCloud match, on a small quota.
//! Off unless AW_YOUTUBE_DIRECT=1. After AW_YOUTUBE_DIRECT_LIMIT plays (default 3) the whole server rests for
//! AW_YOUTUBE_DIRECT_REST_SECS (default 7200); meanwhile, and whenever yt-dlp fails, the normal matching is used.
//! A "not a bot" answer from YouTube starts a rest at once. The quota is kept in memory: a restart clears it. YouTube's terms do not allow this and it can get the
//! server's address blocked.
use std::{
    io::Read,
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

const PREFIX: &str = "aw-youtube:";
const DEADLINE: Duration = Duration::from_secs(20);
/// opening the same video again this soon is the same play (the engine retries a failed open)
const SAME_PLAY: Duration = Duration::from_secs(60);
const FORMAT: &str = "bestaudio[acodec=opus][protocol=https]/bestaudio[ext=m4a][protocol=https]";

struct Config { limit: u32, rest: Duration, program: String }

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).filter(|n| *n > 0).unwrap_or(default)
}

fn config() -> Option<&'static Config> {
    static CFG: OnceLock<Option<Config>> = OnceLock::new();
    CFG.get_or_init(|| {
        let on = std::env::var("AW_YOUTUBE_DIRECT").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"));
        on.then(|| Config {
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
    Some(if found {
        (true, format!("{} play(s), then {} s rest", c.limit, c.rest.as_secs()))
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

/// ask yt-dlp for the address of the audio stream
fn audio_url(program: &str, id: &str) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(["--ignore-config", "--no-playlist", "--no-warnings", "--no-progress", "-f", FORMAT, "--print", "urls", "--"])
        .arg(format!("https://www.youtube.com/watch?v={id}"))
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped())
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
            Ok(None) if start.elapsed() < DEADLINE => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("yt-dlp took too long".into());
            }
        }
    };
    let out = out.join().unwrap_or_default();
    if !status.success() {
        let err = err.join().unwrap_or_default();
        return Err(err.lines().last().unwrap_or("yt-dlp failed").chars().take(200).collect());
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
        tracing::info!("youtube direct: resting, using the matched audio for {id}");
        return None;
    }
    match audio_url(&c.program, id) {
        Ok(url) => {
            tracing::info!("youtube direct: playing {id} from YouTube");
            lock(&LAST).push((id.to_string(), url.clone(), Instant::now()));
            Some(url)
        }
        Err(e) if e.contains("not a bot") => {
            quota().pause(Instant::now(), c.rest);
            tracing::warn!("youtube direct: YouTube is asking this server to prove it is not a bot; resting {} s", c.rest.as_secs());
            None
        }
        Err(e) => {
            quota().give_back();
            tracing::warn!("youtube direct: {id}: {e}; using the matched audio");
            None
        }
    }
}

/// engine hook: Some(..) for our tokens, None for every other URL
pub fn resolve_play(u: &str) -> Option<Result<String, String>> {
    let (id, matched) = u.strip_prefix(PREFIX)?.split_once(':')?;
    if let Some(url) = config().filter(|_| valid_id(id)).and_then(|c| direct(c, id)) { return Some(Ok(url)); }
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
        assert!(!q.take(t + Duration::from_secs(9), 3, rest));
        assert!(q.take(t + rest, 3, rest));
    }

    #[test]
    fn only_real_video_ids_reach_the_command_line() {
        assert!(valid_id("dQw4w9WgXcQ"));
        for bad in ["", "--exec=calc", "dQw4w9WgXc", "dQw4w9WgXcQ&x", "abc def ghi"] { assert!(!valid_id(bad), "{bad}"); }
    }
}
