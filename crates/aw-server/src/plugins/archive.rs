//! The Internet Archive (archive.org) as a further source of audio: people keep whole albums and single songs there, and
//! its search is open to programs. It takes a second or two to answer and longer to send, so resolve.rs asks it when a
//! player waits and neither SoundCloud nor Audius has shown a true copy yet, or when they have none. What it finds must
//! sound like the official preview.
//!
//! AW_ARCHIVE=off turns it off.
use super::{resolve::{names_version, norm, Cand}, util};
use aw_engine::cpushare;
use aw_engine::sources::{shortcut, slimjson, soundcloud as sc};
use serde_json::Value;
use std::{collections::HashMap, sync::{Mutex, OnceLock}, time::{Duration, Instant}};

pub const FILES: &str = "https://archive.org/download/";
/// items whose files are looked at, and how many at once (each is a request)
const ITEMS: usize = 10;
const AT_ONCE: usize = 5;
/// It mostly answers in a second. Asked once more after the first, given up after the second.
const LATE: Duration = Duration::from_millis(1800);
const MOST: Duration = Duration::from_secs(8);
/// answers of the search: those whose names say most are looked at
const ANSWERS: usize = 40;

pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| !matches!(std::env::var("AW_ARCHIVE").unwrap_or_default().trim().to_ascii_lowercase().as_str(), "off" | "none" | "0" | "false" | "no"))
}

/// a phrase of the search language: what has a meaning in it is left out
fn phrase(s: &str) -> String { format!("\"{}\"", s.replace(['"', '\\'], " ").trim()) }

/// What to look for.
pub enum Ask<'a> {
    /// items named after the song, and those of the artist that list it
    Song,
    /// items named after an album that has the song
    Albums(&'a [String]),
}

// Every pair is in brackets: the search does not know that AND binds closer than OR.
fn query(artist: &str, song: &str, ask: &Ask) -> String {
    let (song, by) = (phrase(song), phrase(artist));
    let nobody = artist.trim().is_empty();
    let of_artist = format!("(title:{by} OR creator:{by})");
    let what = match ask {
        Ask::Song if nobody => format!("title:{song}"),
        Ask::Song => format!("((title:{song} AND {by}) OR ({song} AND {of_artist}))"),
        // "V" is in many titles
        Ask::Albums(all) => format!("({})", all.iter().map(|a| {
            if a.chars().count() < 4 { format!("(title:{} AND {of_artist})", phrase(a)) } else { format!("(title:{} AND {by})", phrase(a)) }
        }).collect::<Vec<_>>().join(" OR ")),
    };
    format!("{what} AND mediatype:audio")
}

/// The items to look at: those named after what is looked for, then the rest. Remixes and covers come last: a famous song
/// has more of them than are looked at.
fn likeliest(docs: &[Value], song: &str, ask: &Ask) -> Vec<String> {
    let named = |d: &Value| {
        let title = format!(" {} ", norm(text(&d["title"])));
        let has = |n: &str| title.contains(&format!(" {} ", norm(n)));
        match ask { Ask::Song => has(song), Ask::Albums(all) => all.iter().any(|a| has(a)) }
    };
    let (other, usual): (Vec<&Value>, Vec<&Value>) = docs.iter().partition(|d| names_version(&norm(text(&d["title"])), &norm(song)));
    let (mut first, rest): (Vec<&Value>, Vec<&Value>) = usual.into_iter().partition(|d| named(d));
    first.extend(rest);
    first.extend(other);
    first.into_iter().filter_map(|d| d["identifier"].as_str().map(str::to_string)).take(ITEMS).collect()
}

/// "07IDGAF (feat. X)" -> "IDGAF (feat. X)", when the song calls itself "IDGAF": the number is that of the track
fn without_number(stem: &str, own: &str) -> String {
    let rest = stem.trim_start_matches(|c: char| !c.is_alphabetic());
    if !own.is_empty() && !stem.starts_with(own) && rest.starts_with(own) { rest.to_string() } else { stem.to_string() }
}

/// "293.4" or "4:53"
fn length_ms(v: &Value) -> Option<u64> {
    let s = v.as_str()?.split(':').try_fold(0.0, |sum, part| Some(sum * 60.0 + part.parse::<f64>().ok()?))?;
    (s.is_finite() && s > 0.0 && s < 1e6).then_some((s * 1000.0) as u64)
}

/// a text field, which can also be a list
fn text(v: &Value) -> &str { v.as_str().or_else(|| v[0].as_str()).unwrap_or("") }

fn path_of(name: &str) -> String { name.split('/').map(sc::enc).collect::<Vec<_>>().join("/") }

/// The lossless file that the archive made `path` from (both as they are in an address), and how many bytes of it a second
/// takes. Its length must be the same.
fn made_from(v: &Value, path: &str) -> Option<(String, u64)> {
    let all = v["files"].as_array()?;
    let f = all.iter().find(|f| f["name"].as_str().is_some_and(|n| path_of(n) == path))?;
    let name = f["original"].as_str().filter(|n| [".flac", ".wav"].iter().any(|e| n.to_ascii_lowercase().ends_with(e)))?;
    let o = all.iter().find(|o| o["name"] == name && o["private"] != "true")?;
    let (len, bytes) = (length_ms(&o["length"])?, o["size"].as_str()?.parse::<u64>().ok()?);
    (length_ms(&f["length"])?.abs_diff(len) <= 1_500).then(|| (path_of(name), bytes.saturating_mul(1000) / len.max(1)))
}

/// The lossless original of one of the archive's files, see `made_from`. The archive is asked once an hour at most.
pub fn original(url: &str) -> Option<(String, u64)> {
    const KEEP: Duration = Duration::from_secs(3600);
    const MOST: usize = 200;
    type Known = HashMap<String, (Instant, Option<(String, u64)>)>;
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    let (id, path) = url.strip_prefix(FILES).filter(|_| on())?.split_once('/')?;
    let known = || KNOWN.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, o)) = known().as_ref().and_then(|m| m.get(url)).filter(|(t, _)| t.elapsed() < KEEP) { return o.clone(); }
    // one try: the usual file is there if it fails
    let answer = sc::agent_waiting(5).get(&format!("https://archive.org/metadata/{id}")).call().ok()?;
    const FIELDS: [&str; 6] = ["files", "name", "original", "length", "size", "private"];
    let v = slimjson::parse(&sc::body_text(answer).ok()?, &FIELDS).ok()?;
    // no shorter way to it (see files()): measured, that one gives 1 Mbit/s, the usual one mostly 9 to 75. Enough for an MP3 only
    let found = made_from(&v, path).map(|(p, need)| (format!("{FILES}{id}/{p}"), need));
    if v["files"].is_array() {
        let mut g = known();
        let m = g.get_or_insert_with(HashMap::new);
        if m.len() >= MOST { m.clear(); }
        m.insert(url.to_string(), (Instant::now(), found.clone()));
    }
    found
}

/// How low the quality of a file is, for the max mode (see `Cand::low`)
fn grade(f: &Value, duration_ms: u64) -> u8 {
    if text(&f["original"]).rsplit_once('.').is_some_and(|(_, e)| ["flac", "wav"].iter().any(|l| e.eq_ignore_ascii_case(l))) { return 0; }
    let kbps = f["size"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0) * 8 / duration_ms.max(1);
    if kbps >= 240 { 0 } else if kbps >= 150 { 1 } else { 2 }
}

/// The MP3 and M4A files of an item. For other formats the archive makes an MP3, and FLAC takes too long to read.
fn files(id: &str, v: &Value) -> Vec<Cand> {
    let meta = &v["metadata"];
    if v["is_dark"] == true || text(&meta["access-restricted-item"]) == "true" { return Vec::new(); }
    let mp3: Vec<&Value> = v["files"].as_array().into_iter().flatten()
        .filter(|f| f["name"].as_str().is_some_and(|n| [".mp3", ".m4a"].iter().any(|e| n.to_ascii_lowercase().ends_with(e))) && !text(&f["format"]).contains("64K") && f["private"] != "true").collect();
    // where it is without the redirect
    let at = v["d1"].as_str().or_else(|| v["server"].as_str()).filter(|h| h.ends_with(".archive.org") && !h.contains('/')).zip(v["dir"].as_str().filter(|d| d.starts_with('/')));
    mp3.iter().filter_map(|f| {
        let name = f["name"].as_str()?;
        let stem = name.rsplit('/').next()?.rsplit_once('.')?.0.replace('_', " ");
        let own = text(&f["title"]);
        // The name of a file often says more than its tag, for example that it is a cover. A single file goes by its item.
        let title = if own.is_empty() || stem.contains(own) { without_number(&stem, own) } else { format!("{own} ({stem})") };
        let title = if mp3.len() == 1 { format!("{title} | {}", text(&meta["title"])) } else { title };
        let author = [text(&f["artist"]), text(&f["creator"]), text(&meta["creator"])].into_iter().find(|a| !a.is_empty()).unwrap_or("").to_string();
        let bytes = if name.to_ascii_lowercase().ends_with(".mp3") { f["size"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0) } else { 0 };
        let path = path_of(name);
        let url = format!("{FILES}{}/{path}", sc::enc(id));
        if let Some((host, dir)) = at { shortcut::hint(&url, &format!("https://{host}{dir}/{path}")); }
        let duration_ms = length_ms(&f["length"])?;
        // the usual modes take what comes first
        let low = if cpushare::max() { grade(f, duration_ms) } else { 0 };
        Some(Cand { title, author, duration_ms, preview_only: false, url, doubtful: false, speed: 1.0, bytes, low, hope: 0, cover: false })
    }).collect()
}

/// Looks for items that may have the song. `more` gets all files known so far whenever an item was read, and says whether to
/// go on. Err: the archive did not answer.
pub fn search(artist: &str, song: &str, ask: Ask, more: &(dyn Fn(&[Cand]) -> bool + Sync)) -> Result<(), String> {
    let t0 = Instant::now();
    let url = format!("https://archive.org/advancedsearch.php?q={}&fl%5B%5D=identifier&fl%5B%5D=title&rows={ANSWERS}&output=json", sc::enc(&query(artist, song, &ask)));
    let v = slimjson::parse(&util::get_soon(&url, LATE, MOST)?, &["response", "docs", "identifier", "title"])?;
    let ids = likeliest(v["response"]["docs"].as_array().ok_or("archive.org: no list of items")?, song, &ask);
    tracing::debug!("resolve: archive.org names {} items for \"{song}\" after {:.1} s", ids.len(), t0.elapsed().as_secs_f32());
    let (next, files_of) = (Mutex::new(ids.iter()), Mutex::new((Vec::new(), 0)));
    std::thread::scope(|s| for _ in 0..AT_ONCE.min(ids.len()) {
        s.spawn(|| loop {
            let Some(id) = next.lock().unwrap_or_else(|p| p.into_inner()).next() else { return };
            const KEEP: [&str; 18] = ["d1", "server", "dir", "is_dark", "metadata", "access-restricted-item", "title", "creator", "artist", "files", "name", "format", "length", "private", "source", "original", "error", "size"];
            match util::get_soon(&format!("https://archive.org/metadata/{}", sc::enc(id)), LATE, MOST).and_then(|t| slimjson::parse(&t, &KEEP)) {
                Ok(v) => {
                    let mut g = files_of.lock().unwrap_or_else(|p| p.into_inner());
                    g.0.extend(files(id, &v));
                    g.1 += 1;
                    if !more(&g.0) { return; }
                }
                Err(e) => tracing::debug!("resolve: {e}"),
            }
        });
    });
    let read = files_of.into_inner().unwrap_or_else(|p| p.into_inner()).1;
    if read == 0 && !ids.is_empty() { Err("archive.org: no item could be read".into()) } else { Ok(()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_question_cannot_be_broken_by_a_title() {
        assert_eq!(query("ABBA", "Gimme! (A \"Man\")", &Ask::Song), "((title:\"Gimme! (A  Man )\" AND \"ABBA\") OR (\"Gimme! (A  Man )\" AND (title:\"ABBA\" OR creator:\"ABBA\"))) AND mediatype:audio");
        assert_eq!(query("ABBA", "x", &Ask::Albums(&["Gold\"".into(), "V".into()])), "((title:\"Gold\" AND \"ABBA\") OR (title:\"V\" AND (title:\"ABBA\" OR creator:\"ABBA\"))) AND mediatype:audio");
        assert_eq!(query(" ", "x\\", &Ask::Song), "title:\"x\" AND mediatype:audio");
    }

    #[test]
    fn items_named_after_the_song_or_its_album_come_first() {
        let docs = json!([{"identifier": "radio", "title": "The Hits of 2017"}, {"identifier": "s1", "title": "Mercy"}, {"identifier": "s2", "title": ["Shawn Mendes - Mercy"]}, {"title": "no name"},
            {"identifier": "a1", "title": "Illuminate (Deluxe)"}, {"identifier": "x", "title": "Merciless"}]);
        let docs = docs.as_array().unwrap();
        assert_eq!(likeliest(docs, "Mercy", &Ask::Song), ["s1", "s2", "radio", "a1", "x"]);
        assert_eq!(likeliest(docs, "Mercy", &Ask::Albums(&["Illuminate".into()]))[0], "a1");
        // measured: "See You Again" has ten remixes, covers and parodies in front of the song
        let docs = json!([{"identifier": "r", "title": "See You Again (Danger Bootleg)"}, {"identifier": "c", "title": "See You Again Acoustic Cover"}, {"identifier": "o", "title": "Wiz Khalifa"}, {"identifier": "s", "title": "See You Again (feat. Charlie Puth)"}]);
        assert_eq!(likeliest(docs.as_array().unwrap(), "See You Again", &Ask::Song), ["s", "o", "r", "c"]);
        assert_eq!(likeliest(docs.as_array().unwrap(), "See You Again (Bootleg)", &Ask::Song), ["r", "o", "s", "c"], "a bootleg is wanted");
        let many: Vec<Value> = (0..50).map(|i| json!({"identifier": i.to_string(), "title": "x"})).collect();
        assert_eq!(likeliest(&many, "Mercy", &Ask::Song).len(), ITEMS);
        assert!(likeliest(&[], "Mercy", &Ask::Song).is_empty());
    }

    #[test]
    fn lengths_come_in_two_ways() {
        for (t, ms) in [("293.4", Some(293_400)), ("4:53", Some(293_000)), ("1:00:01", Some(3_601_000)), ("0", None), ("", None), ("x:1", None), ("inf", None)] { assert_eq!(length_ms(&json!(t)), ms, "{t}"); }
        assert_eq!(length_ms(&json!(null)), None);
    }

    #[test]
    fn the_original_of_a_file_is_the_one_it_was_made_from() {
        let item = json!({"files": [
            {"name": "CD 1/01 Song_é.flac", "length": "200", "size": "20000000"}, {"name": "CD 1/01 Song_é.mp3", "original": "CD 1/01 Song_é.flac", "length": "3:20"},
            {"name": "02.mp3", "original": "02.ogg", "length": "10"}, {"name": "02.ogg", "length": "10", "size": "9"},
            {"name": "03.mp3", "length": "10"}, {"name": "03.flac", "length": "10", "size": "9"},
            {"name": "04.mp3", "original": "04.flac", "length": "10"}, {"name": "04.flac", "length": "10", "size": "9", "private": "true"},
            {"name": "05.mp3", "original": "05.wav", "length": "10"}, {"name": "05.wav", "length": "60", "size": "9"},
            {"name": "06.mp3", "original": "06.WAV", "length": "10"}, {"name": "06.WAV", "length": "10", "size": "5000"}]});
        assert_eq!(made_from(&item, "CD%201/01%20Song_%C3%A9.mp3"), Some(("CD%201/01%20Song_%C3%A9.flac".to_string(), 100_000)));
        assert_eq!(made_from(&item, "06.mp3"), Some(("06.WAV".to_string(), 500)));
        for (p, why) in [("02.mp3", "not lossless"), ("03.mp3", "nobody says that one is made from the other"), ("04.mp3", "not public"), ("05.mp3", "another length"), ("07.mp3", "no such file")] {
            assert_eq!(made_from(&item, p), None, "{why}");
        }
        assert_eq!(original("https://example.org/a.mp3"), None);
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
            ("Song é".to_string(), "Band".to_string(), 200_500, format!("{FILES}an%20item/CD%201/01%20Song_%C3%A9.mp3")),
            ("Other (02)".to_string(), "Someone".to_string(), 180_000, format!("{FILES}an%20item/02.mp3"))]);
        let glued = json!({"metadata": {}, "files": [{"name": "07IDGAF (feat. X).mp3", "title": "IDGAF", "length": "139", "size": "5000"},
            {"name": "08 IDGAF (feat. X) cover.m4a", "title": "IDGAF (feat. X)", "length": "139", "size": "5000"}]});
        assert_eq!(files("x", &glued).into_iter().map(|c| (c.title, c.bytes)).collect::<Vec<_>>(), [("IDGAF (feat. X)".to_string(), 5000), ("IDGAF (feat. X) cover".to_string(), 0)]);
        let one = json!({"metadata": {"title": "Numb by Linkin Park"}, "files": [{"name": "audio.mp3", "length": "186"}]});
        assert_eq!(files("x", &one)[0].title, "audio | Numb by Linkin Park");
        assert!(files("x", &json!({"metadata": {"access-restricted-item": "true"}, "files": one["files"]})).is_empty());
        assert!(files("x", &json!({})).is_empty() && files("x", &json!([])).is_empty());
    }
}
