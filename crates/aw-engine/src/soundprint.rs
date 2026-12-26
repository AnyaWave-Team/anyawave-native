//! Is this upload the same recording as an official 30 s preview, and does it still sound like it?
//!
//! Same recording: a Haitsma / Kalker fingerprint (32 bits every 11.6 ms, from how the energy between 300 and 2000 Hz
//! changes). The preview's bits are slid along the upload; the share of differing bits at the best place is about 0.5
//! for unrelated audio (never far below 0.46 over a whole song), and well below 0.35 for another copy of the recording.
//! A cover, a remix, another key or another speed does not match. Between the two lie copies that were altered.
//!
//! Same sound: the bits do not see missing bass or treble, so the level of a few bands is compared at the place found.
use crate::hifi::next_block;
use crate::sources::open_url;
use realfft::{RealFftPlanner, RealToComplex};
use std::{f32::consts::PI, sync::{atomic::{AtomicBool, Ordering::Relaxed}, Arc}, time::{Duration, Instant}};
use symphonia::core::{codecs::{DecoderOptions, CODEC_TYPE_NULL, CODEC_TYPE_OPUS}, formats::FormatOptions, io::MediaSourceStream, meta::MetadataOptions, probe::Hint};

/// everything is brought to this rate for the fingerprint
const RATE: f64 = 5512.5;
const WIN: usize = 2048;
const HOP: usize = 64;
/// taps of the low-pass in front of the rate change, and how finely its positions are tabulated
const TAPS: usize = 128;
const PHASES: usize = 32;
/// window of the band meter, in samples of the source
const METER: usize = 4096;
/// bass, middle (what the others are measured against), presence, treble
const BANDS: [(f32, f32); 4] = [(35.0, 120.0), (300.0, 2000.0), (2500.0, 5000.0), (5000.0, 10_000.0)];
/// a preview shorter than this says too little
const MIN_REF_PRINTS: usize = 12 * 86;

#[derive(Default, Clone)]
pub struct Print {
    bits: Vec<u32>,
    /// energy per band, one entry per METER samples
    bands: Vec<[f32; 4]>,
    /// seconds per entry of `bands`
    meter_s: f64,
}

impl Print {
    pub fn seconds(&self) -> f64 { self.bits.len() as f64 * HOP as f64 / RATE }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Match {
    /// share of differing bits: 0 = identical, about 0.47 = unrelated
    pub distance: f32,
    /// where the preview starts in the upload
    pub at_s: f32,
    /// level against the preview, measured relative to the middle band (dB); 0 = the same balance
    pub bass_db: f32,
    pub presence_db: f32,
    pub treble_db: f32,
}

struct Printer {
    out: Print,
    kernel: Vec<[f32; TAPS]>,
    step: f64,
    /// source samples not used up yet, and the position of the next output sample in them
    src: Vec<f32>,
    pos: f64,
    low: Vec<f32>,
    fft: Arc<dyn RealToComplex<f32>>,
    window: Vec<f32>,
    edges: Vec<usize>,
    prev: Option<[f32; 33]>,
    meter_in: Vec<f32>,
    meter_fft: Arc<dyn RealToComplex<f32>>,
    meter_window: Vec<f32>,
    meter_edges: [(usize, usize); 4],
}

fn hann(n: usize) -> Vec<f32> { (0..n).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / n as f32).cos()).collect() }

fn energy(bins: &[realfft::num_complex::Complex<f32>], from: usize, to: usize) -> f32 {
    let bins = &bins[from.min(bins.len() - 1)..to.max(from + 1).min(bins.len())];
    // four sums side by side, see `dot`
    let (four, rest) = (bins.chunks_exact(4), bins.chunks_exact(4).remainder());
    let mut s = [0f32; 4];
    for c in four { for i in 0..4 { s[i] += c[i].re * c[i].re + c[i].im * c[i].im; } }
    s.iter().sum::<f32>() + rest.iter().map(|c| c.norm_sqr()).sum::<f32>()
}

/// sum of products, in eight lanes: the compiler may not reorder a plain float sum, so that takes one step at a time
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut s = [0f32; 8];
    for (x, y) in a.chunks_exact(8).zip(b.chunks_exact(8)) { for i in 0..8 { s[i] += x[i] * y[i]; } }
    s.iter().sum()
}

impl Printer {
    fn new(rate: u32) -> Self {
        let rate_f = rate as f64;
        let cut = 2600.0 / rate_f;                       // cycles per source sample
        let mid = (TAPS / 2) as f64;
        let kernel = (0..PHASES).map(|p| {
            let mut k = [0f32; TAPS];
            for (i, v) in k.iter_mut().enumerate() {
                let x = i as f64 - mid - p as f64 / PHASES as f64;
                let sinc = if x.abs() < 1e-9 { 2.0 * cut } else { (2.0 * std::f64::consts::PI * cut * x).sin() / (std::f64::consts::PI * x) };
                let w = 0.54 + 0.46 * (std::f64::consts::PI * x / (mid + 1.0)).cos();
                *v = (sinc * w) as f32;
            }
            k
        }).collect();
        let mut planner = RealFftPlanner::<f32>::new();
        let bin = |hz: f32| (hz * METER as f32 / rate as f32) as usize;
        Self {
            out: Print { meter_s: METER as f64 / rate_f, ..Default::default() },
            kernel, step: rate_f / RATE, src: Vec::new(), pos: 0.0, low: Vec::new(),
            fft: planner.plan_fft_forward(WIN), window: hann(WIN),
            edges: (0..=33).map(|i| (300.0 * (2000f32 / 300.0).powf(i as f32 / 33.0) * WIN as f32 / RATE as f32) as usize).collect(),
            prev: None, meter_in: Vec::new(), meter_fft: planner.plan_fft_forward(METER), meter_window: hann(METER),
            meter_edges: BANDS.map(|(a, b)| (bin(a), bin(b))),
        }
    }

    /// interleaved samples of any channel count
    fn push(&mut self, x: &[f32], ch: usize) {
        let ch = ch.max(1);
        let used = ch.min(2);                             // surround: the front pair
        let mono = x.chunks_exact(ch).map(|f| f[..used].iter().sum::<f32>() / used as f32);
        let from = self.src.len();
        self.src.extend(mono);
        self.meter_in.extend_from_slice(&self.src[from..]);
        self.meter();
        // rate change
        while self.pos as usize + TAPS < self.src.len() {
            let i = self.pos as usize;
            let k = &self.kernel[((self.pos - i as f64) * PHASES as f64) as usize];
            self.low.push(dot(&self.src[i..i + TAPS], k));
            self.pos += self.step;
        }
        let gone = (self.pos as usize).min(self.src.len());
        self.src.drain(..gone);
        self.pos -= gone as f64;
        self.prints();
    }

    fn meter(&mut self) {
        let mut at = 0;
        let mut spec = self.meter_fft.make_output_vec();
        while at + METER <= self.meter_in.len() {
            let mut b: Vec<f32> = self.meter_in[at..at + METER].iter().zip(&self.meter_window).map(|(a, w)| a * w).collect();
            if self.meter_fft.process(&mut b, &mut spec).is_ok() {
                self.out.bands.push(self.meter_edges.map(|(a, z)| energy(&spec, a, z)));
            }
            at += METER;
        }
        self.meter_in.drain(..at);
    }

    fn prints(&mut self) {
        let mut at = 0;
        let mut spec = self.fft.make_output_vec();
        let mut b = vec![0f32; WIN];
        while at + WIN <= self.low.len() {
            for (o, (a, w)) in b.iter_mut().zip(self.low[at..at + WIN].iter().zip(&self.window)) { *o = a * w; }
            if self.fft.process(&mut b, &mut spec).is_ok() {
                let mut e = [0f32; 33];
                for (m, v) in e.iter_mut().enumerate() { *v = energy(&spec, self.edges[m], self.edges[m + 1]); }
                if let Some(p) = &self.prev {
                    let mut h = 0u32;
                    for m in 0..32 { if e[m] - e[m + 1] - (p[m] - p[m + 1]) > 0.0 { h |= 1 << m; } }
                    self.out.bits.push(h);
                }
                self.prev = Some(e);
            }
            at += HOP;
        }
        self.low.drain(..at);
    }
}

/// Decodes `url` and hands the growing print to `more` about every five seconds of audio; it stops when `more` says
/// false, after `max_s` of audio, or at `deadline` (an error, because the answer would be about half a song).
fn listen(url: &str, max_s: f64, deadline: Instant, mut more: impl FnMut(&Print) -> bool) -> Result<Print, String> {
    let (src, ext) = open_url(url)?;
    let mut hint = Hint::new();
    if let Some(e) = ext { hint.with_extension(&e); }
    let mut format = symphonia::default::get_probe()
        .format(&hint, MediaSourceStream::new(src, Default::default()), &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("probe: {e}"))?.format;
    let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL).ok_or("no audio track")?.clone();
    if track.codec_params.codec == CODEC_TYPE_OPUS { return Err("Opus sources are not compared".into()); }
    let mut dec = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default()).map_err(|e| format!("decoder: {e}"))?;
    let mut sbuf = None;
    let mut p: Option<(Printer, u32)> = None;
    let mut asked = 0.0;
    while let Some((x, rate, ch)) = next_block(&mut format, &mut dec, track.id, &mut sbuf)? {
        if Instant::now() > deadline { return Err("comparing took too long".into()); }
        let (pr, r) = p.get_or_insert_with(|| (Printer::new(rate), rate));
        if *r != rate { return Err("the sample rate changes".into()); }
        pr.push(&x, ch);
        let s = pr.out.seconds();
        if s >= max_s { break; }
        if s - asked >= 5.0 {
            asked = s;
            if !more(&pr.out) { break; }
        }
    }
    p.map(|(pr, _)| pr.out).ok_or_else(|| "empty audio".into())
}

/// Print of an official preview. Blocking.
pub fn reference(url: &str, timeout: Duration) -> Result<Print, String> {
    let p = listen(url, 60.0, Instant::now() + timeout, |_| true)?;
    if p.bits.len() < MIN_REF_PRINTS { return Err("the preview is too short".into()); }
    Ok(p)
}

/// best place of `r` among the starts `from..` of `c`: (distance, start)
fn slide(r: &[u32], c: &[u32], from: usize) -> Option<(f32, usize)> {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "popcnt")]
        unsafe fn fast(r: &[u32], c: &[u32], from: usize) -> Option<(f32, usize)> { slide_any(r, c, from) }
        // SAFETY: the instruction is there
        if std::arch::is_x86_feature_detected!("popcnt") { return unsafe { fast(r, c, from) }; }
    }
    slide_any(r, c, from)
}

#[inline(always)]
fn slide_any(r: &[u32], c: &[u32], from: usize) -> Option<(f32, usize)> {
    if r.is_empty() || c.len() < r.len() { return None; }
    let mut best: Option<(u32, usize)> = None;
    // plain loops: iterator adapters are compiled apart, without the instruction that `slide` asks for
    let mut o = from;
    while o + r.len() <= c.len() {
        let at = &c[o..o + r.len()];
        let (mut d, mut i) = (0, 0);
        while i < r.len() { d += (r[i] ^ at[i]).count_ones(); i += 4; }
        if best.is_none_or(|(b, _)| d < b) { best = Some((d, o)); }
        o += 1;
    }
    let n = r.len().div_ceil(4) as f32 * 32.0;
    best.map(|(d, o)| (d as f32 / n, o))
}

fn band_levels(p: &Print, from_s: f64, len_s: f64) -> [f32; 4] {
    let mut sum = [1e-9f32; 4];
    let a = (from_s / p.meter_s).round() as usize;
    for b in p.bands.iter().skip(a).take((len_s / p.meter_s) as usize) { for i in 0..4 { sum[i] += b[i]; } }
    sum
}

fn matched(r: &Print, c: &Print, distance: f32, at: usize) -> Match {
    let at_s = at as f64 * HOP as f64 / RATE;
    let (a, b) = (band_levels(r, 0.0, r.seconds()), band_levels(c, at_s, r.seconds()));
    let db = |i: usize| (10.0 * ((b[i] / b[1]) / (a[i] / a[1])).log10()).clamp(-99.0, 99.0);
    Match { distance, at_s: at_s as f32, bass_db: db(0), presence_db: db(2), treble_db: db(3) }
}

/// prints of the start of the preview (8 s) that must show up by `give_up_s`, and how well
const START_PRINTS: usize = 8 * 86;
const START_DISTANCE: f32 = 0.36;

/// How far to read an upload. Reading it all costs a download and a second of CPU time.
pub struct Limits<'a> {
    /// a match at least this close ends the search
    pub clear: f32,
    pub max_s: f64,
    /// the preview should have begun by then (seconds); if nothing like it has, the rest is not read
    pub give_up_s: f64,
    pub deadline: Instant,
    /// set by the caller when the answer is no longer needed
    pub stop: &'a AtomicBool,
}

/// Looks for the preview in the audio of `url`. Blocking.
pub fn compare(r: &Print, url: &str, lim: &Limits) -> Result<Match, String> {
    let clear = lim.clear;
    let (mut best, mut next): (Option<(f32, usize)>, usize) = (None, 0);
    let mut started = false;
    let mut look = |c: &Print| {
        if lim.stop.load(Relaxed) { return false; }
        if !started && c.seconds() >= lim.give_up_s {
            started = slide(&r.bits[..START_PRINTS.min(r.bits.len())], &c.bits, 0).is_some_and(|(d, _)| d < START_DISTANCE);
            if !started { return false; }
        }
        if let Some((d, o)) = slide(&r.bits, &c.bits, next) {
            next = c.bits.len() - r.bits.len() + 1;
            if best.is_none_or(|(b, _)| d < b) { best = Some((d, o)); }
        }
        // a clear match near the end of what was read may still get better with the next bits
        best.is_none_or(|(d, o)| d >= clear || next < o + 90)
    };
    let c = listen(url, lim.max_s, lim.deadline, &mut look)?;
    look(&c);
    best.map(|(d, o)| matched(r, &c, d, o)).ok_or_else(|| "the preview is not in it".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a made-up tune: chords that change every quarter second, with bass and treble. `pitch` 1.0 = as written
    fn tune(seed: u32, seconds: f64, rate: u32, pitch: f32, bass: f32) -> Vec<f32> {
        let mut r = seed;
        let mut rnd = move || { r = r.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); (r >> 8) as f32 / (1u32 << 24) as f32 };
        let mut out = Vec::new();
        for _ in 0..(seconds * 4.0) as usize {
            let mut notes = vec![(45.0 + 50.0 * rnd(), bass), (6000.0 + 2000.0 * rnd(), 0.1)];
            notes.extend((0..5).map(|_| (300.0 * 6.6f32.powf(rnd()), 0.2 + 0.3 * rnd())));
            out.extend((0..rate / 4).map(|i| notes.iter().map(|(f, a)| a * (2.0 * PI * f * pitch * i as f32 / rate as f32).sin()).sum::<f32>()));
        }
        out
    }

    fn print(x: &[f32], rate: u32) -> Print {
        let mut p = Printer::new(rate);
        // odd block sizes, two equal channels
        for b in x.chunks(1153) { p.push(&b.iter().flat_map(|v| [*v, *v]).collect::<Vec<_>>(), 2); }
        p.out
    }

    fn against(preview: &Print, upload: &[f32], rate: u32) -> Match {
        let c = print(upload, rate);
        let (d, at) = slide(&preview.bits, &c.bits, 0).unwrap();
        matched(preview, &c, d, at)
    }

    #[test]
    fn a_copy_is_found_at_its_place_and_other_audio_is_not() {
        let song = tune(7, 60.0, 44_100, 1.0, 0.5);
        let preview = print(&song[44_100 * 20..44_100 * 35], 44_100);
        let m = against(&preview, &song, 44_100);
        assert!(m.distance < 0.1 && (m.at_s - 20.0).abs() < 0.1, "{m:?}");
        assert!(m.bass_db.abs() < 1.0 && m.treble_db.abs() < 1.0, "{m:?}");
        let m = against(&preview, &tune(7, 60.0, 48_000, 1.0, 0.5), 48_000);
        assert!(m.distance < 0.15 && (m.at_s - 20.0).abs() < 0.1, "another sample rate: {m:?}");
        assert!(against(&preview, &tune(8, 60.0, 44_100, 1.0, 0.5), 44_100).distance > 0.35, "another song");
        assert!(against(&preview, &tune(7, 60.0, 44_100, 1.06, 0.5), 44_100).distance > 0.25, "a semitone higher");
    }

    #[test]
    fn missing_bass_is_measured() {
        let song = tune(7, 40.0, 44_100, 1.0, 0.5);
        let preview = print(&song[44_100 * 10..44_100 * 25], 44_100);
        let m = against(&preview, &tune(7, 40.0, 44_100, 1.0, 0.005), 44_100);
        assert!(m.distance < 0.1 && m.bass_db < -20.0 && m.treble_db.abs() < 1.0, "{m:?}");
    }

    #[test]
    fn too_little_audio_gives_no_place() {
        assert_eq!(slide(&[1, 2, 3], &[1, 2], 0), None);
        assert_eq!(slide(&[], &[1, 2], 0), None);
        assert_eq!(slide(&[1, 2], &[1, 2, 3], 5), None);
        assert_eq!(slide(&[5, 6, 7, 8, 9], &[0, 5, 6, 7, 8, 9], 0), Some((0.0, 1)));
    }
}
