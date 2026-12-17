//! AW_FRAME_MS=10: the real producer must emit nothing but 10 ms Opus packets, with the right bitrate and clean audio.
//! (Own test file = own process, so the environment can be set before the settings are first read.)
mod common;
use aw_engine::producer::{cfg, Input};
use common::*;

#[test]
fn every_packet_is_10_ms_and_the_audio_is_intact() {
    for k in ["AW_BITRATE", "AW_QUALITY", "AW_10MS_BOOST", "AW_10MS_PASSTHROUGH", "AW_10MS_LOWDELAY", "AW_BUFFER_MS"] { std::env::remove_var(k); }
    std::env::set_var("AW_FRAME_MS", "10");

    assert_eq!(aw_engine::framemode::frame_ms(), 10);
    assert_eq!(aw_engine::framemode::frame_samples(), 480);
    assert_eq!(cfg().bitrate, 128_000 * 115 / 100, "10 ms mode adds the default 15% to the preset bitrate");

    let dir = std::env::temp_dir().join(format!("aw-frame10-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("tone.wav");
    write_sine_wav(&wav, 44_100, 2.0, 440.0, 0.5);   // 44.1 kHz on purpose: goes through the resampler too

    let pk = produce(Input::File(wav));
    assert!(pk.iter().all(|p| p.samples == 480), "every packet must say it is 480 samples long");
    assert!(pk.iter().all(|p| nb_samples(p) == 480), "every packet must really be 10 ms for libopus");
    assert!(pk.iter().all(|p| !p.passthrough));
    // 2 s of audio = about 200 packets of 10 ms (a little more for the padded last frame)
    assert!((198..=206).contains(&pk.len()), "got {} packets", pk.len());
    // media position moves forward by ~10 ms per packet
    for w in pk.windows(2) { assert!(w[1].pos_ms >= w[0].pos_ms); }
    let last = pk.last().unwrap().pos_ms;
    assert!((1950..=2050).contains(&last), "last position {last} ms");

    // decode it again: right pitch, right loudness (a 0.5 sine has an RMS of 0.3536)
    let pcm = decode_all(&pk);
    let secs = pcm.len() as f64 / 2.0 / 48_000.0;
    let mid = &pcm[2 * 9_600..pcm.len() - 2 * 9_600]; // skip codec start-up and the padded tail
    let r = rms(mid);
    assert!((r - 0.3536).abs() < 0.02, "rms {r}");
    let cross = crossings(&pcm) as f64;
    let expect = 2.0 * 440.0 * secs;
    assert!((cross - expect).abs() / expect < 0.03, "zero crossings {cross}, expected about {expect}");
    let _ = std::fs::remove_dir_all(dir);
}
