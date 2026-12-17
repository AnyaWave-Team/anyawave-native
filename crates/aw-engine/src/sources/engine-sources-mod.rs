//! Audio sources: plain HTTP(S) (seekable via Range requests), live radio streams (`<url>#aw-live`: endless, reconnects,
//! also reads SHOUTcast 1 "ICY 200 OK" answers) and SoundCloud (search / resolve / stream).
//! Plugins can register ONE URL resolver (see `set_url_resolver`): it may rewrite a special URL into a playable one
//! right before it is opened (used to match Spotify / YouTube / Apple Music metadata to a SoundCloud track).
pub mod fmp4;
pub mod hls;
pub mod http;
pub mod soundcloud;

use soundcloud::Stream;
use std::sync::OnceLock;
use symphonia::core::io::{MediaSource, ReadOnlySource};

/// `Some(Ok(url))` = open this URL instead, `Some(Err(e))` = fail with `e`, `None` = not mine, open `u` as is
pub type UrlResolver = fn(&str) -> Option<Result<String, String>>;
static RESOLVER: OnceLock<UrlResolver> = OnceLock::new();

pub fn set_url_resolver(f: UrlResolver) {
    let _ = RESOLVER.set(f);
}

/// A resolver (plugin) marks a radio station's stream address with this suffix: the engine then opens it as a live
/// stream. The suffix is a URL fragment, so it is never sent to the server.
pub const LIVE_MARK: &str = "#aw-live";

fn ext_of_url(u: &str) -> Option<String> {
    let path = u.split('?').next().unwrap_or(u);
    std::path::Path::new(path).extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase())
}

/// Open anything the player may be asked to play. Returns the byte source and a format hint (file extension).
/// Blocking: runs on the producer thread.
pub fn open_url(u: &str) -> Result<(Box<dyn MediaSource>, Option<String>), String> {
    let resolved: String;
    let u = match RESOLVER.get().and_then(|f| f(u)) {
        Some(Ok(r)) => { resolved = r; resolved.as_str() }
        Some(Err(e)) => return Err(e),
        None => u,
    };
    if let Some(base) = u.strip_suffix(LIVE_MARK) {
        return Ok((Box::new(http::LiveSource::open(base)?), ext_of_url(base)));
    }
    let agent = soundcloud::agent();
    if soundcloud::is_soundcloud(u) {
        match soundcloud::stream_for_permalink(&agent, u)? {
            Stream::Progressive(url) => Ok((Box::new(http::HttpSource::open(agent, &url)?), Some("mp3".into()))),
            // ext is "mp3" for MP3-over-HLS and "aac" for AAC-over-HLS (hls.rs turns the fMP4 fragments into ADTS)
            Stream::Hls { url, ext } => Ok((Box::new(ReadOnlySource::new(hls::HlsReader::open(agent, &url)?)), Some(ext.into()))),
        }
    } else {
        Ok((Box::new(http::HttpSource::open(agent, u)?), ext_of_url(u)))
    }
}
