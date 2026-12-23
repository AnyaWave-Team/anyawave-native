//! The `encoded` track string: Lavalink (lavaplayer) binary format, version 3.
//!
//!   i32  size | (1 << 30)          "versioned" flag
//!   u8   version
//!   UTF title, UTF author, i64 length, UTF identifier, bool isStream,
//!   uri, artworkUrl, isrc          (each: bool, then UTF when true; uri needs version 2, the other two version 3)
//!   UTF sourceName
//!   source specific                ours: UTF with the hidden `aw` object as JSON, only for plugin tracks
//!   i64  position
//!
//! UTF is Java's `writeUTF` (u16 byte count + modified UTF-8). Strings made by earlier AnyaWave versions
//! (base64 of JSON) are still read.
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};

const VERSIONED: u32 = 1 << 30;
const VERSION: u8 = 3;

fn put_utf(out: &mut Vec<u8>, s: &str) -> Option<()> {
    let mut b = Vec::with_capacity(s.len());
    for c in s.encode_utf16() {
        match c {
            1..=0x7f => b.push(c as u8),
            0 | 0x80..=0x7ff => b.extend([0xc0 | (c >> 6) as u8, 0x80 | (c & 0x3f) as u8]),
            _ => b.extend([0xe0 | (c >> 12) as u8, 0x80 | ((c >> 6) & 0x3f) as u8, 0x80 | (c & 0x3f) as u8]),
        }
    }
    out.extend(u16::try_from(b.len()).ok()?.to_be_bytes());
    out.extend(b);
    Some(())
}

fn binary(info: &Value) -> Option<Vec<u8>> {
    let text = |k: &str| info[k].as_str().unwrap_or("");
    let mut m = vec![VERSION];
    put_utf(&mut m, text("title"))?;
    put_utf(&mut m, text("author"))?;
    m.extend(info["length"].as_u64().unwrap_or(0).to_be_bytes());
    put_utf(&mut m, text("identifier"))?;
    m.push(info["isStream"].as_bool().unwrap_or(false) as u8);
    for k in ["uri", "artworkUrl", "isrc"] {
        match info[k].as_str() {
            Some(s) => { m.push(1); put_utf(&mut m, s)?; }
            None => m.push(0),
        }
    }
    put_utf(&mut m, text("sourceName"))?;
    if info["aw"].is_object() { put_utf(&mut m, &info["aw"].to_string())?; }
    m.extend(info["position"].as_u64().unwrap_or(0).to_be_bytes());
    let mut out = (m.len() as u32 | VERSIONED).to_be_bytes().to_vec();
    out.extend(m);
    Some(out)
}

pub fn encode(info: &Value) -> String {
    // a field longer than 64 KiB does not fit the binary format: keep such a track in the JSON form
    B64.encode(binary(info).unwrap_or_else(|| info.to_string().into_bytes()))
}

struct Reader<'a>(&'a [u8]);
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.0.len() { return None; }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> { Some(self.take(1)?[0]) }
    fn u64(&mut self) -> Option<u64> { Some(u64::from_be_bytes(self.take(8)?.try_into().ok()?)) }
    fn utf(&mut self) -> Option<String> {
        let n = u16::from_be_bytes(self.take(2)?.try_into().ok()?) as usize;
        let mut b = self.take(n)?.iter().copied();
        let mut units = Vec::with_capacity(n);
        while let Some(x) = b.next() {
            let mut more = || b.next().filter(|y| y & 0xc0 == 0x80).map(|y| (y & 0x3f) as u16);
            units.push(match x {
                0x00..=0x7f => x as u16,
                0xc0..=0xdf => ((x & 0x1f) as u16) << 6 | more()?,
                0xe0..=0xef => ((x & 0x0f) as u16) << 12 | more()? << 6 | more()?,
                _ => return None,
            });
        }
        Some(String::from_utf16_lossy(&units))
    }
    fn optional(&mut self) -> Option<Value> {
        Some(if self.u8()? != 0 { Value::String(self.utf()?) } else { Value::Null })
    }
}

fn read_binary(data: &[u8]) -> Option<Value> {
    let mut r = Reader(data);
    let header = u32::from_be_bytes(r.take(4)?.try_into().ok()?);
    let mut r = Reader(r.take((header & (VERSIONED - 1)) as usize)?);
    let version = if header & VERSIONED != 0 { r.u8()? } else { 1 };
    if !(1..=VERSION).contains(&version) { return None; }
    let (title, author, length, identifier) = (r.utf()?, r.utf()?, r.u64()?, r.utf()?);
    let stream = r.u8()? != 0;
    let uri = if version >= 2 { r.optional()? } else { Value::Null };
    let artwork = if version >= 3 { r.optional()? } else { Value::Null };
    let isrc = if version >= 3 { r.optional()? } else { Value::Null };
    let source = r.utf()?;
    // whatever is left before the position belongs to the source; only our own `aw` object matters
    let extra = r.take(r.0.len().checked_sub(8)?)?;
    let position = r.u64()?;
    let mut info = json!({"identifier": identifier, "isSeekable": !stream, "author": author, "length": length,
        "isStream": stream, "position": position, "title": title, "uri": uri, "artworkUrl": artwork, "isrc": isrc,
        "sourceName": source});
    let aw = Reader(extra).utf().and_then(|s| serde_json::from_str::<Value>(&s).ok()).filter(Value::is_object);
    if let Some(aw) = aw { info["aw"] = aw; }
    Some(info)
}

/// the track info inside `encoded`, in either format. None = not a track (a playable `uri` is required)
pub fn decode(encoded: &str) -> Option<Value> {
    let data = B64.decode(encoded.as_bytes()).ok()?;
    let info = if data.first() == Some(&b'{') { serde_json::from_slice(&data).ok()? } else { read_binary(&data)? };
    Some(info).filter(|v: &Value| v.is_object() && v["uri"].is_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// the example track of https://lavalink.dev/api/rest.html (written by lavaplayer, version 2)
    const DOCS: &str = "QAAAjQIAJVJpY2sgQXN0bGV5IC0gTmV2ZXIgR29ubmEgR2l2ZSBZb3UgVXAADlJpY2tBc3RsZXlWRVZPAAAAAAADPCAAC2RRdzR3OVdnWGNRAAEAK2h0dHBzOi8vd3d3LnlvdXR1YmUuY29tL3dhdGNoP3Y9ZFF3NHc5V2dYY1EAB3lvdXR1YmUAAAAAAAAAAA==";

    fn sample() -> Value {
        json!({"identifier":"abc","isSeekable":true,"author":"ศิลปิน","length":212000u64,"isStream":false,"position":0,
               "title":"เพลง 🎵 \u{0} é","uri":"https://a.example/x.mp3","artworkUrl":"https://a.example/x.jpg","isrc":null,
               "sourceName":"http"})
    }

    #[test]
    fn reads_a_track_made_by_lavalink() {
        let t = decode(DOCS).expect("docs example");
        assert_eq!(t["title"], "Rick Astley - Never Gonna Give You Up");
        assert_eq!(t["author"], "RickAstleyVEVO");
        assert_eq!(t["length"], 212000);
        assert_eq!(t["identifier"], "dQw4w9WgXcQ");
        assert_eq!(t["uri"], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(t["sourceName"], "youtube");
        assert!(t.get("aw").is_none());
    }

    #[test]
    fn round_trip_keeps_every_field() {
        let mut t = sample();
        assert_eq!(decode(&encode(&t)).unwrap(), t);
        t["aw"] = json!({"src":"spotify","play":"aw-resolve:xyz","via":"match"});
        assert_eq!(decode(&encode(&t)).unwrap(), t);
        assert!(!B64.decode(encode(&t)).unwrap().starts_with(b"{"), "binary, not JSON");
    }

    #[test]
    fn old_json_strings_still_work() {
        assert_eq!(decode(&B64.encode(sample().to_string())).unwrap(), sample());
    }

    #[test]
    fn a_field_too_long_for_the_binary_form_is_kept_as_json() {
        let mut t = sample();
        t["title"] = json!("x".repeat(70_000));
        assert_eq!(decode(&encode(&t)).unwrap(), t);
    }

    #[test]
    fn damaged_input_is_refused_without_panicking() {
        let full = B64.decode(encode(&sample())).unwrap();
        for n in 0..full.len() { assert!(decode(&B64.encode(&full[..n])).is_none(), "cut at {n}"); }
        for i in 0..full.len() {
            let mut bad = full.clone();
            bad[i] ^= 0xff;
            let _ = decode(&B64.encode(&bad)); // any answer, but no panic
        }
        assert!(decode("!!!").is_none());
        assert!(decode(&B64.encode("5")).is_none());
    }
}
