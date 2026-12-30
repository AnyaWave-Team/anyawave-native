//! Several Opus packets of 20 ms in one datagram (AW_PACKET_MS=40 or 60). Nothing is decoded or encoded: an Opus packet may
//! hold more than one frame (RFC 6716, 3.2.5), so the frames are only put next to each other. The listener hears the
//! very same audio. It saves sending: with 60 ms the system has to send a third of the datagrams.
use aw_engine::producer::Packet;

/// largest joined packet: with all headers it has to fit into one datagram on the internet
const MOST: usize = 1200;
/// header of a joined packet: 2 bytes, and up to 2 for the length of each frame but the last
fn head(frames: usize) -> usize { 2 + 2 * (frames - 1) }

fn body(p: &Packet) -> &[u8] { &p.data[..p.len as usize] }

/// May `next` go into the same packet as `first`, which is `have` bytes with what was joined already?
pub fn fits(first: &Packet, have: usize, frames: usize, next: &Packet) -> bool {
    let (a, b) = (body(first), body(next));
    let one_frame = |p: &[u8]| p.first().is_some_and(|toc| toc & 3 == 0);
    // same kind of frame (mode, bandwidth, length, channels), one in each packet
    one_frame(a) && b.first() == a.first() && next.epoch == first.epoch && next.samples == first.samples
        && have + b.len() + head(frames + 1) <= MOST
}

/// `packets` (two or three that fit) as one
pub fn join(packets: &[&Packet], out: &mut Vec<u8>) {
    out.clear();
    // "code 3": a number of frames of different lengths
    out.push(body(packets[0])[0] | 3);
    out.push(0x80 | packets.len() as u8);
    for p in &packets[..packets.len() - 1] {
        let n = p.len as usize - 1;
        if n < 252 { out.push(n as u8); } else {
            let a = 252 + (n & 3);
            out.push(a as u8);
            out.push(((n - a) / 4) as u8);
        }
    }
    for p in packets { out.extend_from_slice(&body(p)[1..]); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audiopus_sys as opus;

    fn packet(data: &[u8], samples: u16) -> Packet { Packet { epoch: 0, len: data.len() as u16, passthrough: true, mixed: false, track: 0, samples, pos_ms: 0, data: data.into() } }

    #[test]
    fn joined_packets_decode_to_the_same_audio() {
        for (kbps, stereo) in [(48, true), (128, true), (160, true), (32, false)] {
            let ch = if stereo { 2 } else { 1 };
            let mut e = 0;
            // SAFETY: plain libopus calls with buffers of the right size
            let (enc, one, many) = unsafe { (opus::opus_encoder_create(48000, ch, 2049, &mut e), opus::opus_decoder_create(48000, 2, &mut e), opus::opus_decoder_create(48000, 2, &mut e)) };
            unsafe { opus::opus_encoder_ctl(enc, 4002, kbps * 1000); }
            let (mut packets, mut buf, mut seed) = (Vec::new(), [0u8; 1275], 1u32);
            for f in 0..150 {
                // tones that change, and noise now and then: frames of very different lengths
                let pcm: Vec<f32> = (0..960 * ch as usize).map(|i| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    let t = (f * 960 + i / ch as usize) as f32 / 48000.0;
                    (t * (300.0 + 40.0 * (f / 10) as f32) * std::f32::consts::TAU).sin() * 0.3 + if f % 9 > 6 { (seed >> 16) as f32 / 65536.0 * 0.5 - 0.25 } else { 0.0 }
                }).collect();
                let n = unsafe { opus::opus_encode_float(enc, pcm.as_ptr(), 960, buf.as_mut_ptr(), 1275) };
                packets.push(packet(&buf[..n as usize], 960));
            }
            let decode = |d: *mut opus::OpusDecoder, p: &[u8], want: i32| {
                let mut out = vec![0f32; 5760 * 2];
                let n = unsafe { opus::opus_decode_float(d, p.as_ptr(), p.len() as i32, out.as_mut_ptr(), 5760, 0) };
                assert_eq!(n, want, "{kbps} kbit/s");
                out.truncate(n as usize * 2);
                out
            };
            let (mut i, mut joined, mut out) = (0, 0, Vec::new());
            while i < packets.len() {
                let mut k = 1;
                let mut have = packets[i].len as usize;
                while k < 3 && i + k < packets.len() && fits(&packets[i], have, k, &packets[i + k]) { have += packets[i + k].len as usize; k += 1; }
                let group: Vec<&Packet> = packets[i..i + k].iter().collect();
                let single: Vec<f32> = group.iter().flat_map(|p| decode(one, body(p), 960)).collect();
                if k > 1 { join(&group, &mut out); joined += k; assert!(out.len() <= MOST); } else { out = body(group[0]).to_vec(); }
                assert_eq!(decode(many, &out, 960 * k as i32), single, "{kbps} kbit/s, packet {i}");
                i += k;
            }
            assert!(joined >= 60, "{kbps} kbit/s: only {joined} of 150 were joined");
            unsafe { opus::opus_encoder_destroy(enc); opus::opus_decoder_destroy(one); opus::opus_decoder_destroy(many); }
        }
    }

    #[test]
    fn only_packets_of_one_kind_are_joined() {
        let p = |toc: u8, n: usize| packet(&vec![toc; n], 960);
        assert!(fits(&p(0xFC, 300), 300, 1, &p(0xFC, 300)));
        assert!(!fits(&p(0xFC, 300), 300, 1, &p(0xF8, 300)), "mono after stereo");
        assert!(!fits(&p(0xFD, 300), 300, 1, &p(0xFD, 300)), "they hold two frames each already");
        assert!(!fits(&p(0xFC, 700), 700, 1, &p(0xFC, 700)), "too large for one datagram");
        assert!(!fits(&p(0xFC, 300), 300, 1, &packet(&[0xFC; 300], 480)));
        assert!(!fits(&packet(&[], 960), 0, 1, &packet(&[], 960)));
        let mut later = p(0xFC, 300);
        later.epoch = 1;
        assert!(!fits(&p(0xFC, 300), 300, 1, &later), "after a seek");
    }
}
