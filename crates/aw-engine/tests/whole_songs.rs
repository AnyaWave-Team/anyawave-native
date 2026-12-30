//! Songs are heard from their first to their last sample, whatever the file is like and whatever is changed on the way.
//! Where a file can only be made with `ffmpeg`, the test says so and passes when it is not installed.
mod common;
use aw_engine::dsp::FilterChain;
use aw_engine::producer::{packet_ring, run, Control, Input, Packet};
use common::*;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn dir(n: &str) -> PathBuf { let d = std::env::temp_dir().join(format!("aw-whole-{n}-{}", std::process::id())); std::fs::create_dir_all(&d).unwrap(); d }

/// all packets of `f`; after the packet number `at` the filters are changed
fn play(f: PathBuf, chain: FilterChain, at: usize, change: fn(&mut FilterChain)) -> Result<Vec<Packet>, String> {
    let chain = Arc::new(Mutex::new(chain));
    let (tx, mut rx) = packet_ring();
    let c2 = chain.clone();
    let h = std::thread::spawn(move || run(Input::File(f), c2, tx, Control::new(), 0, false));
    let mut pk = Vec::new();
    loop {
        match rx.pop() {
            Ok(p) => { pk.push(p); if pk.len() == at { std::thread::sleep(Duration::from_millis(30)); change(&mut chain.lock().unwrap()); } }
            Err(_) if h.is_finished() && rx.is_empty() => break,
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    h.join().unwrap().map(|_| pk)
}

fn speed(speed: f64, pitch: f64) -> FilterChain { let mut c = FilterChain::new(48_000); set_speed(&mut c, speed, pitch); c }
fn set_speed(c: &mut FilterChain, speed: f64, pitch: f64) { c.reset_params(); c.set("timescale.speed", speed); c.set("timescale.pitch", pitch); c.commit(); }

/// where the sound begins and where it ends, in ms
fn sound(pk: &[Packet]) -> (f64, f64) {
    let v = decode_all(pk);
    let loud = |f: &[f32; 2]| f[0].abs() > 0.02;
    let v = v.as_chunks::<2>().0;
    (v.iter().position(loud).unwrap_or(0) as f64 / 48.0, v.iter().rposition(loud).unwrap_or(0) as f64 / 48.0)
}

#[test]
fn the_position_is_right_after_the_speed_is_normal_again() {
    let d = dir("speed");
    let (wav, opus) = (d.join("t.wav"), d.join("t.opus"));
    write_sine_wav(&wav, 48_000, 12.0, 440.0, 0.5);
    let made = std::process::Command::new("ffmpeg").args(["-nostdin", "-y", "-loglevel", "error", "-i"]).arg(&wav).args(["-c:a", "libopus", "-frame_duration", "20"]).arg(&opus).status();
    if !matches!(made, Ok(s) if s.success()) { eprintln!("SKIPPED: ffmpeg is not available, cannot make an Opus test file"); return; }
    // whether a part of a packet is left at that moment is chance. If not, the rest of the song is forwarded as it is
    let mut forwarded = 0;
    for at in 100..110 {
        let pk = play(opus.clone(), speed(1.5, 1.0), at, |c| { c.reset_params(); c.commit(); }).unwrap();
        let e = pk.len() - 1;
        forwarded += (pk[e].passthrough && pk[e - 100].passthrough) as u32;
        assert_eq!(pk[e].pos_ms - pk[e - 100].pos_ms, 2_000, "filter off after packet {at}");
        assert!(pk[e].pos_ms.abs_diff(12_000) < 150, "{} ms", pk[e].pos_ms);
    }
    println!("{forwarded} of 10 were forwarded");
    let _ = std::fs::remove_dir_all(d);
}

/// MP3 frames without sound: MPEG 1 Layer III, 64 kbit/s, no checksum
fn mp3(rate_nr: u8, mono: bool, frames: usize) -> Vec<u8> {
    let rate = [44_100, 48_000, 32_000][rate_nr as usize];
    let mut f = vec![0u8; 144_000 * 64 / rate];
    f[..4].copy_from_slice(&[0xFF, 0xFB, 5 << 4 | rate_nr << 2, if mono { 0xC0 } else { 0 }]);
    f.repeat(frames)
}

#[test]
fn an_mp3_that_was_put_together_is_played_to_its_end() {
    let d = dir("mp3");
    let f = d.join("joined.mp3");
    let ms = |rate: f64, frames: f64| frames * 1152.0 / rate * 1000.0;
    std::fs::write(&f, [mp3(0, false, 100), mp3(0, true, 100), mp3(1, true, 100), mp3(2, false, 100), mp3(0, false, 100)].concat()).unwrap();
    // the first frame of another kind could be a broken one
    let want = ms(44_100.0, 100.0 + 99.0 + 99.0) + ms(48_000.0, 99.0) + ms(32_000.0, 99.0);
    let got = produce(Input::File(f.clone())).len() as f64 * 20.0;
    assert!((got - want).abs() <= 40.0, "{got} ms of {want}");
    // a single one is left out, and nothing else
    std::fs::write(&f, [mp3(0, false, 100), mp3(0, true, 1), mp3(0, false, 100)].concat()).unwrap();
    let (want, got) = (ms(44_100.0, 200.0), produce(Input::File(f)).len() as f64 * 20.0);
    assert!((got - want).abs() <= 40.0, "{got} ms of {want}");
    let _ = std::fs::remove_dir_all(d);
}

/// a WAV with six channels: left, right, centre, bass, back left, back right. A tone is in one of them
fn surround(rate: u32, sounds: usize) -> Vec<u8> {
    let pcm: Vec<u8> = (0..rate as usize).flat_map(|i| (0..6).map(move |c| if c == sounds { ((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 16_000.0) as i16 } else { 0 })).flat_map(i16::to_le_bytes).collect();
    let mut w = b"RIFF".to_vec();
    w.extend((60 + pcm.len() as u32).to_le_bytes());
    w.extend(b"WAVEfmt ");
    w.extend(40u32.to_le_bytes());
    for x in [0xFFFEu16, 6] { w.extend(x.to_le_bytes()); }
    for x in [rate, rate * 12] { w.extend(x.to_le_bytes()); }
    for x in [12u16, 16, 22, 16, 0x3F, 0, 1, 0] { w.extend(x.to_le_bytes()); }
    w.extend([0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71]);
    w.extend(b"data");
    w.extend((pcm.len() as u32).to_le_bytes());
    w.extend(pcm);
    w
}

#[test]
fn no_channel_of_surround_sound_is_lost() {
    let d = dir("surround");
    for rate in [48_000, 44_100, 32_000] {
        let level = |c: usize| {
            let f = d.join("s.wav");
            std::fs::write(&f, surround(rate, c)).unwrap();
            let v = decode_all(&produce(Input::File(f)));
            let side = |s: usize| rms(&v.as_chunks::<2>().0.iter().map(|x| x[s]).collect::<Vec<f32>>());
            (side(0), side(1))
        };
        let (left, centre, back) = (level(0), level(2), level(5));
        assert!(left.0 > 0.1 && left.1 < 0.01, "{rate} Hz, left: {left:?}");
        assert!((centre.0 - centre.1).abs() < 0.01 && (centre.0 / left.0 - 0.707).abs() < 0.05, "{rate} Hz, centre: {centre:?}, left: {left:?}");
        assert!(back.1 > 0.1 && back.0 < 0.01, "{rate} Hz, back right: {back:?}");
    }
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn short_sounds_are_heard_in_full() {
    let d = dir("short");
    for (rate, secs) in [(8_000u32, 0.5f32), (8_000, 0.1), (11_025, 0.3), (16_000, 0.1), (24_000, 0.5), (44_100, 0.1), (48_000, 0.5), (96_000, 0.3)] {
        let f = d.join(format!("{rate}-{secs}.wav"));
        write_sine_wav(&f, rate, secs, 440.0, 0.5);
        let ms = secs as f64 * 1000.0;
        let pk = play(f.clone(), FilterChain::new(48_000), 0, |_| ()).unwrap_or_else(|e| panic!("{rate} Hz, {ms} ms: {e}"));
        let (len, (from, to)) = (pk.len() as f64 * 20.0, sound(&pk));
        assert!(len >= ms - 0.1 && len < ms + 40.0, "{rate} Hz: {len} ms of {ms}");
        // Opus itself begins 6.5 ms late
        assert!(from < 10.0 && to > ms.min(len - 10.0) - 10.0, "{rate} Hz: sound from {from:.0} to {to:.0} ms of {ms}");
        // with a speed filter as well
        for (s, p) in [(1.25, 1.0), (0.8, 1.0), (1.25, 1.25)] {
            let pk = play(f.clone(), speed(s, p), 0, |_| ()).unwrap();
            let to = sound(&pk).1;
            assert!((to - ms / s).abs() < 25.0, "{rate} Hz at {s} (pitch {p}): the sound ends at {to:.0} ms, not {:.0}", ms / s);
        }
    }
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn nothing_is_heard_twice_when_the_pitch_follows_the_speed() {
    let mut c = speed(1.2, 1.0);
    let (mut out, mut top, mut back) = (Vec::new(), 0f32, 0f32);
    for i in 0..400usize {
        if i == 200 { set_speed(&mut c, 1.2, 1.2); }
        // the value of a sample says when it is
        let x: Vec<f32> = (0..1920).map(|k| (i * 960 + k / 2) as f32 / 1e6).collect();
        assert!(c.timescale(&x, &mut out));
        for v in out.iter().step_by(2) { top = top.max(*v); back = back.max(top - v); }
    }
    assert!(back * 1e6 < 1_000.0, "{} ms are heard twice", back * 1e6 / 48.0);
    assert!(top * 1e6 > 400.0 * 960.0 - 2_000.0);
}

#[test]
fn distortion_is_that_of_lavalink() {
    let run = |set: &[(&str, f64)], x: f32| {
        let mut c = FilterChain::new(48_000);
        for (k, v) in set { c.set(&format!("distortion.{k}"), *v); }
        c.commit();
        let mut v = vec![x; 48_000];
        c.process(&mut v);
        v[40_000]
    };
    assert_eq!(run(&[("on", 1.0)], 0.0), 0.0, "silence stays silence");
    let x = 0.4f64;
    let want = 0.1 + 0.8 * (0.2 + (x * 1.5).sin()) * (0.1 + (x * 0.5).cos()) * (0.3 + (x * 1.2).tan());
    let got = run(&[("sinoffset", 0.2), ("sinscale", 1.5), ("cosoffset", 0.1), ("cosscale", 0.5), ("tanoffset", 0.3), ("tanscale", 1.2), ("offset", 0.1), ("scale", 0.8)], x as f32);
    assert!((got as f64 - want).abs() < 1e-4, "{got} {want}");
}
