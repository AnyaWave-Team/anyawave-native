//! Shared helpers for the frame-mode tests: make a test WAV, run the real producer on it, collect the packets.
#![allow(dead_code)]
use aw_engine::dsp::FilterChain;
use aw_engine::producer::{packet_ring, run, Control, Input, Packet};
use std::sync::{atomic::Ordering::Relaxed, Arc, Mutex};
use std::time::Duration;

/// 16-bit stereo PCM WAV with a sine tone (left = right)
pub fn write_sine_wav(path: &std::path::Path, rate: u32, secs: f32, freq: f32, amp: f32) {
    let n = (rate as f32 * secs) as usize;
    let mut pcm: Vec<u8> = Vec::with_capacity(n * 4);
    for i in 0..n {
        let v = (amp * (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin() * 32767.0) as i16;
        pcm.extend_from_slice(&v.to_le_bytes());
        pcm.extend_from_slice(&v.to_le_bytes());
    }
    let mut w: Vec<u8> = Vec::new();
    w.extend_from_slice(b"RIFF");
    w.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    w.extend_from_slice(b"WAVEfmt ");
    w.extend_from_slice(&16u32.to_le_bytes());
    w.extend_from_slice(&1u16.to_le_bytes());
    w.extend_from_slice(&2u16.to_le_bytes());
    w.extend_from_slice(&rate.to_le_bytes());
    w.extend_from_slice(&(rate * 4).to_le_bytes());
    w.extend_from_slice(&4u16.to_le_bytes());
    w.extend_from_slice(&16u16.to_le_bytes());
    w.extend_from_slice(b"data");
    w.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    w.extend_from_slice(&pcm);
    std::fs::write(path, w).unwrap();
}

/// run the real producer (decode -> resample -> filters -> Opus) on `input` and return every packet it made
pub fn produce(input: Input) -> Vec<Packet> {
    let chain = Arc::new(Mutex::new(FilterChain::new(48000)));
    let (tx, mut rx) = packet_ring();
    let ctl = Control::new();
    let c2 = ctl.clone();
    let h = std::thread::spawn(move || run(input, chain, tx, c2, 0, false));
    let mut out = Vec::new();
    loop {
        match rx.pop() {
            Ok(p) => out.push(p),
            Err(_) => { if h.is_finished() && rx.is_empty() { break; } std::thread::sleep(Duration::from_millis(1)); }
        }
    }
    h.join().unwrap().expect("producer failed");
    assert!(ctl.finished.load(Relaxed));
    out
}

pub fn nb_samples(p: &Packet) -> i32 {
    unsafe { audiopus_sys::opus_packet_get_nb_samples(p.data.as_ptr(), p.len as i32, 48000) }
}

/// decode all packets with libopus -> interleaved stereo f32
pub fn decode_all(pk: &[Packet]) -> Vec<f32> {
    unsafe {
        let mut err = 0i32;
        let dec = audiopus_sys::opus_decoder_create(48000, 2, &mut err);
        assert!(!dec.is_null() && err == 0);
        let mut out = Vec::new();
        let mut buf = vec![0f32; 5760 * 2];
        for p in pk {
            let n = audiopus_sys::opus_decode_float(dec, p.data.as_ptr(), p.len as i32, buf.as_mut_ptr(), 5760, 0);
            assert!(n > 0, "libopus could not decode a packet: {n}");
            out.extend_from_slice(&buf[..n as usize * 2]);
        }
        audiopus_sys::opus_decoder_destroy(dec);
        out
    }
}

pub fn rms(x: &[f32]) -> f64 { (x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / x.len().max(1) as f64).sqrt() }

/// zero crossings of the left channel
pub fn crossings(stereo: &[f32]) -> usize {
    let l: Vec<f32> = stereo.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
    l.windows(2).filter(|w| (w[0] < 0.0) != (w[1] < 0.0)).count()
}
