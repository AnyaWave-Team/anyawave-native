//! 44.1 kHz -> 48 kHz, the one conversion nearly every song needs (MP3 and AAC are 44.1 kHz, Discord wants 48).
//!
//! 48000 / 44100 = 160 / 147: 160 short filters, one for each place an output sample can have between two input samples.
//! What comes out goes to Opus, which keeps nothing above 20 kHz. So only what lands below 20 kHz has to be right, and
//! 32 values per sample are enough for that: flat to 20 kHz, and whatever would fold back below 20 kHz is 90 dB down.
//! The light mode's encoder writes only the loudness of what is above 15.6 kHz: there 16 values do, flat to 16.5 kHz, and
//! what would fold back below 15.6 kHz is 80 dB down.
//! The max mode has CPU time for 96 values: flat to 20 kHz, and nothing at all folds back, wherever it lands (120 dB down).
//! Other rates go through rubato (`AnyRate`).
use rubato::{FftFixedIn, Resampler};
use std::f64::consts::PI;
use std::sync::OnceLock;

const UP: usize = 160;
const DOWN: usize = 147;
const TAPS: usize = 32;
const FEW: usize = 16;
const MANY: usize = 96;
/// -6 dB here, in Hz: in the middle between 20 kHz and 28.1 kHz, from where images fold back to below 20 kHz
const CUT: f64 = 24_050.0;
/// the same with 96 values: in the middle between 20 kHz and 24.1 kHz, where the images begin
const CUT_MANY: f64 = 22_050.0;
/// Kaiser window: 90 dB, 80 dB and 120 dB
const BETA: f64 = 8.9;
const BETA_FEW: f64 = 7.9;
const BETA_MANY: f64 = 12.3;

type Table<const T: usize> = [[f32; T]; UP];

fn bessel0(x: f64) -> f64 {
    let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
    while term > sum * 1e-17 { term *= (x / (2.0 * k)).powi(2); sum += term; k += 1.0; }
    sum
}

fn table<const T: usize>(cut: f64, beta: f64) -> Box<Table<T>> {
    let mut t = Box::new([[0f32; T]; UP]);
    let half = T as f64 / 2.0;
    for (phase, row) in t.iter_mut().enumerate() {
        let f: Vec<f64> = (0..T).map(|i| {
            // distance to the output sample, in input samples; it lies between the values half-1 and half
            let x = i as f64 - (half - 1.0) - phase as f64 / UP as f64;
            let w = 2.0 * cut / 44_100.0;
            let sinc = if x == 0.0 { w } else { (PI * w * x).sin() / (PI * x) };
            sinc * bessel0(beta * (1.0 - (x / half).powi(2)).max(0.0).sqrt()) / bessel0(beta)
        }).collect();
        // every phase has the same gain for a constant: no hum from the steps between them
        let sum: f64 = f.iter().sum();
        for (r, v) in row.iter_mut().zip(&f) { *r = (v / sum) as f32; }
    }
    t
}
fn usual() -> &'static Table<TAPS> { static T: OnceLock<Box<Table<TAPS>>> = OnceLock::new(); T.get_or_init(|| table(CUT, BETA)) }
fn light() -> &'static Table<FEW> { static T: OnceLock<Box<Table<FEW>>> = OnceLock::new(); T.get_or_init(|| table(CUT, BETA_FEW)) }
fn fine() -> &'static Table<MANY> { static T: OnceLock<Box<Table<MANY>>> = OnceLock::new(); T.get_or_init(|| table(CUT_MANY, BETA_MANY)) }

/// how much work a conversion may be
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Care {
    /// only what is below 15.6 kHz has to be right
    Light,
    Usual,
    Max,
}

pub struct To48 { left: Vec<f32>, right: Vec<f32>, phase: usize, care: Care }

impl Default for To48 { fn default() -> Self { Self::new() } }

impl To48 {
    pub fn new() -> Self { Self::with(Care::Usual) }
    pub fn with(care: Care) -> Self { let mut s = Self { left: Vec::new(), right: Vec::new(), phase: 0, care }; s.reset(); s }
    fn taps(&self) -> usize { match self.care { Care::Light => FEW, Care::Usual => TAPS, Care::Max => MANY } }
    pub fn reset(&mut self) {
        // silence before the first value, so that the first sample out is the first one in
        let n = self.taps() / 2 - 1;
        for c in [&mut self.left, &mut self.right] { c.clear(); c.resize(n, 0.0); }
        self.phase = 0;
    }
    /// interleaved stereo; the last 16 samples in (8 in the light mode, 48 in the max mode) come out with the next call
    pub fn process(&mut self, left: &[f32], right: &[f32]) -> Vec<f32> {
        self.left.extend_from_slice(left);
        self.right.extend_from_slice(right);
        self.run(false)
    }
    /// the same for both ears (still interleaved stereo): half the work
    pub fn process_mono(&mut self, left: &[f32], right: &[f32]) -> Vec<f32> {
        let from = self.left.len();
        self.left.extend(left.iter().zip(right).map(|(l, r)| (l + r) * 0.5));
        self.right.extend_from_slice(&self.left[from..]);
        self.run(true)
    }
    /// The end of the song: what was held back. After that it is as new.
    pub fn rest(&mut self) -> Vec<f32> {
        let silence = vec![0f32; self.taps() / 2];
        let out = self.process(&silence, &silence);
        self.reset();
        out
    }
    fn run(&mut self, mono: bool) -> Vec<f32> {
        let n = self.left.len().min(self.right.len());
        // so many come out: one for each place from `phase` on that still has all its values
        let ready = n.saturating_sub(self.taps() - 1);
        let frames = (ready * UP).saturating_sub(self.phase).div_ceil(DOWN);
        let mut out = vec![0f32; frames * 2];
        let (l, r) = (&self.left[..n], &self.right[..n]);
        let r = if mono { None } else { Some(r) };
        match self.care {
            Care::Light => convert(light(), l, r, self.phase, &mut out),
            Care::Usual => convert(usual(), l, r, self.phase, &mut out),
            Care::Max => convert(fine(), l, r, self.phase, &mut out),
        }
        let end = self.phase + frames * DOWN;
        self.phase = end % UP;
        self.left.drain(..end / UP);
        self.right.drain(..end / UP);
        out
    }
}

/// Between any two rates, in blocks. As much comes out as goes in: neither the delay of the conversion before the first
/// sample, nor a part of the last block missing.
pub(crate) struct AnyRate { r: FftFixedIn<f32>, planar: [Vec<f32>; 2], out: Vec<Vec<f32>>, from: u64, to: u64, taken: u64, given: u64, delay: usize }

impl AnyRate {
    pub fn new(from: u32, to: u32) -> Result<Self, String> {
        let r = FftFixedIn::<f32>::new(from as usize, to as usize, 1024, 2, 2).map_err(|e| e.to_string())?;
        let (out, delay) = (r.output_buffer_allocate(true), r.output_delay());
        Ok(Self { r, planar: [Vec::new(), Vec::new()], out, from: from as u64, to: to as u64, taken: 0, given: 0, delay })
    }
    /// interleaved stereo
    pub fn process(&mut self, left: &[f32], right: &[f32]) -> Vec<f32> {
        self.taken += left.len() as u64;
        self.run(left, right)
    }
    fn run(&mut self, left: &[f32], right: &[f32]) -> Vec<f32> {
        self.planar[0].extend_from_slice(left);
        self.planar[1].extend_from_slice(right);
        let mut out = Vec::new();
        let mut used = 0;
        loop {
            let need = self.r.input_frames_next();
            if self.planar[0].len() - used < need { break; }
            let chunk = [&self.planar[0][used..used + need], &self.planar[1][used..used + need]];
            if let Ok((_, n)) = self.r.process_into_buffer(&chunk, &mut self.out, None) {
                let early = self.delay.min(n);
                self.delay -= early;
                out.reserve_exact((n - early) * 2);
                out.extend(self.out[0][early..n].iter().zip(&self.out[1][early..n]).flat_map(|(l, r)| [*l, *r]));
                self.given += (n - early) as u64;
            }
            used += need;
        }
        for p in &mut self.planar { p.drain(..used); }
        out
    }
    /// The end of the song: what was held back. After that it is as new.
    pub fn rest(&mut self) -> Vec<f32> {
        let all = (self.taken * self.to).div_ceil(self.from);
        let mut out = Vec::new();
        while self.given < all {
            let silence = vec![0f32; self.r.input_frames_next().saturating_sub(self.planar[0].len()).max(1)];
            let before = self.given;
            out.extend(self.run(&silence, &silence));
            if self.given == before && self.delay == 0 { break; }
        }
        out.truncate(out.len().saturating_sub(self.given.saturating_sub(all) as usize * 2));
        self.reset();
        out
    }
    pub fn reset(&mut self) {
        for p in &mut self.planar { p.clear(); }
        self.r.reset();
        (self.taken, self.given, self.delay) = (0, 0, self.r.output_delay());
    }
}

/// Fills `out` with stereo; no `r`: both sides get `l`. The caller has made sure that there are enough values.
fn convert<const T: usize>(t: &Table<T>, l: &[f32], r: Option<&[f32]>, phase: usize, out: &mut [f32]) {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
        // SAFETY: the processor can do it
        return unsafe { convert_avx(t, l, r, phase, out) };
    }
    convert_plain(t, l, r, phase, out)
}

fn convert_plain<const T: usize>(t: &Table<T>, l: &[f32], r: Option<&[f32]>, mut phase: usize, out: &mut [f32]) {
    let mut at = 0;
    let dot = |x: &[f32], c: &[f32; T]| -> f32 {
        let mut s = [0f32; 8];
        for (x, c) in x.as_chunks::<8>().0.iter().zip(c.as_chunks::<8>().0) { for i in 0..8 { s[i] += x[i] * c[i]; } }
        s.iter().sum()
    };
    for o in out.as_chunks_mut::<2>().0 {
        let c = &t[phase];
        o[0] = dot(&l[at..at + T], c);
        o[1] = match r { Some(r) => dot(&r[at..at + T], c), None => o[0] };
        phase += DOWN;
        if phase >= UP { phase -= UP; at += 1; }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn convert_avx<const T: usize>(t: &Table<T>, l: &[f32], r: Option<&[f32]>, mut phase: usize, out: &mut [f32]) {
    use std::arch::x86_64::*;
    #[target_feature(enable = "avx2,fma")]
    #[inline]
    unsafe fn dot<const T: usize>(x: *const f32, c: *const f32) -> __m256 {
        let a = _mm256_mul_ps(_mm256_loadu_ps(x), _mm256_loadu_ps(c));
        let b = _mm256_mul_ps(_mm256_loadu_ps(x.add(8)), _mm256_loadu_ps(c.add(8)));
        if T == FEW { return _mm256_add_ps(a, b); }
        let a = _mm256_fmadd_ps(_mm256_loadu_ps(x.add(16)), _mm256_loadu_ps(c.add(16)), a);
        let b = _mm256_fmadd_ps(_mm256_loadu_ps(x.add(24)), _mm256_loadu_ps(c.add(24)), b);
        if T == TAPS { return _mm256_add_ps(a, b); }
        let (mut a, mut b, mut i) = (a, b, TAPS);
        while i < T {
            a = _mm256_fmadd_ps(_mm256_loadu_ps(x.add(i)), _mm256_loadu_ps(c.add(i)), a);
            b = _mm256_fmadd_ps(_mm256_loadu_ps(x.add(i + 8)), _mm256_loadu_ps(c.add(i + 8)), b);
            i += 16;
        }
        _mm256_add_ps(a, b)
    }
    let last = |frames: usize| (phase + frames.max(1) * DOWN - DOWN) / UP + T;
    const { assert!(T == FEW || (T >= TAPS && T.is_multiple_of(16))) };
    assert!(phase < UP && l.len() >= last(out.len() / 2) && r.is_none_or(|r| r.len() >= last(out.len() / 2)) || out.is_empty());
    let mut at = 0;
    // two frames at a time: four sums are added up together
    let (pairs, rest) = out.as_chunks_mut::<4>();
    for o in pairs {
        // SAFETY: all places up to the last frame have T values (asserted above)
        let (at0, c0) = (at, t[phase].as_ptr());
        phase += DOWN;
        if phase >= UP { phase -= UP; at += 1; }
        let (at1, c1) = (at, t[phase].as_ptr());
        phase += DOWN;
        if phase >= UP { phase -= UP; at += 1; }
        let (l0, l1) = (dot::<T>(l.as_ptr().add(at0), c0), dot::<T>(l.as_ptr().add(at1), c1));
        let h = match r {
            Some(r) => {
                let (r0, r1) = (dot::<T>(r.as_ptr().add(at0), c0), dot::<T>(r.as_ptr().add(at1), c1));
                _mm256_hadd_ps(_mm256_hadd_ps(l0, r0), _mm256_hadd_ps(l1, r1))
            }
            None => { let h = _mm256_hadd_ps(l0, l1); let h = _mm256_hadd_ps(h, h); _mm256_permute_ps(h, 0b01_01_00_00) }
        };
        _mm_storeu_ps(o.as_mut_ptr(), _mm_add_ps(_mm256_castps256_ps128(h), _mm256_extractf128_ps(h, 1)));
    }
    if !rest.is_empty() { convert_plain(t, &l[at..], r.map(|r| &r[at..]), phase, rest); }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f64, n: usize) -> Vec<f32> { (0..n).map(|i| (2.0 * PI * hz * i as f64 / 44_100.0).sin() as f32 * 0.5).collect() }
    /// (level of `hz` in dB, everything else in dB), both against the tone that went in; `x` is at 48 kHz
    fn level(x: &[f32], hz: f64) -> (f64, f64) {
        let w = 2.0 * PI * hz / 48_000.0;
        let n = x.len() as f64;
        let (mut s, mut c) = (0.0, 0.0);
        for (i, v) in x.iter().enumerate() { s += *v as f64 * (w * i as f64).sin(); c += *v as f64 * (w * i as f64).cos(); }
        let (s, c) = (s * 2.0 / n, c * 2.0 / n);
        let rest: f64 = x.iter().enumerate().map(|(i, v)| (*v as f64 - s * (w * i as f64).sin() - c * (w * i as f64).cos()).powi(2)).sum::<f64>() / n;
        (20.0 * (s.hypot(c) / 0.5).log10(), 10.0 * (rest.max(1e-20) / 0.125).log10())
    }
    fn left(v: &[f32]) -> Vec<f32> { v.as_chunks::<2>().0.iter().map(|f| f[0]).collect() }

    #[test]
    fn tones_come_through_clean() {
        for hz in [40.0, 1000.0, 7000.0, 12_000.0, 16_000.0, 19_000.0, 20_000.0] {
            let x = tone(hz, 44_100);
            let y = left(&To48::new().process(&x, &x));
            // 0.8 s: whole periods, without the edges
            let (at, rest) = level(&y[4_800..4_800 + 38_400], hz);
            assert!(at.abs() < 0.05, "{hz} Hz comes out at {at:.3} dB");
            // up to 16 kHz nothing else is there at all; above that an image near 24 kHz is, which Opus drops
            if hz <= 16_000.0 { assert!(rest < -85.0, "{hz} Hz: {rest:.1} dB of something else"); }
        }
    }

    #[test]
    fn what_folds_back_below_20_khz_is_gone() {
        // the image of 16 kHz is at 28.1 kHz and folds to 19.9; of 21 kHz: 23.1, which stays above 20
        for (hz, fold) in [(16_000.0, 19_900.0), (10_000.0, 13_900.0), (1_000.0, 4_900.0)] {
            let x = tone(hz, 44_100);
            let y = left(&To48::new().process(&x, &x));
            let (at, _) = level(&y[4_800..4_800 + 38_400], fold);
            assert!(at < -88.0, "{hz} Hz: {at:.1} dB at {fold} Hz");
        }
    }

    #[test]
    fn the_light_one_is_right_where_the_light_encoder_listens() {
        for hz in [40.0, 1000.0, 7000.0, 12_000.0, 15_600.0] {
            let x = tone(hz, 44_100);
            let (at, _) = level(&left(&To48::with(Care::Light).process(&x, &x))[4_800..4_800 + 38_400], hz);
            assert!(at.abs() < 0.05, "{hz} Hz comes out at {at:.3} dB");
        }
        // only above that is the loudness of a whole band all that counts
        let x = tone(19_000.0, 44_100);
        let (at, _) = level(&left(&To48::with(Care::Light).process(&x, &x))[4_800..4_800 + 38_400], 19_000.0);
        assert!(at.abs() < 1.5, "19 kHz comes out at {at:.3} dB");
        for (hz, fold) in [(11_700.0, 15_600.0), (10_000.0, 13_900.0), (1_000.0, 4_900.0)] {
            let x = tone(hz, 44_100);
            let (at, _) = level(&left(&To48::with(Care::Light).process(&x, &x))[4_800..4_800 + 38_400], fold);
            assert!(at < -78.0, "{hz} Hz: {at:.1} dB at {fold} Hz");
        }
        // no delay here either, and the same length to a few samples
        let mut click = vec![0f32; 2000];
        click[441] = 1.0;
        let y = left(&To48::with(Care::Light).process(&click, &click));
        assert_eq!(y.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0, 480);
        assert!(y.len().abs_diff(2000 * 160 / 147) <= 10);
    }

    #[test]
    fn the_max_one_leaves_nothing_behind() {
        for hz in [40.0, 1000.0, 7000.0, 12_000.0, 16_000.0, 19_000.0, 20_000.0] {
            let x = tone(hz, 44_100);
            let (at, rest) = level(&left(&To48::with(Care::Max).process(&x, &x))[4_800..4_800 + 38_400], hz);
            assert!(at.abs() < 0.01, "{hz} Hz comes out at {at:.4} dB");
            assert!(rest < -110.0, "{hz} Hz: {rest:.1} dB of something else");
        }
        let mut click = vec![0f32; 2000];
        click[441] = 1.0;
        let y = left(&To48::with(Care::Max).process(&click, &click));
        assert_eq!(y.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0, 480, "no delay here either");
        // both ways to compute it
        let (a, b) = (tone(997.0, 9_000), tone(15_000.0, 9_000));
        let (mut x, mut y) = (vec![0f32; 9_601 * 2], vec![0f32; 9_601 * 2]);
        convert(fine(), &a, Some(&b), 13, &mut x);
        convert_plain(fine(), &a, Some(&b), 13, &mut y);
        for (x, y) in x.iter().zip(&y) { assert!((x - y).abs() < 1e-6); }
    }

    #[test]
    fn pieces_of_any_size_give_the_same_and_the_length_is_right() {
        let (a, b) = (tone(440.0, 44_100), tone(3_000.0, 44_100));
        let whole = To48::new().process(&a, &b);
        assert!((whole.len() / 2).abs_diff(48_000) <= 20, "{}", whole.len() / 2);
        let mut t = To48::new();
        let (mut parts, mut i, mut k) = (Vec::new(), 0, 1);
        while i < a.len() { let e = (i + k).min(a.len()); parts.extend(t.process(&a[i..e], &b[i..e])); i = e; k = k * 7 % 1153 + 1; }
        let same = |x: &[f32]| x.len() == whole.len() && x.iter().zip(&whole).all(|(x, y)| (x - y).abs() < 1e-6);
        assert!(same(&parts));
        t.reset();
        assert!(same(&t.process(&a, &b)));
        // the first sample out is the first one in: no delay
        let mut click = vec![0f32; 2000];
        click[441] = 1.0;
        let y = left(&To48::new().process(&click, &click));
        assert_eq!(y.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0, 480);
    }

    #[test]
    fn both_ways_to_compute_it_agree() {
        let (a, b) = (tone(997.0, 9_000), tone(15_000.0, 9_000));
        for (frames, phase, r) in [(9_700, 0, Some(&b[..])), (9_701, 13, Some(&b[..])), (9_700, 159, None), (1, 5, None), (0, 0, None)] {
            let (mut x, mut y) = (vec![0f32; frames * 2], vec![0f32; frames * 2]);
            convert(usual(), &a, r, phase, &mut x);
            convert_plain(usual(), &a, r, phase, &mut y);
            for (x, y) in x.iter().zip(&y) { assert!((x - y).abs() < 1e-6); }
            convert(light(), &a, r, phase, &mut x);
            convert_plain(light(), &a, r, phase, &mut y);
            for (x, y) in x.iter().zip(&y) { assert!((x - y).abs() < 1e-6); }
        }
    }

    #[test]
    fn mono_is_the_middle_and_the_switch_is_smooth() {
        let (a, b) = (tone(440.0, 44_100), tone(440.0, 44_100).iter().map(|x| x * 0.5).collect::<Vec<_>>());
        let (mut t, mut out) = (To48::new(), Vec::new());
        for (i, (a, b)) in a.chunks(1024).zip(b.chunks(1024)).enumerate() { out.extend(if i / 10 % 2 == 1 { t.process_mono(a, b) } else { t.process(a, b) }); }
        assert!((out.len() / 2).abs_diff(48_000) <= 20);
        // left goes from the full tone to three quarters of it; the filter spreads the step over a few samples
        let l = left(&out);
        assert!(l.windows(2).all(|w| (w[0] - w[1]).abs() < 0.14), "no click");
        let f = 1024 * 15 * 160 / 147;
        assert!(out[f * 2..f * 2 + 800].as_chunks::<2>().0.iter().all(|x| x[0] == x[1]));
        assert!((level(&l[f..f + 4_363], 440.0).0 - 20.0 * 0.75f64.log10()).abs() < 0.1);
    }
}
