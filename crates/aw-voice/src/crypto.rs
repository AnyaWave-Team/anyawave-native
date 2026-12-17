//! Transport encryption, "rtpsize" modes: AAD = RTP header, 4-byte LE?? counter appended.
//! Modes: aead_aes256_gcm_rtpsize (preferred, AES-NI) / aead_xchacha20_poly1305_rtpsize.
//! Packet = header(12) | ciphertext | tag(16) | counter(4)
use aes_gcm::{aead::{AeadInPlace, KeyInit}, Aes256Gcm, Nonce};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

pub enum Cipher { Aes(Aes256Gcm), XChaCha(XChaCha20Poly1305) }

pub struct Transport { cipher: Cipher, counter: u32 }

impl Transport {
    pub fn new(mode: &str, key: &[u8; 32]) -> Option<Self> {
        let cipher = match mode {
            "aead_aes256_gcm_rtpsize" => Cipher::Aes(Aes256Gcm::new(key.into())),
            "aead_xchacha20_poly1305_rtpsize" => Cipher::XChaCha(XChaCha20Poly1305::new(key.into())),
            _ => return None,
        };
        Some(Self { cipher, counter: 0 })
    }
    /// out must be empty; writes full datagram. Zero allocations if `out` has capacity.
    /// (The payload is encrypted in place inside `out`; the old version copied it into two temporary Vecs per packet,
    /// which matters twice as much in 10 ms mode where 100 packets per second are sealed per player.)
    pub fn seal(&mut self, header: &[u8; 12], payload: &[u8], out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(header);
        let start = out.len();
        out.extend_from_slice(payload);
        let ctr = self.counter.to_be_bytes(); // VERIFY endianness vs current Discord docs
        self.counter = self.counter.wrapping_add(1);
        match &self.cipher {
            Cipher::Aes(c) => {
                let mut n = [0u8; 12]; n[..4].copy_from_slice(&ctr);
                let tag = c.encrypt_in_place_detached(Nonce::from_slice(&n), header, &mut out[start..]).unwrap();
                out.extend_from_slice(&tag);
            }
            Cipher::XChaCha(c) => {
                let mut n = [0u8; 24]; n[..4].copy_from_slice(&ctr);
                let tag = c.encrypt_in_place_detached(XNonce::from_slice(&n), header, &mut out[start..]).unwrap();
                out.extend_from_slice(&tag);
            }
        }
        out.extend_from_slice(&ctr);
    }
}

impl Transport {
    /// Receiver side (used by the antutu benchmark to prove every datagram is a valid, authentic packet).
    /// `datagram` = header(12) | ciphertext | tag(16) | counter(4). On success `out` holds the plain payload.
    pub fn open(&self, datagram: &[u8], out: &mut Vec<u8>) -> bool {
        if datagram.len() < 12 + 16 + 4 { return false; }
        let header = &datagram[..12];
        let ctr: [u8; 4] = match datagram[datagram.len() - 4..].try_into() { Ok(c) => c, Err(_) => return false };
        let tag = &datagram[datagram.len() - 20..datagram.len() - 4];
        out.clear();
        out.extend_from_slice(&datagram[12..datagram.len() - 20]);
        match &self.cipher {
            Cipher::Aes(c) => {
                let mut n = [0u8; 12]; n[..4].copy_from_slice(&ctr);
                c.decrypt_in_place_detached(Nonce::from_slice(&n), header, out, tag.into()).is_ok()
            }
            Cipher::XChaCha(c) => {
                let mut n = [0u8; 24]; n[..4].copy_from_slice(&ctr);
                c.decrypt_in_place_detached(XNonce::from_slice(&n), header, out, tag.into()).is_ok()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// the previous implementation, kept only to prove the in-place version produces the same bytes
    fn seal_reference(t: &mut Transport, header: &[u8; 12], payload: &[u8], out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(header);
        let start = out.len();
        out.extend_from_slice(payload);
        let ctr = t.counter.to_be_bytes();
        t.counter = t.counter.wrapping_add(1);
        let mut buf = out.split_off(start);
        let tag = match &t.cipher {
            Cipher::Aes(c) => { let mut n = [0u8; 12]; n[..4].copy_from_slice(&ctr);
                c.encrypt_in_place_detached(Nonce::from_slice(&n), header, &mut buf).unwrap().to_vec() }
            Cipher::XChaCha(c) => { let mut n = [0u8; 24]; n[..4].copy_from_slice(&ctr);
                c.encrypt_in_place_detached(XNonce::from_slice(&n), header, &mut buf).unwrap().to_vec() }
        };
        out.extend_from_slice(&buf);
        out.extend_from_slice(&tag);
        out.extend_from_slice(&ctr);
    }

    #[test]
    fn in_place_seal_matches_the_old_one_and_decrypts() {
        let key = [0x42u8; 32];
        for mode in ["aead_aes256_gcm_rtpsize", "aead_xchacha20_poly1305_rtpsize"] {
            let mut a = Transport::new(mode, &key).unwrap();
            let mut b = Transport::new(mode, &key).unwrap();
            let (mut oa, mut ob) = (Vec::with_capacity(1500), Vec::with_capacity(1500));
            for (i, len) in [3usize, 40, 160, 400, 1275, 0].into_iter().enumerate() {
                let payload: Vec<u8> = (0..len).map(|x| (x * 7 + i) as u8).collect();
                let mut header = [0u8; 12];
                header[0] = 0x80; header[1] = 0x78; header[3] = i as u8;
                a.seal(&header, &payload, &mut oa);
                seal_reference(&mut b, &header, &payload, &mut ob);
                assert_eq!(oa, ob, "{mode} len {len}");
                assert_eq!(oa.len(), 12 + len + 16 + 4);

                // a receiver can open it again with the counter at the end
                let ctr: [u8; 4] = oa[oa.len() - 4..].try_into().unwrap();
                let mut body = oa[12..oa.len() - 4 - 16].to_vec();
                let tag = &oa[oa.len() - 4 - 16..oa.len() - 4];
                match &a.cipher {
                    Cipher::Aes(c) => { let mut n = [0u8; 12]; n[..4].copy_from_slice(&ctr);
                        c.decrypt_in_place_detached(Nonce::from_slice(&n), &header, &mut body, tag.into()).unwrap(); }
                    Cipher::XChaCha(c) => { let mut n = [0u8; 24]; n[..4].copy_from_slice(&ctr);
                        c.decrypt_in_place_detached(XNonce::from_slice(&n), &header, &mut body, tag.into()).unwrap(); }
                }
                assert_eq!(body, payload);
            }
        }
    }

    #[test]
    fn open_accepts_sealed_packets_and_rejects_tampering() {
        let key = [0x11u8; 32];
        for mode in ["aead_aes256_gcm_rtpsize", "aead_xchacha20_poly1305_rtpsize"] {
            let mut tx = Transport::new(mode, &key).unwrap();
            let rx = Transport::new(mode, &key).unwrap();
            let mut dg = Vec::new();
            let header = [0x80u8, 0x78, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3];
            let payload: Vec<u8> = (0..120u8).collect();
            tx.seal(&header, &payload, &mut dg);
            let mut plain = Vec::new();
            assert!(rx.open(&dg, &mut plain), "{mode}");
            assert_eq!(plain, payload);
            let mut bad = dg.clone();
            bad[20] ^= 1;
            assert!(!rx.open(&bad, &mut plain), "{mode}: tampered payload must fail");
            let mut bad_hdr = dg.clone();
            bad_hdr[3] ^= 1;
            assert!(!rx.open(&bad_hdr, &mut plain), "{mode}: tampered header must fail");
            assert!(!rx.open(&dg[..20], &mut plain));
        }
    }
}
