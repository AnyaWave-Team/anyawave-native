//! Sound-quality checks of the filter chain (cpp/dsp.cpp): what comes OUT for a known input.
use aw_engine::dsp::FilterChain;
use std::f64::consts::PI;

const SR: f64 = 48_000.0;
const BLOCK: usize = 960; // 20 ms

fn sine(freq: f64, amp: f64, from: usize, frames: usize) -> Vec<f32> {
    (from..from + frames).flat_map(|i| { let v = (amp * (2.0 * PI * freq * i as f64 / SR).sin()) as f32; [v, v] }).collect()
}
fn left(x: &[f32]) -> Vec<f64> { x.iter().step_by(2).map(|&v| v as f64).collect() }
/// amplitude of one frequency (Hann window)
fn level(x: &[f64], freq: f64) -> f64 {
    let n = x.len() as f64;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, v) in x.iter().enumerate() {
        let w = 0.5 - 0.5 * (2.0 * PI * i as f64 / n).cos();
        let a = 2.0 * PI * freq * i as f64 / SR;
        re += v * w * a.cos();
        im += v * w * a.sin();
    }
    4.0 * (re * re + im * im).sqrt() / n
}
fn set(c: &mut FilterChain, kv: &[(&str, f64)]) {
    c.reset_params();
    for (k, v) in kv { assert!(c.set(k, *v), "unknown key {k}"); }
    c.commit();
}
fn run(c: &mut FilterChain, x: &[f32]) -> Vec<f32> {
    let mut out = Vec::new();
    let mut ts = Vec::new();
    for b in x.chunks(BLOCK * 2) {
        let mut v = if c.timescale(b, &mut ts) { ts.clone() } else { b.to_vec() };
        c.process(&mut v);
        out.extend(v);
    }
    out
}
fn peak(x: &[f32]) -> f32 { x.iter().fold(0.0, |m, v| m.max(v.abs())) }
/// largest jump between two neighbouring samples
fn max_step(x: &[f64]) -> f64 { x.windows(2).fold(0.0, |m, w| m.max((w[1] - w[0]).abs())) }

#[test]
fn speeding_up_does_not_fold_high_tones_back() {
    // 20 kHz played 1.5x faster would be 30 kHz: above Nyquist, so it must vanish, not reappear at 18 kHz
    let mut c = FilterChain::new(48_000);
    set(&mut c, &[("timescale.rate", 1.5), ("limiter.on", 0.0)]);
    let y = left(&run(&mut c, &sine(20_000.0, 0.5, 0, 48_000)));
    let alias = level(&y[4800..y.len() - 4800], 18_000.0);
    println!("alias at 18 kHz: {:.1} dB", 20.0 * (alias / 0.5).log10());
    assert!(alias < 0.5 * 0.01, "alias only {:.1} dB down", -20.0 * (alias / 0.5).log10());
}

#[test]
fn speeding_up_keeps_audible_tones() {
    for (rate, f) in [(1.5, 1_000.0), (1.25, 10_000.0), (0.8, 10_000.0)] {
        let mut c = FilterChain::new(48_000);
        set(&mut c, &[("timescale.rate", rate), ("limiter.on", 0.0)]);
        let y = left(&run(&mut c, &sine(f, 0.5, 0, 48_000)));
        let db = 20.0 * (level(&y[4800..y.len() - 4800], f * rate) / 0.5).log10();
        println!("rate {rate}: {f} Hz -> {db:.2} dB");
        assert!(db.abs() < 0.5, "rate {rate}, {f} Hz: {db:.2} dB");
        let want = 48_000.0 / rate;
        assert!((y.len() as f64 - want).abs() < 200.0, "length {} instead of {want}", y.len());
    }
}

/// turn an effect on, play sound, turn it off, play silence, turn it on again: nothing old may come back
fn old_tail(effect: &[(&str, f64)]) -> f32 {
    let mut c = FilterChain::new(48_000);
    set(&mut c, effect);
    run(&mut c, &sine(440.0, 0.5, 0, 48_000));
    set(&mut c, &[("gain.volume", 0.99)]); // effect off, chain still active
    run(&mut c, &vec![0.0; 96_000]);
    set(&mut c, effect);
    peak(&run(&mut c, &vec![0.0; 96_000]))
}
#[test]
fn echo_switched_on_again_has_no_old_sound() {
    let p = old_tail(&[("echo.time", 500.0), ("echo.mix", 0.8), ("echo.feedback", 0.6)]);
    assert!(p < 1e-3, "old echo came back, peak {p}");
}
#[test]
fn reverb_switched_on_again_has_no_old_sound() {
    let p = old_tail(&[("reverb.wet", 0.6), ("reverb.room", 0.9)]);
    assert!(p < 1e-3, "old reverb came back, peak {p}");
}

/// switch settings in the middle of a low tone and return the largest jump around the switch
fn step_at_change(before: &[(&str, f64)], after: &[(&str, f64)]) -> f64 {
    let mut c = FilterChain::new(48_000);
    set(&mut c, before);
    // 100 Hz, cut at a crest (a quarter period after a whole number of periods), where a jump is largest
    let n = 48_000 + 120;
    let mut y = left(&run(&mut c, &sine(100.0, 0.4, 0, n)));
    set(&mut c, after);
    y.extend(left(&run(&mut c, &sine(100.0, 0.4, n, 9600))));
    max_step(&y[n - 100..n + 2000])
}
// a clean 100 Hz sine of amplitude 0.8 moves at most 0.0105 per sample
const SMOOTH: f64 = 0.02;
#[test]
fn preamp_change_does_not_click() {
    let s = step_at_change(&[("gain.preamp", -12.0), ("limiter.on", 0.0)], &[("gain.preamp", 6.0), ("limiter.on", 0.0)]);
    println!("preamp step {s:.4}");
    assert!(s < SMOOTH, "jump of {s:.4}");
}
#[test]
fn equalizer_change_does_not_click() {
    let s = step_at_change(&[("geq.3", 0.25), ("limiter.on", 0.0)], &[("geq.3", -0.2), ("limiter.on", 0.0)]);
    println!("eq step {s:.4}");
    assert!(s < SMOOTH, "jump of {s:.4}");
}

#[test]
fn equalizer_reaches_its_gain() {
    let mut c = FilterChain::new(48_000);
    set(&mut c, &[("eq.0.freq", 1000.0), ("eq.0.gain", 6.0), ("limiter.on", 0.0)]);
    let y = left(&run(&mut c, &sine(1000.0, 0.2, 0, 48_000)));
    let db = 20.0 * (level(&y[24_000..], 1000.0) / 0.2).log10();
    assert!((db - 6.0).abs() < 0.2, "{db:.2} dB");
}

#[test]
fn the_block_length_of_the_frame_mode_does_not_change_the_sound() {
    // 5 ms mode hands the chain 240 samples at a time instead of 960: every effect must come out the same
    for kv in [vec![("gain.volume", 0.7)], vec![("geq.3", 6.0)], vec![("echo.time", 0.2), ("echo.mix", 0.4), ("echo.feedback", 0.3)], vec![("reverb.wet", 0.4), ("reverb.room", 0.6)], vec![("tremolo.freq", 4.0), ("tremolo.depth", 0.6)], vec![("rotation.hz", 0.2)], vec![("vibrato.freq", 5.0), ("vibrato.depth", 0.5)]] {
        let x: Vec<f32> = sine(440.0, 0.4, 0, 96_000).iter().zip(sine(3_000.0, 0.2, 0, 96_000)).map(|(a, b)| a + b).collect();
        let out = |block: usize| {
            let mut c = FilterChain::new(48_000);
            c.reset_params();
            for (k, v) in &kv { assert!(c.set(k, *v), "unknown key {k}"); }
            c.commit();
            x.chunks(block * 2).flat_map(|b| { let mut v = b.to_vec(); c.process(&mut v); v }).collect::<Vec<f32>>()
        };
        let (a, b) = (out(960), out(240));
        let off = a.iter().zip(&b).fold(0f32, |m, (p, q)| m.max((p - q).abs()));
        assert!(off < 1e-3, "{kv:?}: up to {off} apart");
    }
}

/// Volume and limiter are done a block at a time where nothing is too loud, and sample by sample where something is
#[test]
fn a_volume_is_only_a_volume_and_the_way_there_is_not_heard() {
    const LATE: usize = 240;   // the limiter looks 5 ms ahead
    let mut c = FilterChain::new(48_000);
    set(&mut c, &[("gain.volume", 0.5)]);
    c.reset_state();
    let quiet = sine(440.0, 0.6, 0, 9_600);
    let out = run(&mut c, &quiet);
    for i in 0..quiet.len() - LATE * 2 { assert!((out[i + LATE * 2] - quiet[i] * 0.5).abs() < 1e-6, "sample {i}"); }

    // twice as loud: 0.6 becomes 1.2 and is held below the ceiling, 0.2 becomes 0.4 again soon after
    let mut c = FilterChain::new(48_000);
    set(&mut c, &[("gain.volume", 2.0)]);
    c.reset_state();
    let mut x = sine(440.0, 0.2, 0, 9_600);
    x.extend(sine(440.0, 0.6, 9_600, 9_600));
    x.extend(sine(440.0, 0.2, 19_200, 96_000));
    let out = run(&mut c, &x);
    assert!(peak(&out) < 0.9, "{}", peak(&out));
    let same = |from: usize, to: usize, off: f32| (from * 2..to * 2).all(|i| (out[i + LATE * 2] - x[i] * 2.0).abs() < off);
    assert!(same(0, 9_000, 1e-6), "before the loud part");
    assert!(same(100_000, 114_000, 1e-3), "long after it");
    // from one way to the other and back without a click: no step is larger than those of the loudest tone
    let most = 0.9 * std::f64::consts::TAU * 440.0 / 48_000.0;
    assert!(max_step(&left(&out)) < most * 1.1, "{} {most}", max_step(&left(&out)));
}
