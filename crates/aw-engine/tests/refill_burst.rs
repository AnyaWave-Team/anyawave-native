//! Refilling the buffer in bursts changes only WHEN packets are produced, never WHAT is in them.
use aw_engine::{dsp::FilterChain, producer::*};
use std::sync::{atomic::Ordering::Relaxed, Arc, Mutex};
use std::time::Duration;

fn wav(path: &std::path::Path, secs: u32) {
    let n = 44100 * secs;
    let mut w = Vec::new();
    w.extend(b"RIFF"); w.extend((36 + n * 4).to_le_bytes()); w.extend(b"WAVEfmt "); w.extend(16u32.to_le_bytes());
    w.extend(1u16.to_le_bytes()); w.extend(2u16.to_le_bytes()); w.extend(44100u32.to_le_bytes());
    w.extend((44100u32 * 4).to_le_bytes()); w.extend(4u16.to_le_bytes()); w.extend(16u16.to_le_bytes());
    w.extend(b"data"); w.extend((n * 4).to_le_bytes());
    for i in 0..n { let s = (((i as f32) * 0.05).sin() * 9000.0 + ((i * 7 % 91) as f32 - 45.0) * 20.0) as i16; w.extend(s.to_le_bytes()); w.extend(s.to_le_bytes()); }
    std::fs::write(path, w).unwrap();
}

fn collect(path: &std::path::Path, throttle: bool, want: usize) -> Vec<Vec<u8>> {
    let (tx, mut rx) = packet_ring();
    let ctl = Control::new();
    let chain = Arc::new(Mutex::new(FilterChain::new(48000)));
    let (p, c2) = (path.to_path_buf(), ctl.clone());
    let h = std::thread::spawn(move || run(Input::File(p), chain, tx, c2, 0, throttle));
    let mut got = Vec::new();
    while got.len() < want {
        match rx.pop() {
            Ok(pk) => got.push(pk.data[..pk.len as usize].to_vec()),
            Err(_) => std::thread::sleep(Duration::from_millis(if throttle { 20 } else { 1 })),
        }
        if throttle { std::thread::sleep(Duration::from_millis(1)); }
    }
    ctl.stop.store(true, Relaxed);
    let _ = h.join();
    got
}

#[test]
fn same_packets_with_and_without_throttling() {
    // This test drains the buffer ~20x faster than real time. On a slow machine adaptive quality would (correctly) see that
    // as overload and lower the Opus complexity, which changes the packets. Only the burst refill is under test here.
    std::env::set_var("AW_ADAPTIVE", "0");
    let path = std::env::temp_dir().join("aw_refill_burst.wav");
    wav(&path, 4);
    let bulk = collect(&path, false, 120);
    let paced = collect(&path, true, 120);
    assert_eq!(bulk.len(), paced.len());
    assert!(bulk == paced, "packets differ");
}
