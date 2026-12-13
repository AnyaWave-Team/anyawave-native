//! AW_FRAME_MS=10 + AW_10MS_PASSTHROUGH=1: untouched source Opus packets stay 20 ms, everything else is 10 ms.
//! Needs `ffmpeg` to make an Opus test file; the test says so and passes when ffmpeg is not installed.
mod common;
use aw_engine::producer::Input;
use common::*;

#[test]
fn passthrough_keeps_source_packets_and_marks_them_20_ms() {
    for k in ["AW_BITRATE", "AW_QUALITY", "AW_10MS_LOWDELAY"] { std::env::remove_var(k); }
    std::env::set_var("AW_FRAME_MS", "10");
    std::env::set_var("AW_10MS_PASSTHROUGH", "1");
    assert!(aw_engine::framemode::allow_passthrough());

    let dir = std::env::temp_dir().join(format!("aw-frame10pt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("tone.wav");
    let opus = dir.join("tone.opus");
    write_sine_wav(&wav, 48_000, 2.0, 440.0, 0.5);
    let made = std::process::Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"]).arg(&wav)
        .args(["-c:a", "libopus", "-b:a", "128k", "-frame_duration", "20"]).arg(&opus)
        .status();
    if !matches!(made, Ok(s) if s.success()) {
        eprintln!("SKIPPED: ffmpeg is not available, cannot make an Opus test file");
        return;
    }
    let pk = produce(Input::File(opus));
    let pass = pk.iter().filter(|p| p.passthrough).count();
    assert!(pass >= 95, "expected the 20 ms source packets to be forwarded, got {pass} of {}", pk.len());
    assert!(pk.iter().filter(|p| p.passthrough).all(|p| p.samples == 960 && nb_samples(p) == 960));
    assert!(pk.iter().filter(|p| !p.passthrough).all(|p| p.samples == 480 && nb_samples(p) == 480));
    let _ = std::fs::remove_dir_all(dir);
}
