//! Default (AW_FRAME_MS unset): the basic 20 ms mode must behave exactly as before.
mod common;
use aw_engine::producer::{cfg, Input};
use common::*;

#[test]
fn every_packet_is_20_ms_by_default() {
    for k in ["AW_FRAME_MS", "AW_BITRATE", "AW_QUALITY", "AW_10MS_BOOST", "AW_BUFFER_MS"] { std::env::remove_var(k); }
    assert_eq!(aw_engine::framemode::frame_ms(), 20);
    assert_eq!(cfg().bitrate, 128_000, "no boost in 20 ms mode");

    let dir = std::env::temp_dir().join(format!("aw-frame20-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("tone.wav");
    write_sine_wav(&wav, 44_100, 2.0, 440.0, 0.5);

    let pk = produce(Input::File(wav));
    assert!(pk.iter().all(|p| p.samples == 960 && nb_samples(p) == 960 && !p.passthrough));
    assert!((98..=103).contains(&pk.len()), "got {} packets", pk.len());
    let pcm = decode_all(&pk);
    let mid = &pcm[2 * 9_600..pcm.len() - 2 * 9_600];
    assert!((rms(mid) - 0.3536).abs() < 0.02);
    let _ = std::fs::remove_dir_all(dir);
}
