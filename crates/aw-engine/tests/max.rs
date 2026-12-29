//! The max mode (AW_MAX=on), in a process of its own: the settings are read once.
mod common;
use aw_engine::{cpushare, dsp::FilterChain, producer::{cfg, packet_ring, run, Control, Input, Packet}, songs, sources};
use common::*;
use std::{io::{Read, Write}, sync::{atomic::Ordering::SeqCst, Arc, Mutex, Once}, time::Duration};

fn on() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for k in ["AW_LIGHT", "AW_BITRATE", "AW_COMPLEXITY", "AW_FRAME_MS", "AW_BUFFER_MS"] { std::env::remove_var(k); }
        std::env::set_var("AW_MAX", " On ");
        // the server of these tests is on this computer
        std::env::set_var("AW_ALLOW_PRIVATE", "1");
        std::env::set_var("AW_CPU_LIMIT", "0");
        // one switch for all of it
        std::env::set_var("AW_QUALITY", "eco");
        std::env::set_var("AW_SONG_CACHE_MB", "64");
        sources::set_original(|u| u.strip_suffix("/made.wav").map(|b| (format!("{b}/original.wav"), 352_800)));
    });
}

/// a WAV of 32-bit floats: only that goes over full scale, as a decoded MP3 does. `level(second)`, both sides the same
fn float_wav(rate: u32, secs: f32, freq: f32, level: impl Fn(f32) -> f32) -> Vec<u8> {
    let pcm: Vec<u8> = (0..(rate as f32 * secs) as usize).flat_map(|i| {
        let t = i as f32 / rate as f32;
        let v = (level(t) * (2.0 * std::f64::consts::PI * freq as f64 * i as f64 / rate as f64).sin() as f32).to_le_bytes();
        [v, v].concat()
    }).collect();
    let mut w = b"RIFF".to_vec();
    w.extend((36 + pcm.len() as u32).to_le_bytes());
    w.extend(b"WAVEfmt \x10\0\0\0\x03\0\x02\0");
    w.extend(rate.to_le_bytes());
    w.extend((rate * 8).to_le_bytes());
    w.extend(b"\x08\0\x20\0data");
    w.extend((pcm.len() as u32).to_le_bytes());
    w.extend(pcm);
    w
}

fn left(x: &[f32]) -> Vec<f32> { x.as_chunks::<2>().0.iter().map(|f| f[0]).collect() }
fn peak(x: &[f32]) -> f32 { x.iter().fold(0f32, |m, v| m.max(v.abs())) }

#[test]
fn it_is_one_switch() {
    on();
    assert!(cpushare::max() && !cpushare::light() && !cpushare::thrifty());
    assert_eq!((cfg().bitrate, cfg().complexity, cfg().hurried_bitrate), (510_000, 10, 320_000));
    assert!(!songs::on(), "every room looks after its own peaks");
}

#[test]
fn no_peak_is_cut_off_and_the_level_stays() {
    on();
    let f = std::env::temp_dir().join(format!("aw-max-{}.wav", std::process::id()));
    std::fs::write(&f, float_wav(44_100, 6.0, 440.0, |t| if (1.0..3.0).contains(&t) { 1.3 } else { 0.5 })).unwrap();
    let pk = produce(Input::File(f.clone()));
    let _ = std::fs::remove_file(f);
    assert!((299..=302).contains(&pk.len()), "nothing is lost or added: {} packets", pk.len());
    let x = left(&decode_all(&pk));
    assert!(peak(&x) < 1.0, "{}", peak(&x));
    // seconds, away from the edges
    let at = |a: f32, b: f32| peak(&x[(a * 48_000.0) as usize..(b * 48_000.0) as usize]);
    assert!((at(0.2, 0.9) - 0.5).abs() < 0.01, "what comes before is as it was: {}", at(0.2, 0.9));
    assert!((at(1.1, 1.3) - at(2.7, 2.9)).abs() < 0.01, "one level in all of the loud part");
    let (soon, late) = (at(3.1, 3.3), at(5.5, 5.8));
    assert!((soon - 0.5 * 0.96 / 1.3).abs() < 0.015, "it does not jump back up: {soon}");
    assert!(late > soon && late < soon * 1.05, "but slowly: {soon} {late}");
}

/// Answers "/made.wav" with one tone and "/original.wav" with another. `sent`: so much of the original, then the end.
fn server(original: Vec<u8>, sent: usize) -> u16 {
    let made = float_wav(48_000, 6.0, 440.0, |_| 0.5);
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || while let Ok((mut s, _)) = l.accept() {
        let (made, original) = (made.clone(), original.clone());
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            let n = s.read(&mut b).unwrap_or(0);
            let ask = String::from_utf8_lossy(&b[..n]).to_ascii_lowercase();
            if ask.starts_with("get /original") {
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", original.len()).as_bytes()).and_then(|_| s.write_all(&original[..sent.min(original.len())]));
            } else {
                let from: usize = ask.split("range: bytes=").nth(1).and_then(|r| r.split('-').next()?.trim().parse().ok()).unwrap_or(0).min(made.len() - 1);
                let _ = s.write_all(format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", made.len() - 1, made.len(), made.len() - from).as_bytes()).and_then(|_| s.write_all(&made[from..]));
            }
        });
    });
    port
}

/// how many Hz the tone has in each fifth of a second
fn tones(pk: &[Packet]) -> Vec<usize> { decode_all(pk).as_chunks::<{ 9_600 * 2 }>().0.iter().map(|c| (crossings(c) * 5 / 2).next_multiple_of(5)).collect() }

#[test]
fn a_room_gets_the_lossless_original() {
    on();
    let original = float_wav(44_100, 6.0, 1_000.0, |_| 0.5);
    let whole = original.len();
    let near = |v: &[usize], hz: usize| !v.is_empty() && v.iter().all(|t| t.abs_diff(hz) <= 15);
    let play = |port: u16| produce(Input::Url(format!("http://127.0.0.1:{port}/made.wav")));

    let t = tones(&play(server(original.clone(), whole)));
    assert!(t.len() >= 29 && near(&t[1..29], 1_000), "{t:?}");
    // a page instead of a sound
    let page = b"<html>not a sound at all</html>".repeat(20_000);
    let t = tones(&play(server(page.clone(), page.len())));
    assert!(near(&t[1..29], 440), "the usual file: {t:?}");
    // it breaks off in the middle: the usual file goes on from there
    let pk = play(server(original.clone(), whole / 2));
    let t = tones(&pk);
    assert!(near(&t[1..14], 1_000) && near(&t[16..29], 440), "{t:?}");
    assert!(pk.len().abs_diff(300) <= 4, "nothing is heard twice or left out: {} packets", pk.len());
}

#[test]
fn a_jump_back_in_an_original_is_possible() {
    on();
    let original = float_wav(44_100, 6.0, 1_000.0, |_| 0.5);
    let port = { let n = original.len(); server(original, n) };
    let (tx, mut rx) = packet_ring();
    let (ctl, chain) = (Control::new(), Arc::new(Mutex::new(FilterChain::new(48_000))));
    let c2 = ctl.clone();
    let h = std::thread::spawn(move || run(Input::Url(format!("http://127.0.0.1:{port}/made.wav")), chain, tx, c2, 0, false));
    let mut next = || {
        for _ in 0..10_000 { match rx.pop() { Ok(p) => return p, Err(_) => std::thread::sleep(Duration::from_millis(1)) } }
        panic!("no more packets")
    };
    let first: Vec<Packet> = (0..150).map(|_| next()).collect();
    assert!(first[149].pos_ms >= 2_900);
    ctl.seek_to(1_000);
    let after = loop { let p = next(); if p.epoch == 1 { break p; } };
    assert!((960..=1_040).contains(&after.pos_ms), "{}", after.pos_ms);
    let more: Vec<Packet> = std::iter::once(after).chain((0..60).map(|_| next())).collect();
    let t = tones(&more);
    assert!(t[1..5].iter().all(|t| t.abs_diff(440) <= 15 || t.abs_diff(1_000) <= 15), "{t:?}");
    ctl.stop.store(true, SeqCst);
    h.join().unwrap().unwrap();
}

#[test]
fn opus_is_still_forwarded_untouched() {
    on();
    let dir = std::env::temp_dir().join(format!("aw-maxpt-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (wav, opus) = (dir.join("tone.wav"), dir.join("tone.opus"));
    write_sine_wav(&wav, 48_000, 2.0, 440.0, 0.5);
    let made = std::process::Command::new("ffmpeg").args(["-y", "-loglevel", "error", "-i"]).arg(&wav).args(["-c:a", "libopus", "-b:a", "128k", "-frame_duration", "20"]).arg(&opus).status();
    if !matches!(made, Ok(s) if s.success()) { eprintln!("SKIPPED: ffmpeg is not available, cannot make an Opus test file"); return; }
    let pk = produce(Input::File(opus));
    assert!(pk.len() >= 95 && pk.iter().all(|p| p.passthrough), "{} of {}", pk.iter().filter(|p| p.passthrough).count(), pk.len());
    let _ = std::fs::remove_dir_all(dir);
}
