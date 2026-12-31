//! Is this upload the same recording as an official 30 s preview, and does it still sound like it?
//!
//! Same recording: a Haitsma / Kalker fingerprint (32 bits every 11.6 ms, from how the energy between 300 and 2000 Hz
//! changes). The preview's bits are slid along the upload; the share of differing bits at the best place is about 0.5
//! for unrelated audio (never far below 0.46 over a whole song), and well below 0.35 for another copy of the recording.
//! A cover, a remix, another key or another speed does not match. Between the two lie copies that were altered.
//!
//! Same sound: the bits do not see missing bass or treble, so the level of a few bands is compared at the place found.
use crate::hifi::{interleaved, next_decoded};
use crate::sources::{open_mp3_at, open_parts, open_url, parts::Parts};
use realfft::{RealFftPlanner, RealToComplex};
use std::{collections::VecDeque, f32::consts::PI, sync::{atomic::{AtomicBool, Ordering::Relaxed}, Arc}, time::{Duration, Instant}};
use symphonia::core::audio::{AudioBufferRef, SampleBuffer, Signal};
use symphonia::core::errors::Error as SymError;
use symphonia::core::{codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL, CODEC_TYPE_OPUS}, formats::{FormatOptions, FormatReader, Packet}, units::TimeBase, io::{MediaSource, MediaSourceStream, ReadOnlySource}, meta::MetadataOptions, probe::Hint};

/// everything is brought to this rate for the fingerprint
const RATE: f64 = 5512.5;
const WIN: usize = 2048;
const HOP: usize = 64;
/// Of an upload only every so many prints are made: they overlap by 97 %, and the preview has all of its own, so the place
/// is still found to 11.6 ms. That is a quarter of the work.
const EVERY: usize = 8;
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
    /// `bits` holds one of so many prints
    every: usize,
    /// energy per band, one entry per METER samples
    bands: Vec<[f32; 4]>,
    /// seconds per entry of `bands`
    meter_s: f64,
    /// energy per Hz of 1 to 10 kHz, then of each kHz from 14 to 20, all of the audio together. Only in the max mode
    air: [f64; 7],
}

/// this far below the usual level (dB) there is nothing worth having
const NO_AIR_DB: f64 = -55.0;

impl Print {
    /// how many prints long the audio is
    fn len(&self) -> usize { self.bits.len() * self.every }
    pub fn seconds(&self) -> f64 { self.len() as f64 * HOP as f64 / RATE }
    /// How high the sound goes, in kHz: 14 (or less) to 20. That tells what an upload has been through, whatever its bitrate
    /// says: MP3 with 128 kbit/s ends at 16 kHz, and it does so for ever, also as a FLAC. 0: not measured.
    pub fn top_khz(&self) -> u8 {
        if self.air[0] <= 0.0 { return 0; }
        14 + self.air[1..].iter().take_while(|e| 10.0 * (*e / self.air[0]).max(1e-12).log10() >= NO_AIR_DB).count() as u8
    }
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
    /// how high the upload goes, see `Print::top_khz`
    pub top_khz: u8,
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
    /// the energies of the last window, and the number of the next one
    prev: [f32; 33],
    nr: usize,
    meter_in: Vec<f32>,
    meter_fft: Arc<dyn RealToComplex<f32>>,
    meter_window: Vec<f32>,
    meter_edges: [(usize, usize); 4],
    /// the bands of `Print::air`; empty: not wanted. One above what the sample rate can hold is empty too
    air_edges: Vec<(usize, usize)>,
}

fn air_edges(rate: u32) -> Vec<(usize, usize)> {
    let bin = |hz: usize| hz * METER / rate as usize;
    // a quarter of each band is left out: what is just below a limit reaches a few bins over it
    std::iter::once((1_000, 10_000)).chain((14..20).map(|k| (k * 1000 + 250, k * 1000 + 1000))).map(|(a, b)| if b * 2 <= rate as usize { (bin(a), bin(b)) } else { (0, 0) }).collect()
}

fn hann(n: usize) -> Vec<f32> { (0..n).map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / n as f32).cos()).collect() }

// The loops below are plain and in lanes: the compiler may not reorder a plain float sum, so that takes one step at a time,
// and iterator adapters are compiled apart, without the instructions `push` asks for. The results do not depend on them.
#[inline(always)]
fn energy(bins: &[realfft::num_complex::Complex<f32>], from: usize, to: usize) -> f32 {
    let bins = &bins[from.min(bins.len() - 1)..to.max(from + 1).min(bins.len())];
    let (mut s, mut at) = ([0f32; 4], 0);
    while at + 4 <= bins.len() {
        let c = &bins[at..at + 4];
        let mut i = 0;
        while i < 4 { s[i] += c[i].re * c[i].re + c[i].im * c[i].im; i += 1; }
        at += 4;
    }
    let mut sum = s[0] + s[1] + s[2] + s[3];
    while at < bins.len() { sum += bins[at].re * bins[at].re + bins[at].im * bins[at].im; at += 1; }
    sum
}

/// sum of products
#[inline(always)]
fn dot(a: &[f32], b: &[f32; TAPS]) -> f32 {
    let a = &a[..TAPS];
    let (mut s, mut at) = ([0f32; 8], 0);
    while at < TAPS {
        let mut i = 0;
        while i < 8 { s[i] += a[at + i] * b[at + i]; i += 1; }
        at += 8;
    }
    s[0] + s[1] + s[2] + s[3] + s[4] + s[5] + s[6] + s[7]
}

/// out = a * w
#[inline(always)]
fn windowed(out: &mut [f32], a: &[f32], w: &[f32]) {
    let n = out.len();
    let (a, w) = (&a[..n], &w[..n]);
    let mut i = 0;
    while i < n { out[i] = a[i] * w[i]; i += 1; }
}

/// interleaved samples of any channel count as one channel (surround: the front pair)
fn mix(x: &[f32], ch: usize, mono: &mut Vec<f32>) {
    mono.clear();
    if ch < 2 { mono.extend_from_slice(x) } else { mono.extend(x.chunks_exact(ch).map(|f| (f[0] + f[1]) / 2.0)) }
}

/// The same of what a decoder gives. MP3 and AAC come as one list for each channel: no detour over interleaved samples.
fn mono_of(decoded: AudioBufferRef, sbuf: &mut Option<SampleBuffer<f32>>, mono: &mut Vec<f32>) {
    let ch = decoded.spec().channels.count();
    match &decoded {
        AudioBufferRef::F32(b) if ch >= 2 => {
            let (l, r) = (b.chan(0), b.chan(1));
            mono.clear();
            mono.extend(l.iter().zip(r).map(|(l, r)| (l + r) / 2.0));
        }
        _ => mix(interleaved(decoded, sbuf), ch, mono),
    }
}

impl Printer {
    /// `every`: 1 for a preview, EVERY for an upload
    fn new(rate: u32, every: usize) -> Self {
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
            out: Print { every, meter_s: METER as f64 / rate_f, ..Default::default() },
            kernel, step: rate_f / RATE, src: Vec::new(), pos: 0.0, low: Vec::new(),
            fft: planner.plan_fft_forward(WIN), window: hann(WIN),
            edges: (0..=33).map(|i| (300.0 * (2000f32 / 300.0).powf(i as f32 / 33.0) * WIN as f32 / RATE as f32) as usize).collect(),
            prev: [0.0; 33], nr: 0, meter_in: Vec::new(), meter_fft: planner.plan_fft_forward(METER), meter_window: hann(METER),
            meter_edges: BANDS.map(|(a, b)| (bin(a), bin(b))),
            air_edges: if crate::cpushare::max() { air_edges(rate) } else { Vec::new() },
        }
    }

    /// interleaved samples of any channel count
    #[cfg(test)]
    fn push(&mut self, x: &[f32], ch: usize) {
        let mut mono = Vec::new();
        mix(x, ch, &mut mono);
        self.push_mono(&mono);
    }

    fn push_mono(&mut self, x: &[f32]) {
        #[cfg(target_arch = "x86_64")]
        {
            #[target_feature(enable = "avx")]
            unsafe fn fast(p: &mut Printer, x: &[f32]) { p.push_any(x) }
            // SAFETY: the instructions are there
            if std::arch::is_x86_feature_detected!("avx") { return unsafe { fast(self, x) }; }
        }
        self.push_any(x)
    }

    #[inline(always)]
    fn push_any(&mut self, x: &[f32]) {
        self.src.extend_from_slice(x);
        self.meter_in.extend_from_slice(x);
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

    #[inline(always)]
    fn meter(&mut self) {
        if self.meter_in.len() < METER { return; }
        let mut at = 0;
        let mut b = vec![0f32; METER];
        let mut spec = self.meter_fft.make_output_vec();
        while at + METER <= self.meter_in.len() {
            windowed(&mut b, &self.meter_in[at..at + METER], &self.meter_window);
            if self.meter_fft.process(&mut b, &mut spec).is_ok() {
                self.out.bands.push(self.meter_edges.map(|(a, z)| energy(&spec, a, z)));
                for (sum, (a, z)) in self.out.air.iter_mut().zip(&self.air_edges) { if z > a { *sum += energy(&spec, *a, *z) as f64 / (z - a) as f64; } }
            }
            at += METER;
        }
        self.meter_in.drain(..at);
    }

    #[inline(always)]
    fn prints(&mut self) {
        if self.low.len() < WIN { return; }
        let mut at = 0;
        let mut spec = self.fft.make_output_vec();
        let mut b = vec![0f32; WIN];
        while at + WIN <= self.low.len() {
            // print n is made of the windows n and n + 1
            let (first, second) = (self.nr.is_multiple_of(self.out.every), self.nr > 0 && (self.nr - 1).is_multiple_of(self.out.every));
            if first || second {
                windowed(&mut b, &self.low[at..at + WIN], &self.window);
                // cannot fail: the lengths are right
                let _ = self.fft.process(&mut b, &mut spec);
                let mut e = [0f32; 33];
                for (m, v) in e.iter_mut().enumerate() { *v = energy(&spec, self.edges[m], self.edges[m + 1]); }
                if second {
                    let (p, mut h) = (&self.prev, 0u32);
                    for m in 0..32 { if e[m] - e[m + 1] - (p[m] - p[m + 1]) > 0.0 { h |= 1 << m; } }
                    self.out.bits.push(h);
                }
                self.prev = e;
            }
            self.nr += 1;
            at += HOP;
        }
        self.low.drain(..at);
    }
}

/// bytes and the file extension
type Source = (Box<dyn MediaSource>, Option<String>);

/// Decodes `src` and hands the growing print to `more` about every three seconds of audio; it stops when `more` says
/// false, after `max_s` of audio, or at `deadline` (an error, because the answer would be about half a song).
fn listen(src: Source, every: usize, max_s: f64, deadline: Instant, more: impl FnMut(&Print) -> bool) -> Result<Print, String> {
    listen_at(src, every, &[1.0], max_s, deadline, more)?.pop().ok_or_else(|| "empty audio".into())
}

/// One print for each of `speeds`: as if the audio was played that much faster, its pitch goes along.
fn listen_at((src, ext): Source, every: usize, speeds: &[f64], max_s: f64, deadline: Instant, mut more: impl FnMut(&Print) -> bool) -> Result<Vec<Print>, String> {
    let mut hint = Hint::new();
    if let Some(e) = ext { hint.with_extension(&e); }
    let mut format = symphonia::default::get_probe()
        .format(&hint, MediaSourceStream::new(src, Default::default()), &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("probe: {e}"))?.format;
    let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL).ok_or("no audio track")?.clone();
    if track.codec_params.codec == CODEC_TYPE_OPUS { return Err("Opus sources are not compared".into()); }
    let mut dec = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default()).map_err(|e| format!("decoder: {e}"))?;
    let (mut sbuf, mut mono) = (None, Vec::new());
    let mut p: Option<(Vec<Printer>, u32)> = None;
    let mut asked = 0.0;
    while let Some(rate) = next_decoded(&mut format, &mut dec, track.id, |d| { let rate = d.spec().rate; mono_of(d, &mut sbuf, &mut mono); rate })? {
        if Instant::now() > deadline { return Err("comparing took too long".into()); }
        let (pr, r) = p.get_or_insert_with(|| (speeds.iter().map(|s| Printer::new((rate as f64 * s).round() as u32, every)).collect(), rate));
        if *r != rate { return Err("the sample rate changes".into()); }
        for p in pr.iter_mut() { p.push_mono(&mono); }
        crate::cpushare::pace();
        let s = pr[0].out.seconds();
        if s >= max_s { break; }
        if s - asked >= 3.0 {
            asked = s;
            if !more(&pr[0].out) { break; }
        }
    }
    p.map(|(pr, _)| pr.into_iter().map(|p| p.out).collect()).ok_or_else(|| "empty audio".into())
}

/// Print of an official preview. Blocking.
pub fn reference(url: &str, timeout: Duration) -> Result<Print, String> { references(url, &[1.0], timeout)?.pop().ok_or_else(|| "no speed".into()) }

/// The same for each of `speeds`: the preview as if it was played that much faster, its pitch goes along.
pub fn references(url: &str, speeds: &[f64], timeout: Duration) -> Result<Vec<Print>, String> {
    if speeds.is_empty() { return Ok(Vec::new()); }
    let p = listen_at(open_url(url)?, 1, speeds, 60.0, Instant::now() + timeout, |_| true)?;
    if p.iter().any(|p| p.bits.len() < MIN_REF_PRINTS) { return Err("the preview is too short".into()); }
    Ok(p)
}

/// The prints of a preview (all of them), sorted by the place in the grid of an upload's prints that they fall on.
struct Combs { by_phase: Vec<Vec<u32>>, len: usize }

impl Combs {
    fn new(bits: &[u32]) -> Self {
        let n = bits.len() / EVERY;
        Self { by_phase: (0..EVERY).map(|p| bits.iter().skip(p).step_by(EVERY).take(n).copied().collect()).collect(), len: bits.len() }
    }
}

/// best place of `r` among the starts `from..` of `c`: (distance, start)
fn slide(r: &Combs, c: &Print, from: usize) -> Option<(f32, usize)> {
    debug_assert_eq!(c.every, EVERY);
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "popcnt")]
        unsafe fn fast(r: &Combs, c: &Print, from: usize) -> Option<(f32, usize)> { slide_any(r, c, from) }
        // SAFETY: the instruction is there
        if std::arch::is_x86_feature_detected!("popcnt") { return unsafe { fast(r, c, from) }; }
    }
    slide_any(r, c, from)
}

#[inline(always)]
fn slide_any(r: &Combs, c: &Print, from: usize) -> Option<(f32, usize)> {
    let n = r.by_phase[0].len();
    if n == 0 { return None; }
    let mut best: Option<(u32, usize)> = None;
    // plain loops: iterator adapters are compiled apart, without the instruction that `slide` asks for
    let mut o = from;
    while o + r.len <= c.len() {
        // the first print of the upload at or after the start `o`
        let k = o.div_ceil(EVERY);
        let (x, at) = (&r.by_phase[k * EVERY - o][..n], &c.bits[k..k + n]);
        let (mut d, mut i) = (0, 0);
        while i < n { d += (x[i] ^ at[i]).count_ones(); i += 1; }
        if best.is_none_or(|(b, _)| d < b) { best = Some((d, o)); }
        o += 1;
    }
    best.map(|(d, o)| (d as f32 / (n as f32 * 32.0), o))
}

fn band_levels(p: &Print, from_s: f64, len_s: f64) -> [f32; 4] {
    let mut sum = [1e-9f32; 4];
    let a = (from_s / p.meter_s).round() as usize;
    for b in p.bands.iter().skip(a).take((len_s / p.meter_s) as usize) { for i in 0..4 { sum[i] += b[i]; } }
    sum
}

/// `prints`: how many of the preview's were compared
fn matched(r: &Print, prints: usize, c: &Print, distance: f32, at: usize) -> Match {
    let (at_s, len_s) = (at as f64 * HOP as f64 / RATE, prints as f64 * HOP as f64 / RATE);
    let (a, b) = (band_levels(r, 0.0, len_s), band_levels(c, at_s, len_s));
    let db = |i: usize| (10.0 * ((b[i] / b[1]) / (a[i] / a[1])).log10()).clamp(-99.0, 99.0);
    Match { distance, at_s: at_s as f32, bass_db: db(0), presence_db: db(2), treble_db: db(3), top_khz: c.top_khz() }
}

/// prints of the start of the preview (8 s) that must show up by `give_up_s`, and how well
const START_PRINTS: usize = 8 * 86;
const START_DISTANCE: f32 = 0.38;

/// The first 12 s of the preview are enough for an upload that is very close there: that is a quarter less to read, and
/// on a slow server the difference between in time and too late. Measured on 255 uploads: 31 were that close, and none of
/// them turned out to be another recording. One upload was close at first (0.12) and went on differently.
const EARLY_PRINTS: usize = 12 * 86;
/// this part of `Limits::clear`
const EARLY_PART: f32 = 0.8;

/// How far to read an upload. Reading it all costs a download and a second of CPU time.
pub struct Limits<'a> {
    /// a match at least this close ends the search
    pub clear: f32,
    pub max_s: f64,
    /// the preview should have begun by then (seconds); if nothing like it has, the rest is not read
    pub give_up_s: f64,
    /// Some previews begin elsewhere in the song: after `give_up_s` or `max_s` pieces of the upload are heard, up to here, as
    /// `taste` does it. 0 = that is all.
    pub later_s: f64,
    /// The preview hardly begins earlier than this. Where only pieces of an upload are fetched it is looked for from here on
    /// first. 0 = nobody knows.
    pub likely_s: f64,
    pub deadline: Instant,
    /// set by the caller when the answer is no longer needed
    pub stop: &'a AtomicBool,
    /// where to listen first
    pub near: Option<Near>,
    /// decode little of an upload that is not it (see `taste`)
    pub light: bool,
    /// Asked before pieces of all the rest are fetched: does anybody know more by now?
    pub ask: Option<&'a (dyn Fn() -> Told + Sync)>,
}

/// What other uploads have told meanwhile, see `Limits::ask`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Told {
    Nothing,
    /// in one that is as long as this the preview begins here (seconds)
    Maybe(f64),
    /// and that one is the recording: where this one has something else, it is not
    Surely(f64),
}

/// A place in an MP3 file shortly before the preview most likely begins. Reading starts there: the rest is a download that
/// takes seconds on a slow server, and time to decode it.
#[derive(Clone, Copy, Debug)]
pub struct Near {
    pub from_s: f64,
    /// where that is in the file, about
    pub byte: u64,
    /// size of the whole file
    pub size: u64,
}

/// the same recording for sure, or an altered copy of it: no other place in the file will be closer
const HERE: f32 = 0.33;
/// how far off `Near::byte` may be, in seconds of audio
const NEAR_OFF_S: f64 = 5.0;

/// Looks for the preview in the audio of `url`. Blocking.
pub fn compare(r: &Print, url: &str, lim: &Limits) -> Result<Match, String> {
    if let Some(parts) = open_parts(url)? { return compare_parts(r, parts, lim); }
    let compare_from = if lim.light && r.seconds() >= TASTE_REF_S { taste } else { compare_from };
    let Some(n) = lim.near.filter(|n| n.from_s > 0.0 && n.byte > 0) else { return compare_from(r, open_url(url)?, lim) };
    let there = Limits { max_s: lim.max_s - n.from_s, give_up_s: lim.give_up_s - n.from_s, later_s: lim.later_s - n.from_s, near: None, ..*lim };
    let heard = open_mp3_at(url, n.byte, n.size).and_then(|src| compare_from(r, (src, Some("mp3".into())), &there));
    if lim.stop.load(Relaxed) { return Err("stopped".into()); }
    let rest = match heard {
        Ok(m) if m.distance <= HERE => return Ok(Match { at_s: m.at_s + n.from_s as f32, ..m }),
        // what begins later has been heard
        Ok(_) => Limits { give_up_s: lim.give_up_s.min(n.from_s + NEAR_OFF_S + 10.0), later_s: 0.0, near: None, ..*lim },
        Err(e) => {
            tracing::debug!("cannot listen to {url} from {:.0} s on: {e}", n.from_s);
            Limits { near: None, ..*lim }
        }
    };
    compare_from(r, open_url(url)?, &rest)
}

/// The best place of each of `refs` in the audio of `url`, which is read once. None: the audio is too short. Blocking.
pub fn compare_each<'a>(refs: impl Iterator<Item = &'a Print>, url: &str, max_s: f64, deadline: Instant, stop: &AtomicBool) -> Result<Vec<Option<Match>>, String> {
    let c = listen(open_url(url)?, EVERY, max_s, deadline, |_| !stop.load(Relaxed))?;
    if stop.load(Relaxed) { return Err("stopped".into()); }
    Ok(refs.map(|r| slide(&Combs::new(&r.bits), &c, 0).map(|(d, at)| matched(r, r.bits.len(), &c, d, at))).collect())
}

/// Most uploads that are heard are not the recording, and nearly all of the time goes into decoding them. So `taste` decodes
/// a few seconds here and there. The preview is so long that one of these pieces lies in it wherever it begins, and the piece
/// is looked for in the preview, not the other way round. Only what is like it there is heard as `compare_from` does it.
/// Measured with 374 uploads: a piece of a true copy differs in 0.11 at most, one of an upload that is only close in 0.35.
const TASTE_S: f64 = 4.0;
/// a preview shorter than this leaves too little room between two pieces
const TASTE_REF_S: f64 = 20.0;
/// Such a short piece says less than all of the preview: this only decides whether it is worth hearing more. One of eight
/// that are something else gets that far.
const TASTE_LIKE: f32 = 0.38;

/// The packets of an upload, from some time back to what was read last: what turns out to be worth hearing need not be fetched again.
struct Tape { format: Box<dyn FormatReader>, track_id: u32, base: TimeBase, kept: VecDeque<(f64, Packet)>, next: usize, keep_s: f64 }

impl Tape {
    /// the next packet and when it begins. None: the end
    fn next(&mut self) -> Result<Option<&(f64, Packet)>, String> {
        while self.next == self.kept.len() {
            let p = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
                Err(SymError::ResetRequired) => return Ok(None),
                Err(e) => return Err(format!("demux: {e}")),
            };
            if p.track_id() != self.track_id { continue; }
            let t = self.base.calc_time(p.ts());
            let t = t.seconds as f64 + t.frac;
            while self.kept.front().is_some_and(|(old, _)| *old < t - self.keep_s) { self.kept.pop_front(); self.next -= 1; }
            self.kept.push_back((t, p));
        }
        self.next += 1;
        Ok(self.kept.get(self.next - 1))
    }

    /// The packet that begins at `s` or later comes next. false: the upload ends before.
    fn go_to(&mut self, s: f64, lim: &Limits) -> Result<bool, String> {
        self.next = self.kept.partition_point(|(t, _)| *t < s);
        loop {
            in_time(lim)?;
            match self.next()? {
                None => return Ok(false),
                Some((t, _)) if *t >= s => { self.next -= 1; return Ok(true); }
                Some(_) => {}
            }
        }
    }

    /// Like `listen_at`, from the next packet on: the prints, and when they begin.
    fn listen(&mut self, dec: &mut Box<dyn Decoder>, speeds: &[f64], max_s: f64, lim: &Limits, mut more: impl FnMut(&Print) -> bool) -> Result<Option<(f64, Vec<Print>)>, String> {
        dec.reset();
        let (mut sbuf, mut mono, mut asked) = (None, Vec::new(), 0.0);
        let mut p: Option<(f64, Vec<Printer>, u32)> = None;
        while let Some((t, packet)) = self.next()? {
            in_time(lim)?;
            let rate = match dec.decode(packet) {
                Ok(d) => { let rate = d.spec().rate; mono_of(d, &mut sbuf, &mut mono); rate }
                Err(SymError::DecodeError(_)) => continue,
                Err(e) => return Err(format!("decode: {e}")),
            };
            let (_, pr, r) = p.get_or_insert_with(|| (*t, speeds.iter().map(|s| Printer::new((rate as f64 * s).round() as u32, EVERY)).collect(), rate));
            if *r != rate { return Err("the sample rate changes".into()); }
            for p in pr.iter_mut() { p.push_mono(&mono); }
            crate::cpushare::pace();
            let s = pr[0].out.seconds();
            if s >= max_s { break; }
            if s - asked >= 3.0 { asked = s; if !more(&pr[0].out) { break; } }
        }
        Ok(p.map(|(t, pr, _)| (t, pr.into_iter().map(|p| p.out).collect())))
    }
}

fn in_time(lim: &Limits) -> Result<(), String> {
    if lim.stop.load(Relaxed) { return Err("stopped".into()); }
    if Instant::now() > lim.deadline { return Err("comparing took too long".into()); }
    Ok(())
}

/// where in the preview (all prints) a piece of an upload (every so many) fits best: (distance, print of the preview)
fn place_in(r: &Print, piece: &Print) -> Option<(f32, usize)> {
    let n = piece.bits.len();
    let last = r.bits.len().checked_sub(n * piece.every).filter(|_| n > 0)?;
    (0..=last).map(|o| (piece.bits.iter().zip(r.bits[o..].iter().step_by(piece.every)).map(|(a, b)| (a ^ b).count_ones()).sum::<u32>(), o))
        .min().map(|(d, o)| (d as f32 / (n as f32 * 32.0), o))
}

/// `compare_from` with a fifth of the decoding, for an upload that is not the recording.
fn taste(r: &Print, src: Source, lim: &Limits) -> Result<Match, String> { taste_at(r, &mut Whole::open(src, r.seconds() + TASTE_S + 3.0)?, &[1.0], lim).map(|(m, _)| m) }

/// An upload whose speed was changed: played at one of `speeds` (in order, evenly spaced) it is the recording. The answer
/// says at which. `lim` and the answer count the time as it is then. Blocking.
/// `compare_each` needs a print of the preview for every speed. Here the pieces of the upload are brought to the speed of
/// the preview, whose print is there.
pub fn compare_at_speeds(r: &Print, url: &str, speeds: &[f64], lim: &Limits) -> Result<(Match, f64), String> {
    match open_parts(url)? {
        Some(parts) => taste_at(r, &mut Pieces { parts, now: None }, speeds, lim),
        None => taste_at(r, &mut Whole::open(open_url(url)?, (r.seconds() + TASTE_S + 3.0) * middle(speeds))?, speeds, lim),
    }
}

/// is the preview long enough for `compare_at_speeds`?
pub fn long_enough(r: &Print) -> bool { r.seconds() >= TASTE_REF_S }

fn middle(speeds: &[f64]) -> f64 { speeds.get(speeds.len() / 2).copied().unwrap_or(1.0) }

fn taste_at(r: &Print, up: &mut impl Upload, speeds: &[f64], lim: &Limits) -> Result<(Match, f64), String> {
    if speeds.is_empty() { return Err("no speed".into()); }
    let latest = (lim.max_s - r.seconds() - 2.0).min(lim.give_up_s - 10.0).max(lim.later_s - r.seconds() - 2.0);
    pieces(r, up, speeds, &[0.0..latest], lim)
}

/// Where the audio comes from: all of it in order, or what is asked for.
trait Upload {
    /// a place at `at` or a little before it where `len` seconds are easier to get
    fn handy(&self, at: f64, _len: f64) -> f64 { at }
    /// `len` seconds from there on will be asked for
    fn expect(&self, _at: f64, _len: f64) {}
    /// Goes there: `len` seconds will be listened to. None: the upload ends before. Else what the times on the tape begin at.
    fn go_to(&mut self, at: f64, len: f64, lim: &Limits) -> Result<Option<(&mut Reel, f64)>, String>;
}

struct Reel { tape: Tape, dec: Box<dyn Decoder> }

/// It is read from one end to the other.
struct Whole(Reel);

impl Whole {
    /// `keep_s`: how far back one may go
    fn open(src: Source, keep_s: f64) -> Result<Self, String> { let (tape, dec) = tape_of(src, keep_s)?; Ok(Self(Reel { tape, dec })) }
}

impl Upload for Whole {
    fn go_to(&mut self, at: f64, _len: f64, lim: &Limits) -> Result<Option<(&mut Reel, f64)>, String> { Ok(self.0.tape.go_to(at, lim)?.then_some((&mut self.0, 0.0))) }
}

/// Only what is needed of it is fetched, much of that at the same time.
struct Pieces { parts: Parts, now: Option<Reel> }

impl Upload for Pieces {
    fn handy(&self, at: f64, len: f64) -> f64 { self.parts.handy(at, len) }
    fn expect(&self, at: f64, len: f64) { self.parts.expect(at, at + len); }
    fn go_to(&mut self, at: f64, len: f64, lim: &Limits) -> Result<Option<(&mut Reel, f64)>, String> {
        in_time(lim)?;
        let Some((begins, audio)) = self.parts.get(at, at + len, at + len) else { return Ok(None) };
        let (mut tape, dec) = tape_of((Box::new(ReadOnlySource::new(audio)), Some(self.parts.ext.into())), 1.0)?;
        if !tape.go_to(at - begins, lim)? { return Ok(None); }
        Ok(Some((self.now.insert(Reel { tape, dec }), begins)))
    }
}

/// An upload whose pieces can be fetched in any order. Nearly all of the time goes into waiting for the server: so first
/// what probably has the preview, and then a few seconds here and there of all the rest, always many pieces at once.
/// Measured with 57 uploads: reading them from the start took 1.7 s each, 0.2 s of it to compute.
fn compare_parts(r: &Print, parts: Parts, lim: &Limits) -> Result<Match, String> {
    let (ref_s, ends) = (r.seconds(), parts.seconds());
    let mut up = Pieces { parts, now: None };
    if lim.light && ref_s >= TASTE_REF_S { return taste_at(r, &mut up, &[1.0], lim).map(|(m, _)| m); }
    // the latest start that is asked for
    let latest = lim.later_s.max(lim.max_s.min(lim.give_up_s - 10.0 + ref_s)).min(ends) - ref_s;
    let closer = |a: Option<Match>, b: Option<Match>| [a, b].into_iter().flatten().min_by(|a, b| a.distance.total_cmp(&b.distance));
    let (mut best, mut rest) = (None, vec![0.0..latest]);
    if lim.likely_s > 0.0 && lim.likely_s + ref_s < ends {
        let (m, tried) = window(r, &up.parts, lim.likely_s, lim.give_up_s, lim.max_s, lim)?;
        if let Some(m) = m.filter(|m| m.distance <= HERE) { return Ok(m); }
        (best, rest) = (m, vec![0.0..tried.start, tried.end..latest]);
        let place = match lim.ask.map_or(Told::Nothing, |ask| ask()) { Told::Nothing => None, Told::Maybe(s) => Some((s, false)), Told::Surely(s) => Some((s, true)) };
        if let Some((s, sure)) = place {
            if !tried.contains(&s) {
                let (m, _) = window(r, &up.parts, (s - AROUND_S).max(0.0), s + AROUND_S + START_PRINTS as f64 * HOP as f64 / RATE, s + AROUND_S + ref_s, lim)?;
                best = closer(best, m);
            }
            if let Some(m) = best.filter(|m| sure || m.distance <= HERE) { return Ok(m); }
        }
    }
    let (m, _) = pieces(r, &mut up, &[1.0], &rest, lim)?;
    closer(best, Some(m)).ok_or_else(|| "the preview is not in it".into())
}

/// so much earlier or later it may begin in another upload of the same length
const AROUND_S: f64 = 6.0;

/// Hears an upload from `from` to `max_s`, and only to `give_up_s` when nothing like the preview has begun by then. The best
/// place, and which starts were tried.
fn window(r: &Print, parts: &Parts, from: f64, give_up_s: f64, max_s: f64, lim: &Limits) -> Result<(Option<Match>, std::ops::Range<f64>), String> {
    in_time(lim)?;
    let max_s = max_s.min(parts.seconds());
    let Some((begins, audio)) = parts.get(from, give_up_s.min(max_s), max_s) else { return Ok((None, from..from)) };
    let (mut tape, mut dec) = tape_of((Box::new(ReadOnlySource::new(audio)), Some(parts.ext.into())), 1.0)?;
    let there = Limits { max_s: max_s - begins, give_up_s: give_up_s - begins, ..*lim };
    let (mut looking, mut all) = (Looking::new(r), false);
    let heard = tape.listen(&mut dec, &[1.0], there.max_s, lim, |c| {
        let on = looking.look(c, &there);
        // it begins like the preview: now the rest of it, at once
        if on && looking.started && !all { all = true; parts.expect(give_up_s, max_s); }
        on
    })?;
    let Some(c) = heard.and_then(|(_, mut c)| c.pop()) else { return Ok((None, from..from)) };
    looking.look(&c, &there);
    // all of the preview was looked for, or only its start
    let tried = begins + (c.seconds() - if looking.started { r.seconds() } else { START_PRINTS as f64 * HOP as f64 / RATE }).max(0.0);
    Ok((looking.found(&c).map(|m| Match { at_s: m.at_s + begins as f32, ..m }), begins..tried))
}

fn tape_of((src, ext): Source, keep_s: f64) -> Result<(Tape, Box<dyn Decoder>), String> {
    let mut hint = Hint::new();
    if let Some(e) = ext { hint.with_extension(&e); }
    let format = symphonia::default::get_probe()
        .format(&hint, MediaSourceStream::new(src, Default::default()), &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| format!("probe: {e}"))?.format;
    let track = format.tracks().iter().find(|t| t.codec_params.codec != CODEC_TYPE_NULL).ok_or("no audio track")?.clone();
    if track.codec_params.codec == CODEC_TYPE_OPUS { return Err("Opus sources are not compared".into()); }
    let dec = symphonia::default::get_codecs().make(&track.codec_params, &DecoderOptions::default()).map_err(|e| format!("decoder: {e}"))?;
    let base = track.codec_params.time_base.or(track.codec_params.sample_rate.map(|r| TimeBase::new(1, r))).ok_or("no time base")?;
    Ok((Tape { format, track_id: track.id, base, kept: VecDeque::new(), next: 0, keep_s }, dec))
}

/// Looks for a preview that begins within one of `starts` (seconds) by hearing pieces of the upload.
fn pieces(r: &Print, up: &mut impl Upload, speeds: &[f64], starts: &[std::ops::Range<f64>], lim: &Limits) -> Result<(Match, f64), String> {
    // in so short a piece a speed right beside the true one is as good
    let some: Vec<f64> = speeds.iter().copied().step_by(2).collect();
    let (ref_s, usual) = (r.seconds(), middle(speeds));
    // a piece lies in the preview if that begins at most `step` before it
    let step = ref_s - TASTE_S - 1.0;
    let mut places = Vec::new();
    for s in starts {
        let mut from = s.start;
        while from <= s.end {
            // (a short preview leaves no room to choose)
            let handy = up.handy((from + step) * usual, TASTE_S * usual) / usual;
            from = if handy > from + 2.0 { handy } else { from + step };
            places.push(from * usual);
        }
    }
    for p in &places { up.expect(*p, TASTE_S * usual); }
    let mut best = (Match { distance: 0.5, at_s: 0.0, bass_db: 0.0, presence_db: 0.0, treble_db: 0.0, top_khz: 0 }, usual);
    for at in places {
        let Some((reel, begins)) = up.go_to(at, TASTE_S * usual, lim)? else { continue };
        let Some((t, pieces)) = reel.tape.listen(&mut reel.dec, &some, TASTE_S - WIN as f64 / RATE, lim, |_| true)? else { continue };
        let like = pieces.iter().enumerate().filter_map(|(k, p)| place_in(r, p).map(|(d, o)| (d, o, k))).min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, o, k)) = like.filter(|(d, _, _)| *d < TASTE_LIKE) {
            let from = (begins + t - o as f64 * HOP as f64 / RATE * some[k] - 1.0).max(0.0);
            let near = &speeds[(2 * k).saturating_sub(1)..(2 * k + 2).min(speeds.len())];
            let (mut looking, all) = (Looking::new(r), Limits { give_up_s: f64::MAX, near: None, ..*lim });
            let Some((reel, begins)) = up.go_to(from, (ref_s + 3.0) * usual, lim)? else { continue };
            // the first of several speeds does not speak for the others
            if let Some((t, prints)) = reel.tape.listen(&mut reel.dec, near, ref_s + 2.5, lim, |c| near.len() > 1 || looking.look(c, &all))? {
                for (c, speed) in prints.iter().zip(near) {
                    if near.len() > 1 { looking = Looking::new(r); }
                    looking.look(c, &all);
                    if let Some(m) = looking.found(c).filter(|m| m.distance < best.0.distance) { best = (Match { at_s: m.at_s + ((begins + t) / speed) as f32, ..m }, *speed); }
                }
            }
            if best.0.distance <= HERE { break; }
        }
    }
    Ok(best)
}

fn compare_from(r: &Print, src: Source, lim: &Limits) -> Result<Match, String> {
    let mut looking = Looking::new(r);
    if lim.later_s <= lim.max_s.min(lim.give_up_s) {
        let c = listen(src, EVERY, lim.max_s, lim.deadline, |c| looking.look(c, lim))?;
        looking.look(&c, lim);
        return looking.found(&c).ok_or_else(|| "the preview is not in it".into());
    }
    let mut up = Whole::open(src, r.seconds() + TASTE_S + 3.0)?;
    let (_, mut heard) = up.0.tape.listen(&mut up.0.dec, &[1.0], lim.max_s, lim, |c| looking.look(c, lim))?.ok_or("empty audio")?;
    let c = heard.pop().ok_or("empty audio")?;
    looking.look(&c, lim);
    let first = looking.found(&c);
    if let Some(m) = first.filter(|m| m.distance <= HERE) { return Ok(m); }
    // all of the preview was looked for up to here, or only its start
    let tried = (c.seconds() - if looking.started { r.seconds() } else { START_PRINTS as f64 * HOP as f64 / RATE }).max(0.0);
    let (rest, _) = pieces(r, &mut up, &[1.0], &[tried..lim.later_s - r.seconds()], lim)?;
    Ok(first.filter(|m| m.distance <= rest.distance).unwrap_or(rest))
}

/// The best place so far of the preview's first prints in an upload that is still being read.
struct Place { combs: Combs, best: Option<(f32, usize)>, next: usize }

impl Place {
    fn new(r: &Print, prints: usize) -> Self { Self { combs: Combs::new(&r.bits[..prints.min(r.bits.len())]), best: None, next: 0 } }

    /// tries the starts that have become possible
    fn slide(&mut self, c: &Print) {
        if let Some((d, o)) = slide(&self.combs, c, self.next) {
            self.next = c.len() - self.combs.len + 1;
            if self.best.is_none_or(|(b, _)| d < b) { self.best = Some((d, o)); }
        }
    }

    /// At least this close? Near the end of what was read it may still get better with the next bits: not yet.
    fn within(&self, limit: f32) -> bool { self.best.is_some_and(|(d, o)| d < limit && self.next >= o + 90) }
}

struct Looking<'a> { r: &'a Print, whole: Place, start: Place, early: Place, started: bool, is_early: bool }

impl<'a> Looking<'a> {
    fn new(r: &'a Print) -> Self {
        Self { r, whole: Place::new(r, usize::MAX), start: Place::new(r, START_PRINTS), early: Place::new(r, EARLY_PRINTS), started: false, is_early: false }
    }

    /// true: read on
    fn look(&mut self, c: &Print, lim: &Limits) -> bool {
        if self.is_early || lim.stop.load(Relaxed) { return false; }
        if !self.started && c.seconds() >= lim.give_up_s {
            self.start.slide(c);
            self.started = self.start.best.is_some_and(|(d, _)| d < START_DISTANCE);
            if !self.started { return false; }
        }
        self.early.slide(c);
        self.whole.slide(c);
        self.is_early = !self.whole.within(lim.clear) && self.early.within(lim.clear * EARLY_PART);
        !self.is_early && !self.whole.within(lim.clear)
    }

    fn found(&self, c: &Print) -> Option<Match> {
        let p = if self.is_early { &self.early } else { &self.whole };
        p.best.map(|(d, o)| matched(self.r, p.combs.len, c, d, o))
    }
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

    fn print(x: &[f32], rate: u32, every: usize) -> Print {
        let mut p = Printer::new(rate, every);
        // odd block sizes, two equal channels
        for b in x.chunks(1153) { p.push(&b.iter().flat_map(|v| [*v, *v]).collect::<Vec<_>>(), 2); }
        p.out
    }

    fn against(preview: &Print, upload: &[f32], rate: u32) -> Match {
        let c = print(upload, rate, EVERY);
        let (d, at) = slide(&Combs::new(&preview.bits), &c, 0).unwrap();
        matched(preview, preview.bits.len(), &c, d, at)
    }

    #[test]
    fn how_high_an_upload_goes_is_measured() {
        // noise, a little of it above a limit
        let print = |rate: u32, limit_khz: usize| {
            let mut p = Printer::new(rate, 1);
            p.air_edges = air_edges(rate);
            let mut seed = 1u32;
            let mut plan = realfft::RealFftPlanner::<f32>::new();
            let (to, back) = (plan.plan_fft_forward(65_536), plan.plan_fft_inverse(65_536));
            for _ in 0..3 {
                let mut x: Vec<f32> = (0..65_536).map(|_| { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; seed as f32 / u32::MAX as f32 - 0.5 }).collect();
                let mut f = to.make_output_vec();
                to.process(&mut x, &mut f).unwrap();
                for c in f.iter_mut().skip(limit_khz * 1000 * 65_536 / rate as usize) { *c *= 1e-4; }
                back.process(&mut f, &mut x).unwrap();
                p.push(&x.iter().map(|v| v / 65_536.0).collect::<Vec<_>>(), 1);
            }
            p.out.top_khz()
        };
        assert_eq!([(44_100, 16), (44_100, 19), (44_100, 22), (48_000, 17), (96_000, 40)].map(|(r, l)| print(r, l)), [16, 19, 20, 17, 20]);
        assert_eq!((print(44_100, 12), print(32_000, 16)), (14, 16), "no higher than the sample rate allows");
        assert_eq!(Printer::new(44_100, 1).out.top_khz(), 0, "not measured outside of the max mode");
    }

    #[test]
    fn a_copy_is_found_at_its_place_and_other_audio_is_not() {
        let song = tune(7, 60.0, 44_100, 1.0, 0.5);
        let preview = print(&song[44_100 * 20..44_100 * 35], 44_100, 1);
        let m = against(&preview, &song, 44_100);
        assert!(m.distance < 0.1 && (m.at_s - 20.0).abs() < 0.1, "{m:?}");
        assert!(m.bass_db.abs() < 1.0 && m.treble_db.abs() < 1.0, "{m:?}");
        let m = against(&preview, &tune(7, 60.0, 48_000, 1.0, 0.5), 48_000);
        assert!(m.distance < 0.15 && (m.at_s - 20.0).abs() < 0.1, "another sample rate: {m:?}");
        assert!(against(&preview, &tune(8, 60.0, 44_100, 1.0, 0.5), 44_100).distance > 0.35, "another song");
        assert!(against(&preview, &tune(7, 60.0, 44_100, 1.06, 0.5), 44_100).distance > 0.25, "a semitone higher");
    }

    #[test]
    fn a_slowed_copy_is_found_at_its_speed_only() {
        // 22_050 values per second played as 44_100: twice as fast. Here a tenth slower: the same values, said to be at another rate.
        let song = tune(7, 60.0, 44_100, 1.0, 0.5);
        let slowed = print(&song, (44_100.0f64 * 0.9).round() as u32, EVERY);
        let preview = |speed: f64| print(&song[44_100 * 20..44_100 * 40], (44_100.0 * speed).round() as u32, 1);
        let at = |speed: f64| { let r = preview(speed); let (d, at) = slide(&Combs::new(&r.bits), &slowed, 0).unwrap(); matched(&r, r.bits.len(), &slowed, d, at) };
        let m = at(0.9);
        assert!(m.distance < 0.05 && (m.at_s - 20.0 / 0.9).abs() < 0.1 && m.bass_db.abs() < 1.0 && m.treble_db.abs() < 1.0, "{m:?}");
        assert!(at(0.9 * 1.00125).distance < 0.15, "half a step of the search beside it");
        assert!(at(1.0).distance > 0.25 && at(0.95).distance > 0.25);
    }

    #[test]
    fn both_ways_to_one_channel_give_the_same_bits() {
        use symphonia::core::audio::{AsAudioBufferRef, AudioBuffer, Channels, Signal, SignalSpec};
        let mut seed = 7u32;
        let mut noise = || { seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); (seed as i32) as f32 / 1.5e9 };
        for (ch, used) in [(Channels::FRONT_LEFT, 1), (Channels::FRONT_LEFT | Channels::FRONT_RIGHT, 2), (Channels::FRONT_LEFT | Channels::FRONT_RIGHT | Channels::FRONT_CENTRE, 2)] {
            let mut b = AudioBuffer::<f32>::new(1152, SignalSpec::new(44_100, ch));
            b.render_reserved(Some(1111));
            for c in 0..ch.count() { for v in b.chan_mut(c) { *v = noise(); } }
            let (mut sbuf, mut a, mut z) = (None, Vec::new(), Vec::new());
            mono_of(b.as_audio_buffer_ref(), &mut sbuf, &mut a);
            mix(interleaved(b.as_audio_buffer_ref(), &mut sbuf), ch.count(), &mut z);
            // as it was before there were two ways
            let old: Vec<f32> = interleaved(b.as_audio_buffer_ref(), &mut sbuf).chunks_exact(ch.count()).map(|f| f[..used].iter().sum::<f32>() / used as f32).collect();
            assert!(a.len() == 1111 && a == z && a == old, "{} channels", ch.count());
        }
    }

    #[test]
    fn a_very_close_upload_need_not_be_read_to_the_end_of_the_preview() {
        let song = tune(7, 60.0, 44_100, 1.0, 0.5);
        let preview = print(&song[44_100 * 15..44_100 * 45], 44_100, 1);
        let stop = AtomicBool::new(false);
        let lim = Limits { clear: 0.10, max_s: 60.0, give_up_s: f64::MAX, later_s: 0.0, likely_s: 0.0, deadline: Instant::now(), stop: &stop, near: None, light: false, ask: None };
        // seconds of audio until the answer is there, and the answer
        let read = |upload: &[f32]| {
            let mut l = Looking::new(&preview);
            let mut p = Printer::new(44_100, EVERY);
            for (i, b) in upload.chunks(44_100).enumerate() {
                p.push(b, 1);
                if !l.look(&p.out, &lim) { return (i + 1, l.found(&p.out)); }
            }
            (99, l.found(&p.out))
        };
        let (s, m) = read(&song);
        let m = m.unwrap();
        assert!((28..=31).contains(&s) && m.distance < 0.08 && (m.at_s - 15.0).abs() < 0.1 && m.bass_db.abs() < 1.0, "{s} s: {m:?}");
        // the same start, then another song: the first 12 s alone would do, a start of 11 s does not
        let other = tune(8, 60.0, 44_100, 1.0, 0.5);
        let (s, m) = read(&[&song[..44_100 * 24], &other[..44_100 * 36]].concat());
        assert!(s == 99 && m.unwrap().distance > 0.25, "{s} s: {m:?}");
        assert_eq!(read(&other).0, 99);
    }

    /// AAC in segments of about ten seconds, as SoundCloud has it: what each holds, and how long it is
    fn segments_of(x: &[f32], rate: usize) -> Vec<(Vec<u8>, f64)> {
        use std::{io::Write, process::{Command, Stdio}};
        let mut f = Command::new("ffmpeg").args(["-v", "error", "-f", "s16le", "-ar", &rate.to_string(), "-ac", "1", "-i", "-", "-c:a", "aac", "-b:a", "96k", "-f", "adts", "-"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (mut to, pcm) = (f.stdin.take().unwrap(), x.iter().flat_map(|v| ((v * 9_000.0) as i16).to_le_bytes()).collect::<Vec<u8>>());
        let feeding = std::thread::spawn(move || to.write_all(&pcm).unwrap());
        let aac = f.wait_with_output().unwrap().stdout;
        feeding.join().unwrap();
        let (mut frames, mut i) = (Vec::new(), 0);
        while i + 7 <= aac.len() {
            let n = (aac[i + 3] as usize & 3) << 11 | (aac[i + 4] as usize) << 3 | aac[i + 5] as usize >> 5;
            frames.push(&aac[i..i + n]);
            i += n;
        }
        frames.chunks(10 * rate / 1024).map(|c| (c.concat(), c.len() as f64 * 1024.0 / rate as f64)).collect()
    }

    #[test]
    fn only_the_needed_pieces_of_an_upload_are_fetched() {
        const RATE: usize = 22_050;
        if !crate::hifi::capabilities().ffmpeg { eprintln!("no ffmpeg here: not tested"); return; }
        let (song, other) = (tune(7, 170.0, RATE as u32, 1.0, 0.5), tune(8, 170.0, RATE as u32, 1.0, 0.5));
        type Asked = Arc<std::sync::Mutex<std::collections::BTreeSet<usize>>>;
        let (song_segs, other_segs) = (segments_of(&song, RATE), segments_of(&other, RATE));
        // each comparison has a server of its own
        let serve = |segs: Vec<(Vec<u8>, f64)>| {
            let (l, asked) = (std::net::TcpListener::bind("127.0.0.1:0").unwrap(), Asked::default());
            let (port, a) = (l.local_addr().unwrap().port(), asked.clone());
            std::thread::spawn(move || for s in l.incoming() {
                let (mut s, mut head) = (s.unwrap(), [0; 2048]);
                let got = std::io::Read::read(&mut s, &mut head).unwrap();
                let body = match String::from_utf8_lossy(&head[..got]).split(['/', ' ']).nth(2).and_then(|p| p.parse::<usize>().ok()) {
                    Some(i) => { a.lock().unwrap().insert(i); segs[i].0.clone() }
                    None => (segs.iter().enumerate().map(|(i, s)| format!("#EXTINF:{:.6},\n{i}\n", s.1)).collect::<String>() + "#EXT-X-ENDLIST\n").into_bytes(),
                };
                let _ = std::io::Write::write_all(&mut s, &[format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes(), &body].concat());
            });
            (format!("http://127.0.0.1:{port}/list"), asked)
        };
        let stop = AtomicBool::new(false);
        // as `soundcheck` asks for a preview of Deezer
        let lim = Limits { clear: 0.10, max_s: 80.0, give_up_s: 58.0, later_s: 900.0, likely_s: 42.0, deadline: Instant::now() + Duration::from_secs(120), stop: &stop, near: None, light: false, ask: None };
        let hear = |segs: &[(Vec<u8>, f64)], at: usize, s: usize, lim: &Limits| {
            let (url, asked) = serve(segs.to_vec());
            let r = compare_parts(&print(&song[at * RATE..(at + s) * RATE], RATE as u32, 1), Parts::open(crate::sources::soundcloud::agent(), &url, "aac").unwrap(), lim);
            let asked: Vec<usize> = asked.lock().unwrap().iter().copied().collect();
            (r, asked)
        };
        let found = |at: usize, len: usize, lim: &Limits| {
            let (m, asked) = hear(&song_segs, at, len, lim);
            let m = m.unwrap();
            assert!(m.distance < 0.15 && (m.at_s - at as f32).abs() < 0.15, "{at} {len}: {m:?}");
            asked
        };
        let usual = Limits { later_s: 0.0, ..lim };
        std::thread::scope(|s| {
            s.spawn(|| assert_eq!(found(48, 30, &lim), [4, 5, 6, 7, 8], "nothing else of it is needed"));
            // before the usual place, late, at the very end; a short preview; one that is decoded as little as possible
            for (at, len, light) in [(14, 30, false), (139, 30, false), (121, 18, false), (48, 30, true), (110, 30, true)] { let (lim, found) = (Limits { light, ..lim }, &found); s.spawn(move || found(at, len, &lim)); }
            s.spawn(|| {
                let (m, asked) = hear(&other_segs, 48, 30, &lim);
                assert!(m.unwrap().distance > HERE);
                assert!(asked.len() <= 11, "even of another song not all is fetched: {asked:?}");
            });
            // when only the usual place counts, one that begins earlier is still found, but not one that begins late
            s.spawn(|| found(14, 30, &usual));
            s.spawn(|| assert!(hear(&song_segs, 120, 30, &usual).0.unwrap().distance > HERE));
            // nobody knows where it begins
            s.spawn(|| found(75, 30, &Limits { max_s: 900.0, give_up_s: f64::MAX, likely_s: 0.0, ..lim }));
        });
        stop.store(true, Relaxed);
        assert!(hear(&song_segs, 48, 30, &lim).0.is_err());
    }

    #[test]
    fn a_few_tastes_find_the_preview_wherever_it_begins() {
        const RATE: usize = 22_050;
        let wav = |x: &[f32]| -> Source {
            let n = x.len() as u32 * 2;
            let mut w = [&b"RIFF"[..], &(36 + n).to_le_bytes(), b"WAVEfmt ", &16u32.to_le_bytes(), &[1, 0, 1, 0], &(RATE as u32).to_le_bytes(), &(RATE as u32 * 2).to_le_bytes(), &[2, 0, 16, 0], b"data", &n.to_le_bytes()].concat();
            w.extend(x.iter().flat_map(|v| ((v * 9_000.0) as i16).to_le_bytes()));
            (Box::new(std::io::Cursor::new(w)), Some("wav".into()))
        };
        let (song, other) = (tune(7, 100.0, RATE as u32, 1.0, 0.5), tune(8, 100.0, RATE as u32, 1.0, 0.5));
        let stop = AtomicBool::new(false);
        // a preview that begins within 65 s, as `soundcheck` asks for one of Deezer
        let lim = Limits { clear: 0.10, max_s: 97.0, give_up_s: 75.0, later_s: 0.0, likely_s: 0.0, deadline: Instant::now() + Duration::from_secs(60), stop: &stop, near: None, light: true, ask: None };
        for at in [0.0, 22.8, 48.0, 65.0] {
            let from = (at * RATE as f64) as usize;
            let preview = print(&song[from..from + 30 * RATE], RATE as u32, 1);
            let m = taste(&preview, wav(&song), &lim).unwrap();
            assert!(m.distance < 0.1 && (m.at_s - at as f32).abs() < 0.1, "{at}: {m:?}");
            assert!(m.bass_db.abs() < 1.0 && m.treble_db.abs() < 1.0, "{at}: {m:?}");
            if at == 48.0 {
                assert!(taste(&preview, wav(&other), &lim).unwrap().distance > NEVER);
                // an upload that ends soon, and one that has only the end of the preview
                assert!(taste(&preview, wav(&song[..20 * RATE]), &lim).unwrap().distance > NEVER);
                assert!(taste(&preview, wav(&[&other[..60 * RATE], &song[60 * RATE..]].concat()), &lim).unwrap().distance > 0.15);
            }
        }
        const NEVER: f32 = 0.33;
        // one that begins late in the song: only when all of the upload may be heard, and in both ways
        let long = tune(9, 140.0, RATE as u32, 1.0, 0.5);
        let preview = print(&long[101 * RATE..131 * RATE], RATE as u32, 1);
        for how in [taste, compare_from] {
            let lim = Limits { deadline: Instant::now() + Duration::from_secs(60), ..lim };
            assert!(how(&preview, wav(&long), &lim).unwrap().distance > NEVER);
            let m = how(&preview, wav(&long), &Limits { later_s: 900.0, ..lim }).unwrap();
            assert!(m.distance < 0.1 && (m.at_s - 101.0).abs() < 0.1, "{m:?}");
        }
        stop.store(true, Relaxed);
        assert!(taste(&print(&song[..30 * RATE], RATE as u32, 1), wav(&song), &lim).is_err());
    }

    #[test]
    fn the_speed_of_an_upload_is_found_without_other_prints_of_the_preview() {
        const RATE: usize = 22_050;
        let (song, other) = (tune(7, 100.0, RATE as u32, 1.0, 0.5), tune(8, 100.0, RATE as u32, 1.0, 0.5));
        // played `v` times as fast
        let faster = |x: &[f32], v: f64| -> Source {
            let y: Vec<f32> = (0..((x.len() - 1) as f64 / v) as usize).map(|i| { let p = i as f64 * v; let (k, f) = (p as usize, p.fract() as f32); x[k] * (1.0 - f) + x[k + 1] * f }).collect();
            let n = y.len() as u32 * 2;
            let mut w = [&b"RIFF"[..], &(36 + n).to_le_bytes(), b"WAVEfmt ", &16u32.to_le_bytes(), &[1, 0, 1, 0], &(RATE as u32).to_le_bytes(), &(RATE as u32 * 2).to_le_bytes(), &[2, 0, 16, 0], b"data", &n.to_le_bytes()].concat();
            w.extend(y.iter().flat_map(|v| ((v * 9_000.0) as i16).to_le_bytes()));
            (Box::new(std::io::Cursor::new(w)), Some("wav".into()))
        };
        let preview = print(&song[RATE * 48..RATE * 78], RATE as u32, 1);
        let stop = AtomicBool::new(false);
        let lim = Limits { clear: 0.10, max_s: 81.0, give_up_s: f64::MAX, later_s: 0.0, likely_s: 0.0, deadline: Instant::now() + Duration::from_secs(60), stop: &stop, near: None, light: true, ask: None };
        for (v, off) in [(1.25, 0.0), (0.85, 0.004), (0.8, -0.0075)] {
            // the length of the upload tells its speed, a little wrong
            let speeds: Vec<f64> = (-4..=4).map(|k| (1.0 + off) / v * (1.0 + k as f64 * 0.0025)).collect();
            let (m, speed) = taste_at(&preview, &mut Whole::open(faster(&song, v), 60.0).unwrap(), &speeds, &lim).unwrap();
            assert!(m.distance < 0.15 && (speed * v - 1.0).abs() < 0.002 && (m.at_s - 48.0).abs() < 0.5, "{v}: {speed} {m:?}");
            assert!(m.bass_db.abs() < 1.0, "{v}: {m:?}");
            assert!(taste_at(&preview, &mut Whole::open(faster(&other, v), 60.0).unwrap(), &speeds, &lim).unwrap().0.distance > 0.33);
        }
    }

    #[test]
    fn missing_bass_is_measured() {
        let song = tune(7, 40.0, 44_100, 1.0, 0.5);
        let preview = print(&song[44_100 * 10..44_100 * 25], 44_100, 1);
        let m = against(&preview, &tune(7, 40.0, 44_100, 1.0, 0.005), 44_100);
        assert!(m.distance < 0.1 && m.bass_db < -20.0 && m.treble_db.abs() < 1.0, "{m:?}");
    }

    #[test]
    fn an_upload_has_the_same_prints_but_fewer() {
        let song = tune(9, 12.0, 44_100, 1.0, 0.5);
        let (all, some) = (print(&song, 44_100, 1), print(&song, 44_100, EVERY));
        assert_eq!(some.bits, all.bits.iter().step_by(EVERY).copied().collect::<Vec<_>>());
        assert_eq!(some.bands, all.bands);
        assert!((some.seconds() - all.seconds()).abs() < 0.1);
    }

    #[test]
    fn every_start_is_tried() {
        let all: Vec<u32> = (0..400u32).map(|i| i.wrapping_mul(2_654_435_761)).collect();
        let c = Print { bits: all.iter().step_by(EVERY).copied().collect(), every: EVERY, ..Default::default() };
        for at in (0..=300).chain([333]) { assert_eq!(slide(&Combs::new(&all[at..at + 67]), &c, 0), Some((0.0, at)), "{at}"); }
        assert_eq!(slide(&Combs::new(&all[333..400]), &c, 334), None);
    }

    #[test]
    fn too_little_audio_gives_no_place() {
        let c = |n: u32| Print { bits: (0..n).collect(), every: EVERY, ..Default::default() };
        let r = |n: u32| Combs::new(&(0..n).collect::<Vec<_>>());
        assert_eq!(slide(&r(17), &c(2), 0), None);
        assert_eq!(slide(&r(0), &c(2), 0), None);
        assert_eq!(slide(&r(7), &c(2), 0), None, "less than one print of the upload");
        assert_eq!(slide(&r(16), &c(3), 9), None);
        assert!(slide(&r(16), &c(3), 8).is_some());
    }
}
