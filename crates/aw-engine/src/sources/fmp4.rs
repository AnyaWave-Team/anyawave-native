//! fMP4 (CMAF) AAC-LC -> ADTS. SoundCloud's `hls audio/mp4` streams are fragmented MP4: one init segment
//! (`#EXT-X-MAP`) plus `moof`+`mdat` fragments. symphonia 0.5 cannot demux fragmented MP4, but it reads ADTS,
//! so each AAC frame is cut out of the fragments and given a 7-byte ADTS header.
//! No dependencies, no panics: every read is bounds-checked and errors are returned as text.

struct B {
    typ: [u8; 4],
    /// first byte after the box header
    cs: usize,
    /// one past the last byte of the box
    ce: usize,
    /// first byte of the box (its header)
    start: usize,
}

/// direct child boxes of `b[s..e]`; stops at the first box that does not fit
fn boxes(b: &[u8], s: usize, e: usize) -> Vec<B> { boxes_of(b, s, e, false) }

/// `cut`: of the last one there may be only the start.
fn boxes_of(b: &[u8], s: usize, e: usize, cut: bool) -> Vec<B> {
    let mut out = Vec::new();
    let e = e.min(b.len());
    let mut p = s;
    while p.checked_add(8).map(|x| x <= e).unwrap_or(false) {
        let size32 = u32::from_be_bytes([b[p], b[p + 1], b[p + 2], b[p + 3]]) as usize;
        let typ = [b[p + 4], b[p + 5], b[p + 6], b[p + 7]];
        let (size, hdr) = if size32 == 1 {
            if p + 16 > e { break; }
            let mut a = [0u8; 8];
            a.copy_from_slice(&b[p + 8..p + 16]);
            (u64::from_be_bytes(a) as usize, 16usize)
        } else if size32 == 0 {
            (e - p, 8usize)
        } else {
            (size32, 8usize)
        };
        let end = match p.checked_add(size) { Some(x) if size >= hdr && (cut || x <= e) => x.min(e), _ => break };
        out.push(B { typ, cs: p + hdr, ce: end, start: p });
        p = end;
    }
    out
}

/// content range of the first box found by following `path` (backtracks when a branch has no match)
fn find(b: &[u8], path: &[&[u8; 4]], s: usize, e: usize) -> Option<(usize, usize)> {
    let (first, rest) = path.split_first()?;
    for bx in boxes(b, s, e) {
        if bx.typ == **first {
            if rest.is_empty() { return Some((bx.cs, bx.ce)); }
            if let Some(r) = find(b, rest, bx.cs, bx.ce) { return Some(r); }
        }
    }
    None
}

fn rd32(b: &[u8], p: usize) -> Result<u32, String> {
    match p.checked_add(4).and_then(|e| b.get(p..e)) {
        Some(x) => Ok(u32::from_be_bytes([x[0], x[1], x[2], x[3]])),
        None => Err("fmp4: truncated box".to_string()),
    }
}

/// MPEG-4 descriptor header: (tag, start of content, content length)
fn desc(d: &[u8], p: usize) -> Option<(u8, usize, usize)> {
    let tag = *d.get(p)?;
    let mut q = p + 1;
    let mut len = 0usize;
    for _ in 0..4 {
        let x = *d.get(q)?;
        q += 1;
        len = (len << 7) | (x & 0x7f) as usize;
        if x & 0x80 == 0 { break; }
    }
    Some((tag, q, len))
}

/// the 2-byte AudioSpecificConfig out of an `esds` payload (after version/flags)
fn asc_from_esds(d: &[u8]) -> Result<[u8; 2], String> {
    let bad = || "fmp4: unreadable esds".to_string();
    let (tag, mut p, _) = desc(d, 0).ok_or_else(bad)?;
    if tag != 3 { return Err(bad()); }
    p += 2; // ES_ID
    let fl = *d.get(p).ok_or_else(bad)?;
    p += 1;
    if fl & 0x80 != 0 { p += 2; }
    if fl & 0x40 != 0 { p += 1 + *d.get(p).ok_or_else(bad)? as usize; }
    if fl & 0x20 != 0 { p += 2; }
    let (tag, p, _) = desc(d, p).ok_or_else(bad)?;
    if tag != 4 { return Err(bad()); }
    let (tag, p, len) = desc(d, p + 13).ok_or_else(bad)?; // objectType, streamType, bufferSize, max/avg bitrate
    if tag != 5 || len < 2 { return Err(bad()); }
    let a = p.checked_add(2).and_then(|e| d.get(p..e)).ok_or_else(bad)?;
    Ok([a[0], a[1]])
}

/// AudioSpecificConfig from the init segment (`#EXT-X-MAP`). Only plain AAC-LC-style configs are accepted.
pub fn asc_from_init(b: &[u8]) -> Result<[u8; 2], String> {
    let (cs, ce) = find(b, &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd"], 0, b.len())
        .ok_or_else(|| "fmp4: no sample description in the init segment".to_string())?;
    // stsd = version/flags (4) + entry count (4), then the sample entries
    for e in boxes(b, cs.saturating_add(8), ce) {
        if e.typ != *b"mp4a" { continue; }
        // AudioSampleEntry fields before the child boxes: 28 bytes
        for c in boxes(b, e.cs.saturating_add(28), e.ce) {
            if c.typ == *b"esds" {
                let payload = b.get(c.cs.saturating_add(4)..c.ce).ok_or_else(|| "fmp4: unreadable esds".to_string())?;
                let asc = asc_from_esds(payload)?;
                let aot = asc[0] >> 3;
                let fi = ((asc[0] & 7) << 1) | (asc[1] >> 7);
                let ch = (asc[1] >> 3) & 15;
                if !(1..=4).contains(&aot) { return Err(format!("fmp4: unsupported AAC object type {aot} (only AAC-LC)")); }
                if fi >= 13 { return Err("fmp4: unsupported AAC sample rate".to_string()); }
                if ch == 0 || ch > 7 { return Err("fmp4: unsupported AAC channel layout".to_string()); }
                return Ok(asc);
            }
        }
    }
    Err("fmp4: no AAC track (mp4a/esds) in the init segment".to_string())
}

fn adts_header(asc: [u8; 2], payload: usize) -> Result<[u8; 7], String> {
    let len = payload + 7;
    if len >= 8192 { return Err("fmp4: AAC frame too large for ADTS".to_string()); }
    let aot = asc[0] >> 3;
    let fi = ((asc[0] & 7) << 1) | (asc[1] >> 7);
    let ch = (asc[1] >> 3) & 15;
    Ok([
        0xFF,
        0xF1,
        (aot.saturating_sub(1) << 6) | (fi << 2) | (ch >> 2),
        ((ch & 3) << 6) | (((len >> 11) as u8) & 0x03),
        ((len >> 3) & 0xFF) as u8,
        (((len & 7) as u8) << 5) | 0x1F,
        0xFC,
    ])
}

/// All AAC frames of one `moof`+`mdat` fragment segment, each with an ADTS header. Not `whole`: only the start of it was
/// fetched, those that are in there.
pub fn segment_to_adts(seg: &[u8], asc: [u8; 2], whole: bool) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::with_capacity(seg.len() + seg.len() / 20);
    let top = boxes_of(seg, 0, seg.len(), !whole);
    for (i, mf) in top.iter().enumerate() {
        if mf.typ != *b"moof" { continue; }
        let mdat = top[i + 1..].iter().find(|x| x.typ == *b"mdat")
            .ok_or_else(|| "fmp4: fragment without mdat".to_string())?;
        for traf in boxes(seg, mf.cs, mf.ce).into_iter().filter(|x| x.typ == *b"traf") {
            let mut def_size = 0usize;
            let mut next_pos = mdat.cs;
            for bx in boxes(seg, traf.cs, traf.ce) {
                if bx.typ == *b"tfhd" {
                    let fl = rd32(seg, bx.cs)? & 0x00FF_FFFF;
                    let mut q = bx.cs + 8; // version/flags + track_id
                    if fl & 0x01 != 0 { q += 8; }
                    if fl & 0x02 != 0 { q += 4; }
                    if fl & 0x08 != 0 { q += 4; }
                    if fl & 0x10 != 0 { def_size = rd32(seg, q)? as usize; }
                } else if bx.typ == *b"trun" {
                    let fl = rd32(seg, bx.cs)? & 0x00FF_FFFF;
                    let count = rd32(seg, bx.cs + 4)? as usize;
                    let mut q = bx.cs + 8;
                    let mut pos = next_pos;
                    if fl & 0x01 != 0 {
                        let off = rd32(seg, q)? as i32;
                        q += 4;
                        let p0 = mf.start as i64 + off as i64; // default-base-is-moof
                        if p0 >= 0 && (p0 as usize) <= seg.len() { pos = p0 as usize; } else { pos = mdat.cs; }
                    }
                    if fl & 0x04 != 0 { q += 4; }
                    if count > 1_000_000 { return Err("fmp4: implausible sample count".to_string()); }
                    for _ in 0..count {
                        if fl & 0x100 != 0 { q += 4; }
                        let sz = if fl & 0x200 != 0 { let v = rd32(seg, q)? as usize; q += 4; v } else { def_size };
                        if fl & 0x400 != 0 { q += 4; }
                        if fl & 0x800 != 0 { q += 4; }
                        if sz == 0 { continue; }
                        let end = pos.checked_add(sz).ok_or_else(|| "fmp4: bad sample size".to_string())?;
                        let data = match seg.get(pos..end) {
                            Some(d) => d,
                            None if !whole => return Ok(out),
                            None => return Err("fmp4: sample outside the segment".to_string()),
                        };
                        out.extend_from_slice(&adts_header(asc, sz)?);
                        out.extend_from_slice(data);
                        pos = end;
                    }
                    next_pos = pos;
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(typ: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        v.extend_from_slice(typ);
        v.extend_from_slice(payload);
        v
    }

    fn init_segment() -> Vec<u8> {
        let mut esds = vec![0, 0, 0, 0, 3, 0x16, 0, 1, 0, 4, 0x11, 0x40, 0x15];
        esds.extend_from_slice(&[0u8; 11]);
        esds.extend_from_slice(&[5, 2, 0x12, 0x10]); // AAC-LC, 44.1 kHz, stereo
        let mut mp4a = vec![0u8; 28];
        mp4a.extend_from_slice(&bx(b"esds", &esds));
        let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
        stsd.extend_from_slice(&bx(b"mp4a", &mp4a));
        let stbl = bx(b"stbl", &bx(b"stsd", &stsd));
        bx(b"moov", &bx(b"trak", &bx(b"mdia", &bx(b"minf", &stbl))))
    }

    fn fragment(sizes: &[u32], data: &[u8]) -> Vec<u8> {
        let build = |off: i32| {
            let mut trun = vec![0, 0, 2, 1];
            trun.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
            trun.extend_from_slice(&off.to_be_bytes());
            for s in sizes { trun.extend_from_slice(&s.to_be_bytes()); }
            let tfhd = bx(b"tfhd", &[0, 2, 0, 0, 0, 0, 0, 1]);
            let mut traf = tfhd;
            traf.extend_from_slice(&bx(b"trun", &trun));
            bx(b"moof", &bx(b"traf", &traf))
        };
        let moof_len = build(0).len();
        let mut seg = build((moof_len + 8) as i32);
        seg.extend_from_slice(&bx(b"mdat", data));
        seg
    }

    #[test]
    fn reads_asc_from_init() {
        assert_eq!(asc_from_init(&init_segment()).unwrap(), [0x12, 0x10]);
    }

    #[test]
    fn the_start_of_a_segment_gives_the_frames_that_are_in_it() {
        let (seg, asc) = (fragment(&[3, 2, 4], &[1, 2, 3, 4, 5, 6, 7, 8, 9]), [0x12, 0x10]);
        let all = segment_to_adts(&seg, asc, true).unwrap();
        assert_eq!(segment_to_adts(&seg, asc, false).unwrap(), all, "nothing is missing");
        let start = &seg[..seg.len() - 1];
        assert_eq!(segment_to_adts(start, asc, false).unwrap(), all[..all.len() - 7 - 4], "all but the last frame");
        assert!(segment_to_adts(start, asc, true).is_err(), "a player must not lose the rest without a word");
    }

    #[test]
    fn fragment_becomes_adts_frames() {
        let asc = asc_from_init(&init_segment()).unwrap();
        let out = segment_to_adts(&fragment(&[3, 2], &[1, 2, 3, 4, 5]), asc, true).unwrap();
        assert_eq!(out.len(), (7 + 3) + (7 + 2));
        assert_eq!(&out[0..2], &[0xFF, 0xF1]);
        assert_eq!(&out[7..10], &[1, 2, 3]);
        assert_eq!(&out[17..19], &[4, 5]);
        // frame length field of the first header = 10
        let len = (((out[3] & 3) as usize) << 11) | ((out[4] as usize) << 3) | ((out[5] >> 5) as usize);
        assert_eq!(len, 10);
    }

    #[test]
    fn garbage_gives_an_error_not_a_panic() {
        assert!(asc_from_init(&[1, 2, 3]).is_err());
        assert!(segment_to_adts(&[0, 0, 0, 12, b'm', b'o', b'o', b'f'], [0x12, 0x10], true).is_ok());
    }
}
