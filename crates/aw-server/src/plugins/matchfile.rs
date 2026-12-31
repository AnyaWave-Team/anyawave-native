//! The matches of resolve.rs in a file, so that a restart does not search for and listen to every song again: that costs
//! more CPU time than a third of playing the song.
//!
//! AW_MATCH_FILE=aw-matches.json (default, in the working directory; off = keep them in memory only). The file holds the
//! names of songs and the links of their audio, nothing about who played them. It can be deleted at any time.
use super::{resolve::{Cand, Hit}, soundcheck::Verdict};
use serde_json::{json, Value};
use std::{collections::HashMap, io::Write, path::{Path, PathBuf}, time::{Duration, SystemTime, UNIX_EPOCH}};

/// Raise this when the matching gets better: what an older version found is then looked for again.
const VERSION: u64 = 5;
/// from this one on the true copies are still right, only what was found for want of one is looked for again
const COPIES_SINCE: u64 = 2;
/// a file larger than this is not ours
const MAX_BYTES: u64 = 64 << 20;

/// None: turned off
pub fn path() -> Option<PathBuf> {
    match std::env::var("AW_MATCH_FILE") {
        Ok(v) if matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "none" | "0" | "false" | "no") => None,
        Ok(v) if !v.trim().is_empty() => Some(v.trim().into()),
        _ => Some("aw-matches.json".into()),
    }
}

fn verdict_name(v: Option<Verdict>) -> &'static str {
    match v { None => "name", Some(Verdict::TrueCopy) => "copy", Some(Verdict::NoTrueCopy) => "other", Some(Verdict::NoPreview) => "nopreview" }
}

/// `settings`: matches found under other settings are not reused
pub fn to_text(hits: &HashMap<String, Hit>, settings: &str) -> String {
    let list: Vec<Value> = hits.iter().filter(|(_, h)| h.fresh()).map(|(key, h)| {
        let cands: Vec<Value> = h.cands.iter().map(|c| json!([c.title, c.author, c.duration_ms, c.url, c.doubtful, c.speed, c.hope, c.cover])).collect();
        json!([key, h.at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()), verdict_name(h.sound), h.url, cands])
    }).collect();
    json!({"version": VERSION, "settings": settings, "matches": list}).to_string()
}

pub fn from_text(text: &str, settings: &str) -> Result<HashMap<String, Hit>, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("not readable: {e}"))?;
    let version = v["version"].as_u64().filter(|v| (COPIES_SINCE..=VERSION).contains(v));
    let (Some(version), true) = (version, v["settings"] == settings) else { return Err("written by another version or with other settings".into()) };
    let https = |v: &Value| v.as_str().filter(|u| u.starts_with("https://")).map(str::to_string);
    let now = SystemTime::now();
    Ok(v["matches"].as_array().into_iter().flatten().filter_map(|m| {
        let hit = Hit {
            // a clock that was wrong must not keep a match for ever
            at: UNIX_EPOCH.checked_add(Duration::from_secs(m[1].as_u64()?))?.min(now),
            sound: match m[2].as_str()? {
                "name" => None,
                "copy" => Some(Verdict::TrueCopy),
                "other" => Some(Verdict::NoTrueCopy),
                "nopreview" => Some(Verdict::NoPreview),
                _ => return None,
            },
            url: https(&m[3])?,
            cands: m[4].as_array()?.iter().filter_map(|c| Some(Cand {
                title: c[0].as_str()?.into(), author: c[1].as_str()?.into(), duration_ms: c[2].as_u64()?, preview_only: false, url: https(&c[3])?, doubtful: c[4].as_bool().unwrap_or(true), speed: c[5].as_f64().unwrap_or(1.0), bytes: 0, low: 0,
                hope: c[6].as_u64().map_or(0, |h| h.min(super::resolve::MOST_HOPE as u64) as u8), cover: c[7].as_bool().unwrap_or(false)
            })).collect(),
        };
        (hit.fresh() && (version == VERSION || hit.sound == Some(Verdict::TrueCopy))).then_some((m[0].as_str()?.to_string(), hit))
    }).collect())
}

/// Ok(None): there is no file yet
pub fn read(path: &Path) -> Result<Option<String>, String> {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
        Ok(m) if m.len() > MAX_BYTES => return Err("too large".into()),
        Ok(_) => {}
    }
    std::fs::read_to_string(path).map(Some).map_err(|e| e.to_string())
}

/// The old file stays whole until the new one is complete.
pub fn write(path: &Path, text: &str) -> std::io::Result<()> {
    let mut name = path.as_os_str().to_owned();
    name.push(".new");
    let new = PathBuf::from(name);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; o.mode(0o600); }
    let done = o.open(&new).and_then(|mut f| f.write_all(text.as_bytes())).and_then(|_| std::fs::rename(&new, path));
    if done.is_err() { let _ = std::fs::remove_file(&new); }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(age_s: u64, url: &str, sound: Option<Verdict>) -> Hit {
        let cands = vec![Cand { title: "เพลง \"A\"".into(), author: "B".into(), duration_ms: 200_000, preview_only: false, url: "https://c".into(), doubtful: false, speed: 1.0, bytes: 0, low: 0, hope: 3, cover: false }];
        Hit { at: SystemTime::now() - Duration::from_secs(age_s), url: url.into(), sound, cands }
    }

    #[test]
    fn matches_survive_a_restart_until_they_are_old() {
        const DAY: u64 = 86_400;
        let all = HashMap::from([
            ("copy".to_string(), hit(20 * DAY, "https://1", Some(Verdict::TrueCopy))),
            ("old copy".to_string(), hit(31 * DAY, "https://2", Some(Verdict::TrueCopy))),
            ("other".to_string(), hit(DAY, "https://3", Some(Verdict::NoTrueCopy))),
            ("old other".to_string(), hit(3 * DAY, "https://4", Some(Verdict::NoTrueCopy))),
            ("name".to_string(), hit(3600, "https://5", None)),
            ("file".to_string(), hit(0, "file:///etc/passwd", None)),
        ]);
        let text = to_text(&all, "on");
        let back = from_text(&text, "on").unwrap();
        let mut keys: Vec<&str> = back.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["copy", "name", "other"]);
        assert_eq!((back["copy"].url.as_str(), back["copy"].sound), ("https://1", Some(Verdict::TrueCopy)));
        assert_eq!((back["name"].cands[0].title.as_str(), back["name"].cands[0].duration_ms, back["name"].cands[0].hope), ("เพลง \"A\"", 200_000, 3));
        assert!(back["copy"].at.elapsed().unwrap() >= Duration::from_secs(20 * DAY - 2), "it does not get younger");
        assert!(from_text(&text, "off").is_err() && from_text("{\"version\":0}", "on").is_err());
    }

    #[test]
    fn true_copies_of_the_version_before_are_kept() {
        let all = HashMap::from([("copy".to_string(), hit(60, "https://1", Some(Verdict::TrueCopy))), ("other".to_string(), hit(60, "https://2", Some(Verdict::NoTrueCopy))), ("name".to_string(), hit(60, "https://3", None))]);
        let written_by = |v: u64| to_text(&all, "on").replace(&format!("\"version\":{VERSION}"), &format!("\"version\":{v}"));
        assert_eq!(from_text(&written_by(VERSION), "on").unwrap().len(), 3);
        assert_eq!(from_text(&written_by(2), "on").unwrap().into_keys().collect::<Vec<_>>(), ["copy"]);
        assert!(from_text(&written_by(1), "on").is_err() && from_text(&written_by(VERSION + 1), "on").is_err());
        // the speed of an upload that was not compared yet is not lost
        let mut h = hit(0, "https://4", None);
        h.cands[0].speed = 1.1107;
        assert_eq!(from_text(&to_text(&HashMap::from([("k".to_string(), h)]), "on"), "on").unwrap()["k"].cands[0].speed, 1.1107);
    }

    #[test]
    fn a_broken_file_is_no_problem() {
        for t in ["", "[", "null", "[1,2]"] { assert!(from_text(t, "on").is_err(), "{t}"); }
        let t = format!("{{\"version\":{VERSION},\"settings\":\"on\",\"matches\":[1,[],[\"k\",\"x\"],[\"k\",99999999999999999999,\"copy\",\"https://x\",[]],[\"far\",18446744073709551615,\"copy\",\"https://x\",[]]]}}");
        assert!(from_text(&t, "on").unwrap().is_empty());
        let t = format!("{{\"version\":{VERSION},\"settings\":\"on\",\"matches\":[[\"future\",99999999999,\"copy\",\"https://x\",[]]]}}");
        assert!(from_text(&t, "on").unwrap()["future"].at <= SystemTime::now());
    }

    #[test]
    fn the_file_is_replaced_as_a_whole() {
        let p = std::env::temp_dir().join(format!("aw-matchfile-{}.json", std::process::id()));
        assert_eq!(read(&p), Ok(None));
        write(&p, "one, longer").unwrap();
        write(&p, "two").unwrap();
        assert_eq!(read(&p), Ok(Some("two".into())));
        std::fs::remove_file(&p).unwrap();
        assert!(write(Path::new("/nowhere/x.json"), "x").is_err());
    }
}
