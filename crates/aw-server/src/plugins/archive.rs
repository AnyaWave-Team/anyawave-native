//! The Internet Archive (archive.org) as a further source of audio: people keep whole albums and single songs there, and
//! its search is open to programs. It takes a second or two to answer and longer to send, so resolve.rs only asks when
//! neither SoundCloud nor Audius has a true copy, and what it finds must sound like the official preview.
//!
//! AW_ARCHIVE=off turns it off.
use super::{resolve::Cand, util};
use aw_engine::sources::{shortcut, slimjson, soundcloud as sc};
use serde_json::Value;
use std::{sync::{Mutex, OnceLock}, time::Duration};

pub const FILES: &str = "https://archive.org/download/";
/// items whose files are looked at, and how many at once (each is a request)
const ITEMS: usize = 12;
const AT_ONCE: usize = 4;

pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !matches!(std::env::var("AW_ARCHIVE").unwrap_or_default().trim().to_ascii_lowercase().as_str(), "off" | "none" | "0" | "false" | "no"))
}

/// a phrase of the search language: what has a meaning in it is left out
fn phrase(s: &str) -> String { format!("\"{}\"", s.replace(['"', '\\'], " ").trim()) }

fn query(artist: &str, song: &str) -> String {
    let by = if artist.trim().is_empty() { String::new() } else { format!(" AND {}", phrase(artist)) };
    format!("title:{}{by} AND mediatype:audio", phrase(song))
}

/// "293.4" or "4:53"
fn length_ms(v: &Value) -> Option<u64> {
    let s = v.as_str()?.split(':').try_fold(0.0, |sum, part| Some(sum * 60.0 + part.parse::<f64>().ok()?))?;
    (s.is_finite() && s > 0.0 && s < 1e6).then_some((s * 1000.0) as u64)
}

/// a text field, which can also be a list
fn text(v: &Value) -> &str { v.as_str().or_else(|| v[0].as_str()).unwrap_or("") }

/// The MP3 files of an item. For other formats the archive makes one, and FLAC takes too long to read.
fn files(id: &str, v: &Value) -> Vec<Cand> {
    let meta = &v["metadata"];
    if v["is_dark"] == true || text(&meta["access-restricted-item"]) == "true" { return Vec::new(); }
    let mp3: Vec<&Value> = v["files"].as_array().into_iter().flatten()
        .filter(|f| f["name"].as_str().is_some_and(|n| n.to_ascii_lowercase().ends_with(".mp3")) && !text(&f["format"]).contains("64K") && f["private"] != "true").collect();
    // where it is without the redirect
    let at = v["d1"].as_str().or_else(|| v["server"].as_str()).filter(|h| h.ends_with(".archive.org") && !h.contains('/')).zip(v["dir"].as_str().filter(|d| d.starts_with('/')));
    mp3.iter().filter_map(|f| {
        let name = f["name"].as_str()?;
        let stem = name.rsplit('/').next()?.rsplit_once('.')?.0.replace('_', " ");
        let own = text(&f["title"]);
        // The name of a file often says more than its tag, for example that it is a cover. A single file goes by its item.
        let title = if own.is_empty() || stem.contains(own) { stem } else { format!("{own} ({stem})") };
        let title = if mp3.len() == 1 { format!("{title} | {}", text(&meta["title"])) } else { title };
        let author = [text(&f["artist"]), text(&f["creator"]), text(&meta["creator"])].into_iter().find(|a| !a.is_empty()).unwrap_or("").to_string();
        let path = name.split('/').map(sc::enc).collect::<Vec<_>>().join("/");
        let url = format!("{FILES}{}/{path}", sc::enc(id));
        if let Some((host, dir)) = at { shortcut::hint(&url, &format!("https://{host}{dir}/{path}")); }
        Some(Cand { title, author, duration_ms: length_ms(&f["length"])?, preview_only: false, url, doubtful: false })
    }).collect()
}

/// Files that may be the song, by the names of their items. Err: the archive did not answer.
pub fn search(artist: &str, song: &str) -> Result<Vec<Cand>, String> {
    let a = sc::agent_waiting(8);
    let url = format!("https://archive.org/advancedsearch.php?q={}&fl%5B%5D=identifier&rows={ITEMS}&output=json", sc::enc(&query(artist, song)));
    let v = slimjson::parse(&util::get(&a, &url, &[])?, &["response", "docs", "identifier"])?;
    let ids: Vec<String> = v["response"]["docs"].as_array().ok_or("archive.org: no list of items")?.iter().filter_map(|d| d["identifier"].as_str().map(str::to_string)).collect();
    let (next, out) = (Mutex::new(ids.iter().enumerate()), Mutex::new(Vec::new()));
    let lock = |m: &Mutex<Vec<_>>, x| m.lock().unwrap_or_else(|p| p.into_inner()).push(x);
    std::thread::scope(|s| for _ in 0..AT_ONCE.min(ids.len()) {
        s.spawn(|| loop {
            let Some((nr, id)) = next.lock().unwrap_or_else(|p| p.into_inner()).next() else { return };
            const KEEP: [&str; 17] = ["d1", "server", "dir", "is_dark", "metadata", "access-restricted-item", "title", "creator", "artist", "files", "name", "format", "length", "private", "source", "error", "size"];
            let item = util::get(&a, &format!("https://archive.org/metadata/{}", sc::enc(id)), &[]).and_then(|t| slimjson::parse(&t, &KEEP));
            match item {
                Ok(v) => lock(&out, (nr, files(id, &v))),
                Err(e) => tracing::debug!("resolve: {e}"),
            }
        });
    });
    let mut found = out.into_inner().unwrap_or_else(|p| p.into_inner());
    if found.is_empty() && !ids.is_empty() { return Err("archive.org: no item could be read".into()); }
    found.sort_by_key(|(nr, _)| *nr);
    Ok(found.into_iter().flat_map(|(_, c)| c).collect())
}

/// time to listen to its files, all together: they arrive slowly
pub const TIME: Duration = Duration::from_secs(25);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_question_cannot_be_broken_by_a_title() {
        assert_eq!(query("ABBA", "Gimme! (A \"Man\")"), "title:\"Gimme! (A  Man )\" AND \"ABBA\" AND mediatype:audio");
        assert_eq!(query(" ", "x\\"), "title:\"x\" AND mediatype:audio");
    }

    #[test]
    fn lengths_come_in_two_ways() {
        for (t, ms) in [("293.4", Some(293_400)), ("4:53", Some(293_000)), ("1:00:01", Some(3_601_000)), ("0", None), ("", None), ("x:1", None), ("inf", None)] { assert_eq!(length_ms(&json!(t)), ms, "{t}"); }
        assert_eq!(length_ms(&json!(null)), None);
    }

    #[test]
    fn the_songs_of_an_item_are_listed() {
        let item = json!({"d1": "ia1.us.archive.org", "dir": "/2/items/an item", "metadata": {"title": "Best of", "creator": ["Band", "Guest"]}, "files": [
            {"name": "CD 1/01 Song_é.mp3", "format": "VBR MP3", "length": "200.5", "title": "Song é"},
            {"name": "02.mp3", "format": "VBR MP3", "length": "3:00", "title": "Other", "artist": "Someone"},
            {"name": "01 Song.flac", "format": "Flac", "length": "200"},
            {"name": "x_64kb.mp3", "format": "64Kbps MP3", "length": "200"},
            {"name": "no length.mp3", "format": "VBR MP3"}, {"name": "secret.mp3", "length": "1", "private": "true"}]});
        let f: Vec<_> = files("an item", &item).into_iter().map(|c| (c.title, c.author, c.duration_ms, c.url)).collect();
        assert_eq!(f, [
            ("01 Song é".to_string(), "Band".to_string(), 200_500, format!("{FILES}an%20item/CD%201/01%20Song_%C3%A9.mp3")),
            ("Other (02)".to_string(), "Someone".to_string(), 180_000, format!("{FILES}an%20item/02.mp3"))]);
        let one = json!({"metadata": {"title": "Numb by Linkin Park"}, "files": [{"name": "audio.mp3", "length": "186"}]});
        assert_eq!(files("x", &one)[0].title, "audio | Numb by Linkin Park");
        assert!(files("x", &json!({"metadata": {"access-restricted-item": "true"}, "files": one["files"]})).is_empty());
        assert!(files("x", &json!({})).is_empty() && files("x", &json!([])).is_empty());
    }
}
