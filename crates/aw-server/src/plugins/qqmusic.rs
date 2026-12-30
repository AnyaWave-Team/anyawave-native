//! QQ Music (QQ音乐): metadata only (title, artists, length, cover). Audio is matched when the track is played
//! (SoundCloud first, then Audius, see resolve.rs). QQ Music's own streams need a QQ login and are region locked,
//! so this plugin never plays them.
//! Uses the public web endpoints of y.qq.com (no key, no login). Unofficial: they can change without notice.
//! Links (y.qq.com, i.y.qq.com, c6.y.qq.com share links): song (songDetail / playsong.html?songmid=), album,
//! playlist, toplist and singer (top songs). Search: `qqsearch:` (also `qqmusicsearch:`).
use super::util::{get, path_segments, query_param, meta_track, Meta};
use super::{far::Far, Loaded, Plugin};
use aw_engine::sources::soundcloud as sc;
use serde_json::{json, Value};
use std::time::Duration;

pub struct QqMusic;

const SRC: &str = "qqmusic";
const SEARCH_PREFIXES: [&str; 2] = ["qqsearch:", "qqmusicsearch:"];
const MUSICU: &str = "https://u.y.qq.com/cgi-bin/musicu.fcg";
const SEARCH_URL: &str = "https://shc.y.qq.com/soso/fcgi-bin/search_for_qq_cp";
const ALBUM_URL: &str = "https://i.y.qq.com/v8/fcg-bin/fcg_v8_album_info_cp.fcg";
const PLAYLIST_URL: &str = "https://i.y.qq.com/qzone-music/fcg-bin/fcg_ucc_getcdinfo_byids_cp.fcg";
const TOPLIST_URL: &str = "https://i.y.qq.com/v8/fcg-bin/fcg_v8_toplist_cp.fcg";
/// one song by its id; from here its answers take half as long as those of the gateway
const SONG_URL: &str = "https://i.y.qq.com/v8/fcg-bin/fcg_play_single_song.fcg";
const HEADERS: [(&str, &str); 2] = [("Referer", "https://y.qq.com/"), ("Accept", "application/json, text/plain, */*")];
const MAX_TRACKS: usize = 100;
/// songs, albums, playlists and toplists are all behind it
pub static NEAR: Far = Far::new("https://i.y.qq.com/v8/fcg-bin/fcg_play_single_song.fcg?format=json", 1);

fn host_without_port(id: &str) -> String {
    sc::host_of(id).unwrap_or_default().split(':').next().unwrap_or("").to_string()
}

fn is_qq(id: &str) -> bool {
    let h = host_without_port(id);
    h == "y.qq.com" || h.ends_with(".y.qq.com")
}

/// share links that redirect to the real page
fn is_short(id: &str) -> bool { host_without_port(id) == "c6.y.qq.com" }

fn search_query(id: &str) -> Option<&str> {
    SEARCH_PREFIXES.iter().find_map(|p| id.strip_prefix(p))
}

fn alnum(s: &str) -> bool { !s.is_empty() && s.len() <= 24 && s.chars().all(|c| c.is_ascii_alphanumeric()) }
fn digits(s: &str) -> bool { !s.is_empty() && s.len() <= 20 && s.chars().all(|c| c.is_ascii_digit()) }

/// ("song" | "album" | "playlist" | "toplist" | "singer", id) from a y.qq.com link
fn parse_ref(url: &str) -> Option<(&'static str, String)> {
    if let Some(m) = query_param(url, "songmid").filter(|m| alnum(m)) { return Some(("song", m)); }
    let segs = path_segments(url);
    // a playlist shared from the app
    if segs.last().is_some_and(|s| s == "taoge.html") { return query_param(url, "id").filter(|i| digits(i)).map(|i| ("playlist", i)); }
    let i = segs.iter().position(|s| matches!(s.as_str(), "songDetail" | "song" | "albumDetail" | "album" | "playlist" | "toplist" | "singer"))?;
    let id = segs.get(i + 1)?.trim_end_matches(".html").to_string();
    let kind = match segs[i].as_str() {
        "songDetail" | "song" => "song",
        "albumDetail" | "album" => "album",
        "playlist" => "playlist",
        "toplist" => "toplist",
        _ => "singer",
    };
    let ok = if matches!(kind, "playlist" | "toplist") { digits(&id) } else { alnum(&id) };
    if ok { Some((kind, id)) } else { None }
}

fn resolve_short(a: &ureq::Agent, url: &str) -> Result<String, String> {
    let u = if url.starts_with("http://") || url.starts_with("https://") { url.to_string() } else { format!("https://{url}") };
    let r = a.get(&u).call().map_err(|e| match e {
        ureq::Error::Status(c, _) => format!("qqmusic: the share link answered HTTP {c}"),
        ureq::Error::Transport(t) => format!("qqmusic: the share link could not be opened ({})", t.kind()),
    })?;
    let fin = r.get_url().to_string();
    if is_qq(&fin) && !is_short(&fin) && parse_ref(&fin).is_some() { Ok(fin) } else {
        Err("qqmusic: the share link does not lead to a song, album, playlist, toplist or singer".to_string())
    }
}

// ------------------------------------------------------------------ requests
/// some endpoints answer `callback({...})` instead of plain JSON
fn strip_jsonp(t: &str) -> &str {
    let t = t.trim();
    if t.starts_with('{') { return t; }
    match (t.find('('), t.rfind(')')) {
        (Some(a), Some(b)) if b > a => t[a + 1..b].trim(),
        _ => t,
    }
}

fn get_api(a: &ureq::Agent, url: &str) -> Result<Value, String> { read_json(get(a, url, &HEADERS)) }

/// the same for i.y.qq.com
fn near_api(url: &str) -> Result<Value, String> { read_json(NEAR.get(url, &HEADERS)) }

fn read_json(answer: Result<String, String>) -> Result<Value, String> {
    let t = answer.map_err(|e| format!("qqmusic: {e}"))?;
    serde_json::from_str(strip_jsonp(&t)).map_err(|e| format!("qqmusic: the answer is not JSON ({e})"))
}

/// the "musicu" gateway takes one JSON body with any number of named requests
fn musicu(a: &ureq::Agent, requests: Value) -> Result<Value, String> {
    let mut body = json!({"comm": {"cv": 0, "ct": 24, "format": "json", "uin": 0}});
    if let (Some(b), Some(r)) = (body.as_object_mut(), requests.as_object()) {
        for (k, v) in r { b.insert(k.clone(), v.clone()); }
    }
    let mut last = String::new();
    for attempt in 0..2u64 {
        let res = a.post(MUSICU).set("Content-Type", "application/json").set("Referer", "https://y.qq.com/").send_string(&body.to_string());
        match res {
            Ok(r) => {
                let t = r.into_string().map_err(|e| format!("qqmusic: {e}"))?;
                return serde_json::from_str(&t).map_err(|e| format!("qqmusic: the answer is not JSON ({e})"));
            }
            Err(ureq::Error::Status(c, _)) => {
                last = format!("qqmusic: gateway answered HTTP {c}");
                if !(c == 429 || c >= 500) { return Err(last); }
            }
            Err(ureq::Error::Transport(t)) => last = format!("qqmusic: gateway request failed ({})", t.kind()),
        }
        if attempt == 0 { std::thread::sleep(Duration::from_millis(400)); }
    }
    Err(last)
}

// ------------------------------------------------------------------ songs
fn non_empty(s: Option<&str>) -> Option<&str> { s.map(str::trim).filter(|x| !x.is_empty()) }

fn interval_secs(v: &Value) -> u64 {
    v.as_u64().or_else(|| v.as_f64().filter(|x| *x > 0.0).map(|x| x as u64)).or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0)
}

fn singers_of(song: &Value) -> String {
    let names: Vec<&str> = song["singer"].as_array().map(|a| a.iter().filter_map(|s| non_empty(s["name"].as_str()).or(non_empty(s["title"].as_str()))).collect()).unwrap_or_default();
    if names.is_empty() { "Unknown".to_string() } else { names.join(", ") }
}

/// Song objects come in two shapes: the new one (mid, name / title, album{mid}) and the old one (songmid, songname,
/// albummid). Both are read here. `cover` is used when the song has no album of its own (album listings).
fn meta_of(song: &Value, cover: Option<&str>) -> Option<Meta> {
    let mid = non_empty(song["mid"].as_str()).or(non_empty(song["songmid"].as_str())).filter(|m| alnum(m))?;
    let title = non_empty(song["name"].as_str()).or(non_empty(song["title"].as_str())).or(non_empty(song["songname"].as_str()))?;
    let album_mid = non_empty(song["album"]["mid"].as_str()).or(non_empty(song["albummid"].as_str())).filter(|m| alnum(m));
    let singer_mid = song["singer"][0]["mid"].as_str().filter(|m| alnum(m));
    let artwork = album_mid.map(|m| format!("https://y.gtimg.cn/music/photo_new/T002R300x300M000{m}.jpg"))
        .or_else(|| cover.map(|c| c.to_string()))
        .or_else(|| singer_mid.map(|m| format!("https://y.gtimg.cn/music/photo_new/T001R300x300M000{m}.jpg")));
    Some(Meta {
        identifier: mid.to_string(), title: title.to_string(), author: singers_of(song),
        length_ms: interval_secs(&song["interval"]) * 1000,
        uri: format!("https://y.qq.com/n/ryqq/songDetail/{mid}"), artwork, isrc: None,
    })
}

fn tracks_of<'a>(songs: impl Iterator<Item = &'a Value>, cover: Option<&str>) -> Vec<Value> {
    songs.filter_map(|s| meta_of(s, cover)).take(MAX_TRACKS).map(|m| meta_track(SRC, &m)).collect()
}

/// None: not in this list, or it did not answer. The gateway is asked then.
fn song_of_list(v: &Value, mid: &str) -> Option<Meta> {
    v["data"].as_array()?.iter().find(|s| s["mid"] == mid).and_then(|s| meta_of(s, None)).filter(|m| m.length_ms > 0)
}

fn song(a: &ureq::Agent, mid: &str) -> Result<Loaded, String> {
    if let Some(m) = near_api(&format!("{SONG_URL}?songmid={mid}&tpl=yqq_song_detail&format=json")).ok().and_then(|v| song_of_list(&v, mid)) {
        return Ok(Loaded::Track(meta_track(SRC, &m)));
    }
    let v = musicu(a, json!({"info": {"module": "music.pf_song_detail_svr", "method": "get_song_detail_yqq", "param": {"song_mid": mid, "song_type": 0}}}))?;
    let info = &v["info"];
    if info["code"].as_i64().unwrap_or(0) != 0 { return Err(format!("qqmusic: song lookup failed (code {})", info["code"])); }
    let t = &info["data"]["track_info"];
    meta_of(t, None).map(|m| Loaded::Track(meta_track(SRC, &m))).ok_or_else(|| "qqmusic: song not found (or not available)".to_string())
}

fn album(mid: &str) -> Result<Loaded, String> {
    let v = near_api(&format!("{ALBUM_URL}?albummid={mid}&format=json"))?;
    let d = &v["data"];
    let tracks = tracks_of(d["list"].as_array().into_iter().flatten(), None);
    if tracks.is_empty() { return Err("qqmusic: the album has no tracks (not found?)".to_string()); }
    Ok(Loaded::Playlist { name: non_empty(d["name"].as_str()).unwrap_or("QQ Music album").to_string(), tracks })
}

fn playlist(id: &str) -> Result<Loaded, String> {
    let v = near_api(&format!("{PLAYLIST_URL}?type=1&json=1&utf8=1&onlysong=0&disstid={id}"))?;
    let cd = &v["cdlist"][0];
    let tracks = tracks_of(cd["songlist"].as_array().into_iter().flatten(), None);
    if tracks.is_empty() { return Err("qqmusic: the playlist is empty, private or not found".to_string()); }
    Ok(Loaded::Playlist { name: non_empty(cd["dissname"].as_str()).unwrap_or("QQ Music playlist").to_string(), tracks })
}

fn toplist(id: &str) -> Result<Loaded, String> {
    let v = near_api(&format!("{TOPLIST_URL}?type=toplist&topid={id}&format=json"))?;
    let tracks = tracks_of(v["songlist"].as_array().into_iter().flatten().map(|i| &i["data"]), None);
    if tracks.is_empty() { return Err("qqmusic: the toplist is empty (not found?)".to_string()); }
    Ok(Loaded::Playlist { name: non_empty(v["topinfo"]["ListName"].as_str()).unwrap_or("QQ Music toplist").to_string(), tracks })
}

fn singer(a: &ureq::Agent, mid: &str) -> Result<Loaded, String> {
    let v = musicu(a, json!({"req_1": {"module": "music.web_singer_info_svr", "method": "get_singer_detail_info",
                                       "param": {"sort": 5, "singermid": mid, "sin": 0, "num": 50}}}))?;
    let d = &v["req_1"]["data"];
    let tracks = tracks_of(d["songlist"].as_array().into_iter().flatten(), None);
    if tracks.is_empty() { return Err("qqmusic: no songs for this singer (not found?)".to_string()); }
    let who = non_empty(d["singer_info"]["name"].as_str()).unwrap_or("QQ Music singer");
    Ok(Loaded::Playlist { name: format!("{who} - top songs"), tracks })
}

fn search(a: &ureq::Agent, q: &str) -> Result<Loaded, String> {
    if q.is_empty() { return Ok(Loaded::Empty); }
    let q: String = q.chars().take(200).collect();
    let url = format!("{SEARCH_URL}?p=1&n=15&w={}&format=json&inCharset=utf-8&outCharset=utf-8", sc::enc(&q));
    let v = get_api(a, &url)?;
    Ok(Loaded::Search(tracks_of(v["data"]["song"]["list"].as_array().into_iter().flatten(), None)))
}

impl Plugin for QqMusic {
    fn name(&self) -> &'static str { SRC }
    fn describes(&self) -> &'static str { "metadata only (songs, albums, playlists, toplists, singers, qqsearch:), audio from SoundCloud/Audius" }
    fn source_name(&self) -> &'static str { SRC }
    fn handles(&self, id: &str) -> bool { search_query(id).is_some() || is_qq(id) }
    fn load(&self, id: &str) -> Result<Loaded, String> {
        let a = sc::new_agent(20);   // it also posts
        if let Some(q) = search_query(id) { return search(&a, q.trim()); }
        let url = if is_short(id) { resolve_short(&a, id)? } else { id.to_string() };
        let (kind, rid) = parse_ref(&url).ok_or("qqmusic: unsupported link (songs, albums, playlists, toplists and singers only)")?;
        match kind {
            "song" => song(&a, &rid),
            "album" => album(&rid),
            "playlist" => playlist(&rid),
            "toplist" => toplist(&rid),
            _ => singer(&a, &rid),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD_NO_PAD, Engine};

    fn info_of(track: &Value) -> Value {
        let raw = track["encoded"].as_str().unwrap();
        crate::codec::decode(raw).unwrap()
    }

    #[test]
    fn links_are_read() {
        let r = |u: &str| parse_ref(u).map(|(k, i)| (k.to_string(), i));
        assert_eq!(r("https://i.y.qq.com/n2/m/share/details/taoge.html?hosteuin=x&id=7256912512&ADTAG=qfshare"), Some(("playlist".into(), "7256912512".into())));
        assert_eq!(r("https://y.qq.com/n/ryqq/songDetail/004Ti8rT003TaZ"), Some(("song".into(), "004Ti8rT003TaZ".into())));
        assert_eq!(r("https://y.qq.com/n/yqq/song/004Ti8rT003TaZ.html"), Some(("song".into(), "004Ti8rT003TaZ".into())));
        assert_eq!(r("https://i.y.qq.com/v8/playsong.html?hostUin=0&songmid=002vbWwe3ZmffT&source=x"), Some(("song".into(), "002vbWwe3ZmffT".into())));
        assert_eq!(r("https://y.qq.com/n/ryqq/albumDetail/000gXCTb2AhRR1"), Some(("album".into(), "000gXCTb2AhRR1".into())));
        assert_eq!(r("https://y.qq.com/n/ryqq/playlist/1374105607"), Some(("playlist".into(), "1374105607".into())));
        assert_eq!(r("https://y.qq.com/n/ryqq/toplist/4"), Some(("toplist".into(), "4".into())));
        assert_eq!(r("https://y.qq.com/n/ryqq/singer/001BLpXF2DyJe2"), Some(("singer".into(), "001BLpXF2DyJe2".into())));
        assert_eq!(r("https://y.qq.com/n/ryqq/playlist/abc"), None, "playlist ids are numbers");
        assert_eq!(r("https://y.qq.com/n/ryqq/songDetail/bad id!"), None);
        assert_eq!(r("https://y.qq.com/portal/index.html"), None);
    }

    #[test]
    fn only_qq_hosts_are_handled() {
        let p = QqMusic;
        assert!(p.handles("https://y.qq.com/n/ryqq/songDetail/004Ti8rT003TaZ"));
        assert!(p.handles("https://i.y.qq.com/v8/playsong.html?songmid=abc"));
        assert!(p.handles("https://c6.y.qq.com/base/fcgi-bin/u?__=xyz"));
        assert!(p.handles("qqsearch:周杰伦"));
        assert!(p.handles("qqmusicsearch:jay chou"));
        assert!(!p.handles("https://y.qq.com@evil.example/n/ryqq/songDetail/abc"));
        assert!(!p.handles("https://evily.qq.com.example/x"));
        assert!(!p.handles("https://notqq.com/y.qq.com"));
        assert!(is_short("https://c6.y.qq.com/base/fcgi-bin/u?__=xyz"));
        assert!(!is_short("https://y.qq.com/n/ryqq/songDetail/abc"));
    }

    #[test]
    fn a_song_is_read_from_the_list_of_one() {
        let v = json!({"code": 0, "data": [{"mid": "002Il7Ya1tZ6UZ", "name": "Hello", "singer": [{"mid": "003CoxJh1zFPpx", "name": "Adele"}], "album": {"mid": "001NyJN30PQxbX"}, "interval": 295}]});
        let m = song_of_list(&v, "002Il7Ya1tZ6UZ").unwrap();
        assert_eq!((m.title.as_str(), m.author.as_str(), m.length_ms), ("Hello", "Adele", 295_000));
        assert!(m.artwork.unwrap().contains("001NyJN30PQxbX"));
        // another song, nothing, or no length: the gateway is asked
        assert!(song_of_list(&v, "abc").is_none());
        assert!(song_of_list(&json!({"code": 0, "data": []}), "abc").is_none());
        assert!(song_of_list(&json!({"data": [{"mid": "abc", "name": "X"}]}), "abc").is_none());
    }

    #[test]
    fn jsonp_is_unwrapped() {
        assert_eq!(strip_jsonp("{\"a\":1}"), "{\"a\":1}");
        assert_eq!(strip_jsonp("MusicJsonCallback({\"a\":1})"), "{\"a\":1}");
        assert_eq!(strip_jsonp("  cb( {\"a\":1} ) \n"), "{\"a\":1}");
        assert_eq!(strip_jsonp("plain"), "plain");
    }

    #[test]
    fn a_new_shape_song_keeps_its_qq_data() {
        let s = json!({"id": 1, "mid": "004Ti8rT003TaZ", "name": "晴天", "title": "晴天", "interval": 269,
                       "singer": [{"mid": "0025NhlN2yWrP4", "name": "周杰伦"}, {"mid": "x1", "name": "Guest"}],
                       "album": {"mid": "000MkMni19ClKG", "name": "叶惠美"}});
        let m = meta_of(&s, None).unwrap();
        assert_eq!(m.title, "晴天");
        assert_eq!(m.author, "周杰伦, Guest");
        assert_eq!(m.length_ms, 269_000);
        assert_eq!(m.uri, "https://y.qq.com/n/ryqq/songDetail/004Ti8rT003TaZ");
        assert_eq!(m.artwork.as_deref(), Some("https://y.gtimg.cn/music/photo_new/T002R300x300M000000MkMni19ClKG.jpg"));
        let t = meta_track(SRC, &m);
        assert_eq!(t["info"]["sourceName"], "qqmusic");
        let info = info_of(&t);
        let play = info["aw"]["play"].as_str().unwrap().strip_prefix(super::super::resolve::PREFIX).unwrap().to_string();
        let j: Value = serde_json::from_slice(&STANDARD_NO_PAD.decode(play).unwrap()).unwrap();
        assert_eq!(j["t"], "晴天");
        assert_eq!(j["a"], "周杰伦, Guest");
        assert_eq!(j["s"], "qqmusic");
    }

    #[test]
    fn an_old_shape_song_and_the_album_cover_fallback_work() {
        let s = json!({"songmid": "002vbWwe3ZmffT", "songname": "Song", "interval": "201", "singer": [{"name": "Singer", "mid": "s1"}], "albummid": "alb1"});
        let m = meta_of(&s, None).unwrap();
        assert_eq!(m.title, "Song");
        assert_eq!(m.length_ms, 201_000);
        assert!(m.artwork.unwrap().contains("T002R300x300M000alb1"));
        let no_album = json!({"mid": "abc", "name": "X", "singer": [{"name": "Y", "mid": "sm"}]});
        assert!(meta_of(&no_album, None).unwrap().artwork.unwrap().contains("T001R300x300M000sm"));
        assert_eq!(meta_of(&no_album, Some("https://c/x.jpg")).unwrap().artwork.as_deref(), Some("https://c/x.jpg"));
    }

    #[test]
    fn unusable_songs_are_skipped() {
        assert!(meta_of(&json!({"name": "no mid"}), None).is_none());
        assert!(meta_of(&json!({"mid": "bad mid!", "name": "x"}), None).is_none());
        assert!(meta_of(&json!({"mid": "abc", "name": " "}), None).is_none());
        let none = meta_of(&json!({"mid": "abc", "name": "x"}), None).unwrap();
        assert_eq!(none.author, "Unknown");
        assert_eq!(none.length_ms, 0);
    }

    #[test]
    fn lists_are_capped() {
        let many: Vec<Value> = (0..150).map(|i| json!({"mid": format!("m{i}"), "name": "x"})).collect();
        assert_eq!(tracks_of(many.iter(), None).len(), MAX_TRACKS);
    }

    #[test]
    fn empty_search_is_empty() {
        assert!(matches!(search(&sc::agent(), ""), Ok(Loaded::Empty)));
    }
}
