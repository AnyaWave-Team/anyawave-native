pub const PT_OPUS: u8 = 0x78;
pub const SAMPLES_PER_FRAME: u32 = 960; // 20 ms @ 48 kHz

pub struct Rtp { pub seq: u16, pub ts: u32, pub ssrc: u32 }
impl Rtp {
    /// header for one packet that holds `samples` samples per channel (960 = 20 ms, 480 = 10 ms, 240 = 5 ms);
    /// the RTP timestamp moves on by exactly that many samples
    pub fn header_n(&mut self, samples: u32) -> [u8; 12] {
        let mut h = [0u8; 12];
        h[0] = 0x80; h[1] = PT_OPUS;
        h[2..4].copy_from_slice(&self.seq.to_be_bytes());
        h[4..8].copy_from_slice(&self.ts.to_be_bytes());
        h[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        self.seq = self.seq.wrapping_add(1);
        self.ts = self.ts.wrapping_add(samples);
        h
    }
    /// header for a normal 20 ms packet
    pub fn header(&mut self) -> [u8; 12] { self.header_n(SAMPLES_PER_FRAME) }
    /// underrun: time keeps moving so Discord's jitter buffer does not glitch on resume
    pub fn skip_n(&mut self, samples: u32) { self.ts = self.ts.wrapping_add(samples); self.seq = self.seq.wrapping_add(1); }
    pub fn skip(&mut self) { self.skip_n(SAMPLES_PER_FRAME) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_follows_the_packet_length() {
        let mut r = Rtp { seq: 65534, ts: u32::MAX - 100, ssrc: 0xAABBCCDD };
        let a = r.header_n(480);
        let b = r.header_n(960);
        let c = r.header();
        let ts = |h: &[u8; 12]| u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        let seq = |h: &[u8; 12]| u16::from_be_bytes([h[2], h[3]]);
        assert_eq!(ts(&b).wrapping_sub(ts(&a)), 480);
        assert_eq!(ts(&c).wrapping_sub(ts(&b)), 960);
        assert_eq!((seq(&a), seq(&b), seq(&c)), (65534, 65535, 0)); // wraps cleanly
        assert_eq!((a[0], a[1]), (0x80, 0x78));
        assert_eq!(&a[8..12], &0xAABBCCDDu32.to_be_bytes());
    }

    #[test]
    fn skip_moves_time_and_sequence() {
        let mut r = Rtp { seq: 1, ts: 1000, ssrc: 1 };
        r.skip_n(480);
        assert_eq!((r.seq, r.ts), (2, 1480));
        r.skip();
        assert_eq!((r.seq, r.ts), (3, 2440));
    }
}
