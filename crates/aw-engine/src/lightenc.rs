//! Opus for the light mode: stereo, 20 ms, the whole band, and nothing else.
//!
//! libopus has one encoder for everything, from a phone call to a concert. The light mode needs one kind of packet, so this
//! writes only that one, with AVX2. What comes out is ordinary Opus (RFC 6716, CELT): every decoder plays it, and the tests
//! compare the state of libopus' decoder with that of this encoder after every packet.
//!
//! It takes well below half the CPU time of libopus at complexity 0: it does everything 8 values at a time, it does not guess
//! (at signs, at which side is louder), and above 15.6 kHz it writes only how loud it is. The decoder fills that with a copy
//! of what lies below, and the bits go to where the ear is.
//! Noise against what the ear masks, 8 songs, 192 kbit/s (CPU time of a core for one room):
//!   libopus, complexity 0                 -9.6 dB   0.50 %
//!   this, with everything up to 20 kHz    -9.6 dB
//!   this                                 -11.4 dB   0.19 %
//! Like libopus at complexity 0 it does not look for hits, pitch and tone.
#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code, unused))]
use rustfft::{num_complex::Complex, Fft, FftPlanner};
use std::sync::{Arc, OnceLock};

/// samples per side in a packet
const N: usize = 960;
/// the window rises over this many samples (2.5 ms)
const OVERLAP: usize = 120;
/// size of the complex transform
const H: usize = N / 2;
/// a 20 ms packet is 8 times the shortest one
const LM: i32 = 3;
const BANDS: usize = 21;
/// where the bands begin, in steps of 8 values (200 Hz)
const EDGE: [usize; BANDS + 1] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 34, 40, 48, 60, 78, 100];
const VALUES: usize = 800;
/// from this band on (15.6 kHz) only the loudness is written
const FILLED: usize = BANDS - 1;
/// bits are counted in eighths: shift by this
const EIGHTH: i32 = 3;
/// Bit/s this encoder is made for. Below, libopus has better ways to save. Above 332 kbit/s the listener reads the bits of
/// the bands differently than they were written here, and hears noise.
pub const RATES: std::ops::RangeInclusive<i64> = 96_000..=320_000;
/// bytes in a packet
const MOST: usize = *RATES.end() as usize / 400;

// ---------------------------------------------------------------- tables of the format (RFC 6716 section 4.3)
const LOG_N: [i32; BANDS] = [0, 0, 0, 0, 0, 0, 0, 0, 8, 8, 8, 8, 16, 16, 16, 21, 21, 24, 29, 34, 36];
const MEAN: [f32; BANDS] = [6.4375, 6.25, 5.75, 5.3125, 5.0625, 4.8125, 4.5, 4.375, 4.875, 4.6875, 4.5625, 4.4375, 4.875, 4.625, 4.3125, 4.5, 4.375, 4.625, 4.75, 4.4375, 3.75];
/// chance of 0 and decay, for a packet that refers to the one before
const INTER: [u8; 42] = [42, 121, 96, 66, 108, 43, 111, 40, 117, 44, 123, 32, 120, 36, 119, 33, 127, 33, 134, 34, 139, 21, 147, 23, 152, 20, 158, 25, 154, 26, 166, 21, 173, 16, 184, 13, 184, 10, 150, 13, 139, 15];
/// and for one that stands alone
const INTRA: [u8; 42] = [22, 178, 63, 114, 74, 82, 84, 83, 92, 82, 103, 62, 96, 72, 96, 67, 101, 73, 107, 72, 113, 55, 118, 52, 125, 52, 118, 52, 117, 55, 135, 49, 137, 39, 157, 32, 145, 29, 97, 33, 77, 40];
const TRIM_ICDF: [u8; 11] = [126, 124, 119, 109, 87, 41, 19, 9, 4, 2, 0];
const LOG2_FRAC: [i32; 24] = [0, 8, 13, 16, 19, 21, 23, 24, 26, 27, 28, 29, 30, 31, 32, 32, 33, 34, 34, 35, 36, 36, 37, 37];
const EXP2: [i32; 8] = [16384, 17866, 19483, 21247, 23170, 25267, 27554, 30048];
/// most bits per band that are of use, stereo, 20 ms
const CAPS: [i32; BANDS] = [204, 204, 204, 204, 204, 204, 204, 204, 201, 201, 201, 201, 198, 198, 198, 187, 187, 175, 140, 66, 40];
/// bits per band, in 1/32 bit per value
const ALLOC: [[i32; BANDS]; 11] = [
    [0; BANDS],
    [90, 80, 75, 69, 63, 56, 49, 40, 34, 29, 20, 18, 10, 0, 0, 0, 0, 0, 0, 0, 0],
    [110, 100, 90, 84, 78, 71, 65, 58, 51, 45, 39, 32, 26, 20, 12, 0, 0, 0, 0, 0, 0],
    [118, 110, 103, 93, 86, 80, 75, 70, 65, 59, 53, 47, 40, 31, 23, 15, 4, 0, 0, 0, 0],
    [126, 119, 112, 104, 95, 89, 83, 78, 72, 66, 60, 54, 47, 39, 32, 25, 17, 12, 1, 0, 0],
    [134, 127, 120, 114, 103, 97, 91, 85, 78, 72, 66, 60, 54, 47, 41, 35, 29, 23, 16, 10, 1],
    [144, 137, 130, 124, 113, 107, 101, 95, 88, 82, 76, 70, 64, 57, 51, 45, 39, 33, 26, 15, 1],
    [152, 145, 138, 132, 123, 117, 111, 105, 98, 92, 86, 80, 74, 67, 61, 55, 49, 43, 36, 20, 1],
    [162, 155, 148, 142, 133, 127, 121, 115, 108, 102, 96, 90, 84, 77, 71, 65, 59, 53, 46, 30, 1],
    [172, 165, 158, 152, 143, 137, 131, 125, 118, 112, 106, 100, 94, 87, 81, 75, 69, 63, 56, 45, 20],
    [200, 200, 200, 200, 200, 200, 200, 200, 198, 193, 188, 183, 178, 173, 168, 163, 158, 153, 148, 129, 104],
];
/// where in `BITS` the prices for a band stand, for each of the 5 lengths it can be split down to
const PRICE_AT: [[i16; BANDS]; 5] = [
    [-1, -1, -1, -1, -1, -1, -1, -1, 0, 0, 0, 0, 41, 41, 41, 82, 82, 123, 164, 200, 222],
    [0, 0, 0, 0, 0, 0, 0, 0, 41, 41, 41, 41, 123, 123, 123, 164, 164, 240, 266, 283, 295],
    [41, 41, 41, 41, 41, 41, 41, 41, 123, 123, 123, 123, 240, 240, 240, 266, 266, 305, 318, 328, 336],
    [123, 123, 123, 123, 123, 123, 123, 123, 240, 240, 240, 240, 305, 305, 305, 318, 318, 343, 351, 358, 364],
    [240, 240, 240, 240, 240, 240, 240, 240, 305, 305, 305, 305, 343, 343, 343, 351, 351, 370, 376, 382, 387],
];
/// how many prices there are, then what each number of pulses costs in 1/8 bit
const BITS: [u8; 392] = [
    40, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 40, 15, 23, 28,
    31, 34, 36, 38, 39, 41, 42, 43, 44, 45, 46, 47, 47, 49, 50, 51, 52, 53, 54, 55, 55, 57, 58, 59, 60, 61, 62, 63, 63, 65, 66, 67, 68, 69, 70, 71, 71, 40, 20, 33, 41, 48, 53, 57, 61,
    64, 66, 69, 71, 73, 75, 76, 78, 80, 82, 85, 87, 89, 91, 92, 94, 96, 98, 101, 103, 105, 107, 108, 110, 112, 114, 117, 119, 121, 123, 124, 126, 128, 40, 23, 39, 51, 60, 67, 73, 79, 83, 87, 91, 94,
    97, 100, 102, 105, 107, 111, 115, 118, 121, 124, 126, 129, 131, 135, 139, 142, 145, 148, 150, 153, 155, 159, 163, 166, 169, 172, 174, 177, 179, 35, 28, 49, 65, 78, 89, 99, 107, 114, 120, 126, 132, 136, 141, 145, 149,
    153, 159, 165, 171, 176, 180, 185, 189, 192, 199, 205, 211, 216, 220, 225, 229, 232, 239, 245, 251, 21, 33, 58, 79, 97, 112, 125, 137, 148, 157, 166, 174, 182, 189, 195, 201, 207, 217, 227, 235, 243, 251, 17, 35, 63,
    86, 106, 123, 139, 152, 165, 177, 187, 197, 206, 214, 222, 230, 237, 250, 25, 31, 55, 75, 91, 105, 117, 128, 138, 146, 154, 161, 168, 174, 180, 185, 190, 200, 208, 215, 222, 229, 235, 240, 245, 255, 16, 36, 65, 89,
    110, 128, 144, 159, 173, 185, 196, 207, 217, 226, 234, 242, 250, 11, 41, 74, 103, 128, 151, 172, 191, 209, 225, 241, 255, 9, 43, 79, 110, 138, 163, 186, 207, 227, 246, 12, 39, 71, 99, 123, 144, 164, 182, 198, 214,
    228, 241, 253, 9, 44, 81, 113, 142, 168, 192, 214, 235, 255, 7, 49, 90, 127, 160, 191, 220, 247, 6, 51, 95, 134, 170, 203, 234, 7, 47, 87, 123, 155, 184, 212, 237, 6, 52, 97, 137, 174, 208, 240, 5, 57,
    106, 151, 192, 231, 5, 59, 111, 158, 202, 243, 5, 55, 103, 147, 187, 224, 5, 60, 113, 161, 206, 248, 4, 65, 122, 175, 224, 4, 67, 127, 182, 234,
];

/// the same with room behind it, so that 40 can be read at once from anywhere
static PRICES: [u8; 392 + 40] = {
    let mut p = [0u8; 392 + 40];
    let mut i = 0;
    while i < 392 { p[i] = BITS[i]; i += 1; }
    p
};

/// In how many ways pulses can lie: U(n, k) = U(n-1, k) + U(n, k-1) + U(n-1, k-1). It is the same both ways round, and of
/// what fits into 32 bits one of the two is below 15.
static WAYS: [[u32; 256]; 16] = {
    let mut u = [[0u32; 256]; 16];
    u[0][0] = 1;
    let mut n = 1;
    while n < 16 {
        let mut k = 1;
        while k < 256 { u[n][k] = u[n - 1][k].wrapping_add(u[n][k - 1]).wrapping_add(u[n - 1][k - 1]); k += 1; }
        n += 1;
    }
    u
};
#[inline(always)]
fn ways(n: usize, k: usize) -> u32 { WAYS[n.min(k) & 15][n.max(k) & 255] }

// ---------------------------------------------------------------- range coder (section 4.1)
/// `low` holds the 31 bits of the coder and above them `held` bits that are done, and a carry
struct Coder<'a> { buf: &'a mut [u8], from_end: usize, at: usize, end_bits: u64, end_n: u32, total: i32, rng: u32, low: u64, held: u32, full: bool }

impl<'a> Coder<'a> {
    fn new(buf: &'a mut [u8]) -> Self { Self { buf, from_end: 0, at: 0, end_bits: 0, end_n: 0, total: 33, rng: 1 << 31, low: 0, held: 0, full: false } }
    /// bits so far, rounded up
    #[inline(always)]
    fn tell(&self) -> i32 { self.total - (32 - self.rng.leading_zeros() as i32) }
    /// the same in 1/8 bit
    #[inline(always)]
    fn tell8(&self) -> i32 {
        const STEP: [u32; 8] = [35733, 38967, 42495, 46340, 50535, 55109, 60097, 65535];
        let l = 32 - self.rng.leading_zeros() as i32;
        let r = self.rng >> (l - 16);
        let b = (r >> 12) - 8;
        (self.total << EIGHTH) - ((l << 3) + b as i32 + (r > STEP[(b & 7) as usize]) as i32)
    }
    /// writes what is held
    #[inline(always)]
    fn give(&mut self) {
        let done = self.low >> 31;
        self.low &= 0x7fff_ffff;
        if done >> self.held != 0 {
            for b in self.buf[..self.at].iter_mut().rev() { *b = b.wrapping_add(1); if *b != 0 { break; } }
        }
        while self.held > 0 {
            self.held -= 8;
            if self.at + self.from_end < self.buf.len() { self.buf[self.at] = (done >> self.held) as u8; self.at += 1; } else { self.full = true; }
        }
    }
    /// How many bytes are done is as good as random (0, 1 or 2; the finest step there is needs no more): no branch for that
    #[inline(always)]
    fn normalize(&mut self) {
        let by = ((self.rng - 1).leading_zeros() - 1) & !7;
        self.low <<= by;
        self.rng <<= by;
        self.total += by as i32;
        self.held += by;
        if self.held >= 24 { self.give(); }
    }
    #[inline(always)]
    fn put(&mut self, r: u32, lo: u32, hi: u32, of: u32) {
        if lo > 0 { self.low += (self.rng - r * (of - lo)) as u64; self.rng = r * (hi - lo); } else { self.rng -= r * (of - hi); }
        self.normalize();
    }
    #[inline(always)]
    fn range(&mut self, lo: u32, hi: u32, of: u32) { self.put(self.rng / of, lo, hi, of) }
    /// yes, with a chance of 1 in 2^p
    #[inline(always)]
    fn bit(&mut self, yes: bool, p: u32) {
        let s = self.rng >> p;
        let r = self.rng - s;
        if yes { self.low += r as u64; self.rng = s; } else { self.rng = r; }
        self.normalize();
    }
    fn icdf(&mut self, s: usize, t: &[u8], bits: u32) { self.put(self.rng >> bits, (1 << bits) - if s > 0 { t[s - 1] as u32 } else { 1 << bits }, (1 << bits) - t[s] as u32, 1 << bits) }
    /// bits as they are, from the end of the packet
    #[inline(always)]
    fn raw(&mut self, v: u32, n: u32) {
        self.end_bits |= (v as u64) << self.end_n;
        self.end_n += n;
        self.total += n as i32;
        if self.end_n >= 32 { self.end_bytes(4); }
    }
    /// the first `n` of them
    #[inline(always)]
    fn end_bytes(&mut self, n: usize) {
        let to = self.buf.len() - self.from_end;
        if n > to { self.full = true; return; }
        for b in self.buf[to - n..to].iter_mut().rev() { *b = self.end_bits as u8; self.end_bits >>= 8; }
        self.from_end += n;
        self.end_n -= 8 * n as u32;
    }
    #[inline(always)]
    fn uint(&mut self, v: u32, of: u32) {
        let top = of - 1;
        let bits = 32 - top.leading_zeros();
        if bits > 8 {
            let low = bits - 8;
            self.range(v >> low, (v >> low) + 1, (top >> low) + 1);
            self.raw(v & ((1 << low) - 1), low);
        } else { self.range(v, v + 1, of); }
    }
    /// a step of the loudness: 0 most of the time. What does not fit is made smaller.
    fn laplace(&mut self, value: &mut i32, mut fs: u32, decay: u32) {
        let mut fl = 0u32;
        if *value != 0 {
            let s = -((*value < 0) as i32);
            let v = value.abs();
            fl = fs;
            fs = ((32768 - 32 - fs) * (16384 - decay)) >> 15;
            let mut i = 1;
            while fs > 0 && i < v { fs *= 2; fl += fs + 2; fs = (fs * decay) >> 15; i += 1; }
            if fs == 0 {
                let most = ((32768 - fl) as i32 - s) >> 1;
                let di = (v - i).min(most - 1);
                fl = (fl as i32 + 2 * di + 1 + s) as u32;
                fs = 1.min(32768 - fl);
                *value = ((i + di) + s) ^ s;
            } else { fs += 1; if s == 0 { fl += fs; } }
        }
        self.put(self.rng >> 15, fl, fl + fs, 32768);
    }
    fn done(mut self) -> bool {
        self.give();
        let mut l = self.rng.leading_zeros() as i32;
        let mut mask = 0x7fff_ffffu64 >> l;
        let mut end = (self.low + mask) & !mask;
        if end | mask >= self.low + self.rng as u64 { l += 1; mask >>= 1; end = (self.low + mask) & !mask; }
        self.low = end;
        while l > 0 { self.low <<= 8; self.held += 8; l -= 8; }
        self.give();
        self.end_bytes(self.end_n as usize / 8);
        if self.full || self.at + self.from_end > self.buf.len() { return false; }
        let (at, end_at) = (self.at, self.buf.len() - self.from_end);
        self.buf[at..end_at].fill(0);
        if self.end_n > 0 {
            if self.from_end >= self.buf.len() { return false; }
            // the last of these bits may share a byte with the range coder: only as many as it left free
            if at >= end_at && (-l as u32) < self.end_n { return false; }
            self.buf[end_at - 1] |= self.end_bits as u8;
        }
        true
    }
}

// ---------------------------------------------------------------- whole-number helpers every decoder computes the same way
#[inline(always)]
fn mul16(a: i32, b: i32) -> i32 { (16384 + (a as i16 as i32) * (b as i16 as i32)) >> 15 }
#[inline(always)]
fn cosine(x: i32) -> i32 { let x2 = (4096 + x * x) >> 13; 1 + (32767 - x2) + mul16(x2, -7651 + mul16(x2, 8277 + mul16(-626, x2))) }
#[inline(always)]
fn log2tan(s: i32, c: i32) -> i32 {
    let (lc, ls) = (32 - c.leading_zeros() as i32, 32 - s.leading_zeros() as i32);
    let (c, s) = (c << (15 - lc), s << (15 - ls));
    (ls - lc) * 2048 + mul16(s, mul16(s, -2597) + 7932) - mul16(c, mul16(c, -2597) + 7932)
}
/// 2^32 / i, rounded up: to divide by multiplying. Exact for all that is divided here (below 2^23, by at most 351)
static ONE_IN: [u64; 352] = {
    let mut t = [0u64; 352];
    let mut i = 1;
    while i < 352 { t[i] = (1u64 << 32).div_ceil(i as u64); i += 1; }
    t
};
/// how many steps so many bits (in 1/8) are good for
static STEPS: [i32; 65] = {
    let mut t = [1i32; 65];
    let mut b = 4;
    while b < 65 { t[b] = ((EXP2[b & 7] >> (14 - (b >> 3))) + 1) >> 1 << 1; b += 1; }
    t
};
/// into how many steps the angle between two halves is cut
#[inline(always)]
fn steps(n: i32, b: i32, offset: i32, cap: i32) -> i32 {
    let n2 = 2 * n - 1;
    let each = ((b + n2 * offset).max(0) as u64 * ONE_IN[n2 as usize]) >> 32;
    STEPS[(each as i32).min(b - cap - (4 << EIGHTH)).clamp(0, 8 << EIGHTH) as usize]
}
/// log2 of the tangent of step `v` of `q` (even, at most 256) is at (q / 2)^2 - 1 + v
fn leans() -> &'static [i16; 129 * 129] {
    static T: OnceLock<Box<[i16; 129 * 129]>> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = Box::new([0i16; 129 * 129]);
        for half in 1..=128i32 {
            for v in 1..2 * half {
                let a = v * 16384 / (2 * half);
                t[(half * half - 1 + v) as usize] = log2tan(cosine(16384 - a), cosine(a)) as i16;
            }
        }
        t
    })
}
/// the bits that go to the first half rather than the second
#[inline(always)]
fn tilt(leans: &[i16; 129 * 129], n: i32, v: i32, q: i32) -> i32 {
    if v == 0 { -16384 } else if v == q { 16384 } else { mul16((n - 1) << 7, leans[((q >> 1) * (q >> 1) - 1 + v) as usize] as i32) }
}
/// atan(y / x) of two positive numbers, given their squares; 0..=16384 for a quarter turn
#[inline(always)]
fn angle(x2: f32, y2: f32) -> i32 {
    let (p, q) = (x2.max(y2), x2.min(y2));
    let a = (x2 * y2).sqrt() * (p + 0.431_579_74 * q) / ((p + 0.678_484 * q) * (p + 0.085_955_42 * q));
    // which one is louder is as good as random: no branch
    const FROM: [(f32, f32); 2] = [(0.0, 1.0), (std::f32::consts::FRAC_PI_2, -1.0)];
    let (from, way) = FROM[(x2 < y2) as usize];
    let t = from + way * a;
    (0.5 + 16384.0 * std::f32::consts::FRAC_2_PI * t) as i32
}

struct Tables { window: [f32; OVERLAP], cos: [f32; H], sin: [f32; H], cos_in: [f32; H], sin_in: [f32; H], fft: Arc<dyn Fft<f32>> }
fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        use std::f64::consts::PI;
        let turn = |i: usize| 2.0 * PI * (i as f64 + 0.125) / (2 * N) as f64;
        Tables {
            window: std::array::from_fn(|i| (0.5 * PI * (0.5 * PI * (i as f64 + 0.5) / OVERLAP as f64).sin().powi(2)).sin() as f32),
            cos: std::array::from_fn(|i| turn(i).cos() as f32),
            sin: std::array::from_fn(|i| -turn(i).sin() as f32),
            // the transform itself is not scaled: it is done here
            cos_in: std::array::from_fn(|i| turn(i).cos() as f32 * (1.0 / H as f32)),
            sin_in: std::array::from_fn(|i| -turn(i).sin() as f32 * (1.0 / H as f32)),
            fft: FftPlanner::new().plan_fft_forward(H),
        }
    })
}

/// room to work in, made once
struct Work { fft: Vec<Complex<f32>>, scratch: Vec<Complex<f32>>, time: [f32; N + OVERLAP], re: [f32; H], im: [f32; H], f: [f32; VALUES], x: [[f32; VALUES]; 2], mag: [f32; 184], twice: [f32; 184], pulses: [i32; 184] }

pub struct LightEnc {
    bytes: usize,
    /// the last 2.5 ms, with the treble raised, and the last sample
    before: [[f32; OVERLAP]; 2],
    last: [f32; 2],
    /// the loudness the decoder has for each band, and how far off it was
    old: [[f32; BANDS]; 2],
    off: [[f32; BANDS]; 2],
    /// how much there is to gain from a packet that stands alone
    alone: f32,
    fresh: bool,
    /// the state of the range coder after the last packet: a decoder that has read it rightly has the same
    #[cfg_attr(not(test), allow(dead_code))]
    range: u32,
    work: Box<Work>,
}

/// What one band is coded with
struct Band<'a, 'b> { ec: &'a mut Coder<'b>, leans: &'static [i16; 129 * 129], i: usize, left: i32, mag: &'a mut [f32; 184], twice: &'a mut [f32; 184], pulses: &'a mut [i32; 184] }

impl LightEnc {
    /// None on a processor that cannot do it (libopus is as fast there), and for more bits than `RATES`
    pub fn new(bitrate: i32) -> Option<Self> {
        if bitrate as i64 > *RATES.end() { return None; }
        #[cfg(target_arch = "x86_64")]
        if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") && std::is_x86_feature_detected!("bmi2") && std::is_x86_feature_detected!("lzcnt") {
            let z = Complex::new(0.0, 0.0);
            let work = Box::new(Work { fft: vec![z; H], scratch: vec![z; tables().fft.get_inplace_scratch_len()], time: [0.0; N + OVERLAP], re: [0.0; H], im: [0.0; H], f: [0.0; VALUES], x: [[0.0; VALUES]; 2], mag: [0.0; 184], twice: [0.0; 184], pulses: [0; 184] });
            let mut e = Self { bytes: 0, before: [[0.0; OVERLAP]; 2], last: [0.0; 2], old: [[0.0; BANDS]; 2], off: [[0.0; BANDS]; 2], alone: 0.0, fresh: true, range: 0, work };
            e.set_bitrate(bitrate);
            return Some(e);
        }
        let _ = bitrate;
        None
    }
    pub fn set_bitrate(&mut self, bitrate: i32) { self.bytes = (bitrate as usize / 400).clamp(120, MOST); }
    /// The next packet does not refer to the one before: the listener has not got that one.
    pub fn stand_alone(&mut self) { self.fresh = true; }

    /// 20 ms of interleaved stereo in, one packet out: its length, or 0 when `out` is too short
    pub fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> usize {
        assert_eq!(pcm.len(), N * 2);
        if out.len() < self.bytes { return 0; }
        #[cfg(target_arch = "x86_64")]
        // SAFETY: `new` gives an encoder only where the processor can do this
        return unsafe { self.packet(pcm, out) };
        #[cfg(not(target_arch = "x86_64"))]
        0
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma,bmi1,bmi2,lzcnt")]
    fn packet(&mut self, pcm: &[f32], out: &mut [u8]) -> usize {
        // CELT, 20 kHz, 20 ms, stereo, one frame
        out[0] = 0xfc;
        let mut silent = true;
        for c in pcm.as_chunks::<64>().0 { let mut m = 0f32; for v in c { m = m.max(v.abs()); } if m > 1.0 / 16_777_216.0 { silent = false; break; } }
        let mut level = [[0f32; BANDS]; 2];
        let mut log = [[0f32; BANDS]; 2];
        for ch in 0..2 { self.spectrum(pcm, ch, &mut level[ch], &mut log[ch]); }
        if silent {
            let mut ec = Coder::new(&mut out[1..3]);
            ec.bit(true, 15);
            self.range = ec.rng;
            self.old = [[-28.0; BANDS]; 2];
            self.off = [[0.0; BANDS]; 2];
            return if ec.done() { 3 } else { 0 };
        }
        let len = self.bytes;
        let total = (len as i32 - 1) * 8;
        let mut ec = Coder::new(&mut out[1..len]);
        ec.bit(false, 15);   // not silent
        ec.bit(false, 1);    // no pitch filter
        ec.bit(false, 3);    // no short blocks

        // how alike the two sides are, band by band
        let mut alike = [0f32; BANDS];
        { let [l, r] = &self.work.x; for i in 0..FILLED { alike[i] = dot(&l[EDGE[i] * 8..EDGE[i + 1] * 8], &r[EDGE[i] * 8..EDGE[i + 1] * 8]); } }
        let trim = trim(&log, &alike);
        let mut error = [[0f32; BANDS]; 2];
        self.loudness(&mut ec, &mut log, &mut error, total, len);
        for i in 0..BANDS { ec.bit(false, if i == 0 { 4 } else { 5 }); }   // no change between time and frequency
        ec.icdf(0, &[25, 23, 2, 0], 5);                                    // pulses are not spread
        for _ in 0..BANDS { ec.bit(false, 6); }                            // no band gets extra bits
        ec.icdf(trim, &TRIM_ICDF, 7);

        let bits = (total << EIGHTH) - ec.tell8() - 1;
        let mut a = share_out(&mut ec, bits, trim as i32);
        for i in 0..BANDS {
            let q = a.fine[i];
            if q <= 0 { continue; }
            for c in 0..2 {
                let v = (((error[c][i] + 0.5) * (1 << q) as f32).floor() as i32).clamp(0, (1 << q) - 1);
                ec.raw(v as u32, q as u32);
                let o = (v as f32 + 0.5) / (1 << q) as f32 - 0.5;
                self.old[c][i] += o;
                error[c][i] -= o;
            }
        }
        // the shape of each band
        let all = total << EIGHTH;
        let leans = leans();
        let Work { x: [xl, xr], mag, twice, pulses, .. } = &mut *self.work;
        for i in 0..a.coded {
            let tell = ec.tell8();
            if i != 0 { a.balance -= tell; }
            let left = all - tell - 1;
            let b = (left + 1).min(a.bits[i] + a.balance / 3.min(a.coded - i) as i32).clamp(0, 16383);
            let (l, r) = (&mut xl[EDGE[i] * 8..EDGE[i + 1] * 8], &mut xr[EDGE[i] * 8..EDGE[i + 1] * 8]);
            let mut band = Band { ec: &mut ec, leans, i, left, mag, twice, pulses };
            band.stereo(l, r, b, alike[i], [level[0][i], level[1][i]]);
            a.balance += a.bits[i] + tell;
        }
        // what is left over makes the loudness finer
        let mut spare = total - ec.tell();
        for prio in [false, true] {
            for i in 0..BANDS {
                if spare < 2 { break; }
                if a.fine[i] >= 8 || a.later[i] != prio { continue; }
                for c in 0..2 {
                    let up = error[c][i] >= 0.0;
                    ec.raw(up as u32, 1);
                    let o = (up as i32 as f32 - 0.5) / (2 << a.fine[i]) as f32;
                    self.old[c][i] += o;
                    error[c][i] -= o;
                }
                spare -= 2;
            }
        }
        for c in 0..2 { for i in 0..BANDS { self.off[c][i] = error[c][i].clamp(-0.5, 0.5); } }
        self.fresh = false;
        self.range = ec.rng;
        if ec.done() { len } else { 0 }
    }

    /// Time to frequency for one side: the bands, each brought to the length 1, and how loud they were
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,fma,bmi1,bmi2,lzcnt")]
    fn spectrum(&mut self, pcm: &[f32], ch: usize, level: &mut [f32; BANDS], log: &mut [f32; BANDS]) {
        use std::arch::x86_64::*;
        let t = tables();
        let w = &t.window;
        const Q: usize = OVERLAP / 4;
        const M: usize = OVERLAP / 2;
        let Work { fft, scratch, time: x, re, im, f, x: out, .. } = &mut *self.work;
        assert!(fft.len() == H && pcm.len() == 2 * N);
        x[..OVERLAP].copy_from_slice(&self.before[ch]);
        // the treble is raised; the decoder lowers it again
        x[OVERLAP] = pcm[ch] * 32768.0 - 0.850_006_1 * self.last[ch];
        // SAFETY: the highest place read is 2 * (N - 8) + 16, the highest one written OVERLAP + N
        unsafe {
            let (up, back) = (_mm256_set1_ps(32768.0), _mm256_set1_ps(-0.850_006_1 * 32768.0));
            let mut i = 1;
            while i < N {
                let i8 = i.min(N - 8);
                // this sample and the one before it, of both sides; then only one side
                let p = pcm.as_ptr().add(2 * i8);
                let raised = |p: *const f32| _mm256_fmadd_ps(_mm256_loadu_ps(p), up, _mm256_mul_ps(_mm256_loadu_ps(p.sub(2)), back));
                let (a, b) = (raised(p), raised(p.add(8)));
                let v = if ch == 0 { _mm256_shuffle_ps(a, b, 0b10_00_10_00) } else { _mm256_shuffle_ps(a, b, 0b11_01_11_01) };
                _mm256_storeu_ps(x.as_mut_ptr().add(OVERLAP + i8), _mm256_castpd_ps(_mm256_permute4x64_pd(_mm256_castps_pd(v), 0b11_01_10_00)));
                i += 8;
            }
        }
        self.last[ch] = pcm[2 * N - 2 + ch] * 32768.0;
        self.before[ch].copy_from_slice(&x[N..]);
        // window, and fold 1080 samples into 480 pairs
        for i in 0..Q {
            let (up, down) = (w[M + 2 * i], w[M - 1 - 2 * i]);
            re[i] = down * x[M + N + 2 * i] + up * x[N - 1 + M - 2 * i];
            im[i] = up * x[M + 2 * i] - down * x[M - 1 - 2 * i];
        }
        for k in 0..Q {
            let i = H - Q + k;
            let (up, down) = (w[2 * k], w[OVERLAP - 1 - 2 * k]);
            re[i] = down * x[N - 1 + M - 2 * i] - up * x[M + 2 * i - N];
            im[i] = down * x[M + 2 * i] + up * x[2 * N - 1 + M - 2 * i];
        }
        // SAFETY: the AVX2 reads and writes below stay within the arrays, for the reasons given there
        unsafe {
            let (re, im, z) = (re.as_mut_ptr(), im.as_mut_ptr(), fft.as_mut_ptr() as *mut f32);
            // in between there is no window: every other sample, once from the end and once from the start.
            // The highest place read is N + M - 2 Q = 960, and M + 2 (H - Q) = 960
            let mut i = Q;
            while i < H - Q {
                let i8 = i.min(H - Q - 8);
                let a = x.as_ptr().add(N - 1 + M - 2 * i8 - 14);
                let v = _mm256_shuffle_ps(_mm256_loadu_ps(a), _mm256_loadu_ps(a.add(8)), 0b10_00_10_00);
                _mm256_storeu_ps(re.add(i8), _mm256_permutevar8x32_ps(v, _mm256_setr_epi32(7, 6, 3, 2, 5, 4, 1, 0)));
                let b = x.as_ptr().add(M + 2 * i8);
                let v = _mm256_shuffle_ps(_mm256_loadu_ps(b), _mm256_loadu_ps(b.add(8)), 0b10_00_10_00);
                _mm256_storeu_ps(im.add(i8), _mm256_castpd_ps(_mm256_permute4x64_pd(_mm256_castps_pd(v), 0b11_01_10_00)));
                i += 8;
            }
            // H is a whole number of eights
            for i in (0..H).step_by(8) {
                let (r, m) = (_mm256_loadu_ps(re.add(i)), _mm256_loadu_ps(im.add(i)));
                let (c, s) = (_mm256_loadu_ps(t.cos_in.as_ptr().add(i)), _mm256_loadu_ps(t.sin_in.as_ptr().add(i)));
                let p = _mm256_sub_ps(_mm256_mul_ps(r, c), _mm256_mul_ps(m, s));
                let q = _mm256_add_ps(_mm256_mul_ps(m, c), _mm256_mul_ps(r, s));
                let (lo, hi) = (_mm256_unpacklo_ps(p, q), _mm256_unpackhi_ps(p, q));
                _mm256_storeu_ps(z.add(2 * i), _mm256_permute2f128_ps(lo, hi, 0x20));
                _mm256_storeu_ps(z.add(2 * i + 8), _mm256_permute2f128_ps(lo, hi, 0x31));
            }
            t.fft.process_with_scratch(fft, scratch);
            let z = fft.as_ptr() as *const f32;
            // the even values come from the start of the transform, the odd ones from its end. Nothing above 20 kHz is needed
            let load = |i: usize| {
                let (a, b) = (_mm256_loadu_ps(z.add(2 * i)), _mm256_loadu_ps(z.add(2 * i + 8)));
                let (a, b) = (_mm256_permute2f128_ps(a, b, 0x20), _mm256_permute2f128_ps(a, b, 0x31));
                (_mm256_shuffle_ps(a, b, 0b10_00_10_00), _mm256_shuffle_ps(a, b, 0b11_01_11_01), _mm256_loadu_ps(t.cos.as_ptr().add(i)), _mm256_loadu_ps(t.sin.as_ptr().add(i)))
            };
            for i in (0..VALUES / 2).step_by(8) {
                let (r, m, c, s) = load(i);
                let even = _mm256_sub_ps(_mm256_mul_ps(m, s), _mm256_mul_ps(r, c));
                let (r, m, c, s) = load(H - 8 - i);
                let odd = _mm256_add_ps(_mm256_mul_ps(r, s), _mm256_mul_ps(m, c));
                let odd = _mm256_permutevar8x32_ps(odd, _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0));
                let (lo, hi) = (_mm256_unpacklo_ps(even, odd), _mm256_unpackhi_ps(even, odd));
                _mm256_storeu_ps(f.as_mut_ptr().add(2 * i), _mm256_permute2f128_ps(lo, hi, 0x20));
                _mm256_storeu_ps(f.as_mut_ptr().add(2 * i + 8), _mm256_permute2f128_ps(lo, hi, 0x31));
            }
        }
        for i in 0..BANDS {
            let r = EDGE[i] * 8..EDGE[i + 1] * 8;
            let mut e = (1e-27 + dot(&f[r.clone()], &f[r.clone()])).sqrt();
            // a sample that is no number must not stay in what the next packets refer to
            if !e.is_finite() { e = 1e-13; f[r.clone()].fill(0.0); }
            level[i] = e;
            log[i] = e.log2() - MEAN[i];
            if i < FILLED { let g = 1.0 / e; for (o, v) in out[ch][r.clone()].iter_mut().zip(&f[r]) { *o = v * g; } }
        }
    }

    /// The loudness of the bands in steps of 6 dB, each as the difference to what the decoder expects
    fn loudness(&mut self, ec: &mut Coder, log: &mut [[f32; BANDS]; 2], error: &mut [[f32; BANDS]; 2], total: i32, len: usize) {
        let mut moved = 0f32;
        for c in 0..2 {
            for i in 0..BANDS {
                // a level that stays keeps the same error: better than one that flickers
                if (log[c][i] - self.old[c][i]).abs() < 2.0 { log[c][i] -= self.off[c][i] * 0.25; }
                moved += (log[c][i] - self.old[c][i]).powi(2);
            }
        }
        let alone = self.fresh || self.alone > (2 * 2 * BANDS) as f32;
        let moved = moved.min(200.0);
        self.alone = if alone { moved } else { 0.25 * self.alone + moved };
        ec.bit(alone, 3);
        let (coef, beta, model) = if alone { (0.0, 4915.0 / 32768.0, &INTRA) } else { (0.5, 6554.0 / 32768.0, &INTER) };
        let fall = 16f32.min(len as f32 * 0.125);
        let mut prev = [0f32; 2];
        for i in 0..BANDS {
            for c in 0..2 {
                let x = log[c][i];
                let old = self.old[c][i].max(-9.0);
                let f = x - coef * old - prev[c];
                let mut q = (0.5 + f).floor() as i32;
                let bound = self.old[c][i].max(-28.0) - fall;
                if q < 0 && x < bound { q = (q + (bound - x) as i32).min(0); }
                let left = total - ec.tell() - 6 * (BANDS - i) as i32;
                if i != 0 && left < 24 { q = q.min(1); }
                if i != 0 && left < 16 { q = q.max(-1); }
                ec.laplace(&mut q, (model[2 * i] as u32) << 7, (model[2 * i + 1] as u32) << 6);
                let q = q as f32;
                error[c][i] = f - q;
                self.old[c][i] = coef * old + prev[c] + q;
                prev[c] += q - beta * q;
            }
        }
    }
}

/// How far the bits lean towards the bass, 0..=10
fn trim(log: &[[f32; BANDS]; 2], alike: &[f32; BANDS]) -> usize {
    let same = (alike[..8].iter().sum::<f32>() / 8.0).abs().min(1.0);
    let mut t = 5.0 + (0.75 * (1.001 - same * same).log2()).max(-4.0);
    let mut lean = 0f32;
    for l in log { for (i, v) in l[..BANDS - 1].iter().enumerate() { lean += v * (2 + 2 * i as i32 - BANDS as i32) as f32; } }
    t -= ((lean / (2 * (BANDS - 1)) as f32 + 1.0) / 6.0).clamp(-2.0, 2.0);
    ((0.5 + t).floor() as i32).clamp(0, 10) as usize
}

struct Shares { bits: [i32; BANDS], fine: [i32; BANDS], later: [bool; BANDS], balance: i32, coded: usize }

const fn width(j: usize) -> i32 { (EDGE[j + 1] - EDGE[j]) as i32 }
/// most and fewest bits of a band, and `ALLOC` for its width; both sides, in 1/8 bit
static CAP: [i32; BANDS] = { let mut t = [0; BANDS]; let mut i = 0; while i < BANDS { t[i] = ((CAPS[i] + 64) * 2 * (width(i) << LM)) >> 2; i += 1; } t };
static LEAST: [i32; BANDS] = { let mut t = [0; BANDS]; let mut i = 0; while i < BANDS { let l = ((3 * width(i)) << LM << EIGHTH) >> 4; t[i] = if l > 2 << EIGHTH { l } else { 2 << EIGHTH }; i += 1; } t };
static SHARE: [[i32; BANDS]; 11] = {
    let mut t = [[0; BANDS]; 11];
    let mut v = 0;
    while v < 11 { let mut j = 0; while j < BANDS { t[v][j] = (2 * width(j) * ALLOC[v][j]) << LM >> 2; j += 1; } v += 1; }
    t
};
/// Which band gets how many bits (section 4.3.3). The decoder does the same sum, so every step has to be as it is.
fn share_out(ec: &mut Coder, total: i32, trim: i32) -> Shares {
    const C: i32 = 2;
    let mut total = total.max(0) - 8;                    // 1 bit: "no more bands are left out"
    let mut shared = LOG2_FRAC[BANDS];
    total -= shared + 8;                                 // where sharing begins, and 1 bit: "left and right apart?"
    let (cap, least) = (&CAP, &LEAST);
    let lean: [i32; BANDS] = std::array::from_fn(|j| (C * width(j) * (trim - 5 - LM) * (BANDS - j - 1) as i32 * (1 << (LM + EIGHTH))) >> 6);
    let of = |v: usize, j: usize| { let b = SHARE[v][j]; if b > 0 { (b + lean[j]).max(0) } else { b } };
    let floor = C << EIGHTH;
    let sum = |b: &[i32; BANDS]| {
        // bands at the top that get too little get next to nothing
        let top = (0..BANDS).rev().find(|&j| b[j] >= least[j]).map_or(0, |j| j + 1);
        let s: i32 = b[..top].iter().zip(cap).map(|(b, c)| *b.min(c)).sum();
        s + b[top..].iter().map(|b| if *b >= floor { floor } else { 0 }).sum::<i32>()
    };
    let (mut lo, mut hi) = (1usize, ALLOC.len() - 1);
    loop {
        let mid = (lo + hi) >> 1;
        if sum(&std::array::from_fn(|j| of(mid, j))) > total { hi = mid - 1; } else { lo = mid + 1; }
        if lo > hi { break; }
    }
    let (low, high) = (lo - 1, lo);
    let one: [i32; BANDS] = std::array::from_fn(|j| of(low, j));
    let two: [i32; BANDS] = std::array::from_fn(|j| ((if high >= ALLOC.len() { cap[j] } else { of(high, j) }) - one[j]).max(0));
    let (mut lo, mut hi) = (0, 64);
    for _ in 0..6 { let mid = (lo + hi) >> 1; if sum(&std::array::from_fn(|j| one[j] + ((mid * two[j]) >> 6))) > total { hi = mid; } else { lo = mid; } }
    let mut bits = [0i32; BANDS];
    let (mut used, mut done) = (0, false);
    for j in (0..BANDS).rev() {
        let mut b = one[j] + ((lo * two[j]) >> 6);
        if b < least[j] && !done { b = if b >= floor { floor } else { 0 }; } else { done = true; }
        bits[j] = b.min(cap[j]);
        used += bits[j];
    }
    // leave out bands from the top
    let mut coded = BANDS;
    loop {
        let j = coded - 1;
        if j == 0 { total += 8; break; }
        let left = total - used;
        let each = left / EDGE[coded] as i32;
        let rem = (left - EDGE[coded] as i32 * each - EDGE[j] as i32).max(0);
        let mut b = bits[j] + each * width(j) + rem;
        if b >= least[j].max(floor + 8) {
            if j < FILLED { ec.bit(true, 1); break; }
            ec.bit(false, 1);
            used += 8;
            b -= 8;
        }
        used -= bits[j] + shared;
        shared = LOG2_FRAC[j];
        used += shared;
        bits[j] = if b >= floor { floor } else { 0 };
        used += bits[j];
        coded -= 1;
    }
    ec.uint(coded as u32, coded as u32 + 1);              // the sides never share one signal
    ec.bit(false, 1);                                    // they are written as middle and difference
    // the rest, evenly
    let mut left = total - used;
    let each = left / EDGE[coded] as i32;
    left -= EDGE[coded] as i32 * each;
    for (j, b) in bits[..coded].iter_mut().enumerate() { let t = left.min(width(j)); *b += each * width(j) + t; left -= t; }
    let (mut fine, mut later, mut balance) = ([0i32; BANDS], [false; BANDS], 0);
    for j in 0..coded {
        let n = width(j) << LM;
        let bit = bits[j] + balance;
        let mut over = (bit - cap[j]).max(0);
        bits[j] = bit - over;
        let den = C * n + 1;
        let nlog = den * (LOG_N[j] + (LM << EIGHTH));
        let mut offset = (nlog >> 1) - den * 21;
        if bits[j] + offset < (den * 2) << EIGHTH { offset += nlog >> 2; } else if bits[j] + offset < (den * 3) << EIGHTH { offset += nlog >> 3; }
        let mut e = ((bits[j] + offset + (den << (EIGHTH - 1))).max(0) / den) >> EIGHTH;
        if C * e > bits[j] >> EIGHTH { e = bits[j] >> 1 >> EIGHTH; }
        fine[j] = e.min(8);
        later[j] = fine[j] * (den << EIGHTH) >= bits[j] + offset;
        bits[j] -= (C * fine[j]) << EIGHTH;
        if over > 0 {
            let more = (over >> (1 + EIGHTH)).min(8 - fine[j]);
            fine[j] += more;
            let more = (more * C) << EIGHTH;
            later[j] = more >= over - balance;
            over -= more;
        }
        balance = over;
    }
    for j in coded..BANDS { fine[j] = bits[j] >> 1 >> EIGHTH; bits[j] = 0; later[j] = fine[j] < 1; }
    Shares { bits, fine, later, balance, coded }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
fn add8(v: std::arch::x86_64::__m256) -> f32 {
    use std::arch::x86_64::*;
    let s = _mm_add_ps(_mm256_castps256_ps128(v), _mm256_extractf128_ps(v, 1));
    let s = _mm_add_ps(s, _mm_movehl_ps(s, s));
    _mm_cvtss_f32(_mm_add_ss(s, _mm_movehdup_ps(s)))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let ((ca, a), (cb, b)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    let mut rest = 0f32;
    for (x, y) in a.iter().zip(b) { rest += x * y; }
    let mut s = _mm256_setzero_ps();
    // SAFETY: chunks of 8
    for (x, y) in ca.iter().zip(cb) { s = unsafe { _mm256_fmadd_ps(_mm256_loadu_ps(x.as_ptr()), _mm256_loadu_ps(y.as_ptr()), s) }; }
    add8(s) + rest
}

/// `dot` of a signal with itself; what is left behind the last whole eight in one go as well
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
#[inline]
fn energy(a: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let whole = a.len() & !7;
    // SAFETY: chunks of 8, and behind them only as many values as there are
    unsafe {
        let v = _mm256_maskload_ps(a.as_ptr().add(whole), _mm256_loadu_si256(LAST.as_ptr().add(8 - (a.len() - whole)) as *const __m256i));
        let mut s = _mm256_mul_ps(v, v);
        for x in a.as_chunks::<8>().0 { let v = _mm256_loadu_ps(x.as_ptr()); s = _mm256_fmadd_ps(v, v, s); }
        add8(s)
    }
}

/// How many of the `most` prices from `at` on are below `want`. They rise, so it is the place of the first that is not.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi1")]
#[inline]
fn cheaper(at: usize, most: usize, want: i32) -> usize {
    use std::arch::x86_64::*;
    if want > 255 { return most; }
    assert!(at + 40 <= PRICES.len() && most <= 40);
    let w = _mm256_set1_epi8(want as i8);
    // SAFETY: 40 bytes from `at` on are there
    let (a, b) = unsafe { (_mm256_loadu_si256(PRICES.as_ptr().add(at) as *const __m256i), _mm_loadl_epi64(PRICES.as_ptr().add(at + 32) as *const __m128i)) };
    let a = _mm256_movemask_epi8(_mm256_cmpeq_epi8(_mm256_max_epu8(a, w), a)) as u32 as u64;
    let b = _mm_movemask_epi8(_mm_cmpeq_epi8(_mm_max_epu8(b, _mm256_castsi256_si128(w)), b)) as u64 & 255;
    (a | b << 32 | 1 << most).trailing_zeros() as usize
}

/// from place 8 - k on: the first k of 8 values
static LAST: [i32; 16] = [-1, -1, -1, -1, -1, -1, -1, -1, 0, 0, 0, 0, 0, 0, 0, 0];

#[cfg(target_arch = "x86_64")]
impl Band<'_, '_> {
    /// One band of both sides. `alike`: their product, both have the length 1
    #[target_feature(enable = "avx2,fma,bmi1,bmi2,lzcnt")]
    fn stereo(&mut self, l: &mut [f32], r: &mut [f32], mut b: i32, alike: f32, level: [f32; 2]) {
        let n = l.len() as i32;
        let cap = LOG_N[self.i] + LM * 8;
        let q = steps(n, b, (cap >> 1) - 4, cap);
        let tell = self.ec.tell8();
        let one = |l: &mut [f32], r: &[f32], flip: f32| {
            let g = 1.0 / (1e-15 + (level[0] * level[0] + level[1] * level[1]).sqrt());
            let (a1, a2) = (level[0] * g, level[1] * g * flip);
            for (x, y) in l.iter_mut().zip(r) { *x = a1 * *x + a2 * *y; }
        };
        let mut at = 0;
        if q != 1 {
            let t = angle((1.0 + alike).max(0.0), (1.0 - alike).max(0.0));
            let v = (t * q + 8192) >> 14;
            // three times as likely up to the middle
            let half = q / 2;
            let of = 3 * (half + 1) + half;
            if v <= half { self.ec.range(3 * v as u32, 3 * (v + 1) as u32, of as u32); } else { let lo = (v - 1 - half + (half + 1) * 3) as u32; self.ec.range(lo, lo + 1, of as u32); }
            at = v;
            if v == 0 { one(l, r, 1.0); } else {
                const S: f32 = std::f32::consts::FRAC_1_SQRT_2;
                for (x, y) in l.iter_mut().zip(r.iter_mut()) { let (p, q) = (*x * S, *y * S); *x = p + q; *y = q - p; }
            }
        } else {
            let flip = alike < 0.0 && b > 16 && self.left > 16;
            one(l, r, if flip { -1.0 } else { 1.0 });
            if b > 16 && self.left > 16 { self.ec.bit(flip, 2); }
        }
        let spent = self.ec.tell8() - tell;
        b -= spent;
        self.halves(l, r, n, b, spent, at, q, LM);
    }

    /// The bits that are left for two halves, the one that gets more first. Which one that is is as good as random: they
    /// change places without a branch. `v` of `q`: how loud the second one is
    #[target_feature(enable = "avx2,fma,bmi1,bmi2,lzcnt")]
    #[allow(clippy::too_many_arguments)]
    fn halves(&mut self, x: &[f32], y: &[f32], n: i32, b: i32, spent: i32, v: i32, q: i32, lm: i32) {
        let mb = b.min((b - tilt(self.leans, n, v, q)) / 2).max(0);
        let sb = b - mb;
        self.left -= spent;
        let before = self.left;
        let swap = (mb < sb) as usize;
        let (parts, bits) = ([x, y], [mb, sb]);
        self.part(parts[swap], bits[swap], lm);
        let spare = bits[swap] - (before - self.left);
        let more = if spare > 24 && v != [0, q][swap] { spare - 24 } else { 0 };
        self.part(parts[swap ^ 1], bits[swap ^ 1] + more, lm);
    }

    /// One signal: as pulses, or cut in two when it has more bits than one number can hold
    #[target_feature(enable = "avx2,fma,bmi1,bmi2,lzcnt")]
    fn part(&mut self, x: &[f32], mut b: i32, lm: i32) {
        if b <= 0 { return; }
        let n = x.len();
        let at = PRICE_AT[(lm + 1) as usize][self.i] as usize;
        let price = &PRICES[at..];
        let most = price[0] as usize;
        if lm != -1 && b > price[most] as i32 + 12 && n > 2 {
            let (x, y) = x.split_at(n / 2);
            let (n, lm) = (n as i32 / 2, lm - 1);
            let cap = LOG_N[self.i] + lm * 8;
            let q = steps(n, b, (cap >> 1) - 4, cap);
            let tell = self.ec.tell8();
            let mut v = 0;
            if q != 1 {
                let t = angle(1e-15 + energy(x), 1e-15 + energy(y));
                v = (t * q + 8192) >> 14;
                let half = q >> 1;
                let of = (half + 1) * (half + 1);
                let far = (v > half) as i32;
                let w = [v, q - v][far as usize] + 1;
                let lo = [(w * (w - 1)) >> 1, of - ((w * (w + 1)) >> 1)][far as usize];
                self.ec.range(lo as u32, (lo + w) as u32, of as u32);
            }
            let spent = self.ec.tell8() - tell;
            b -= spent;
            return self.halves(x, y, n, b, spent, v, q, lm);
        }
        // the number of pulses whose price is nearest
        let want = b - 1;
        let lo = cheaper(at + 1, most, want);
        let hi = (lo + 1).min(most);
        let below = if lo == 0 { -1 } else { price[lo] as i32 };
        let mut q = if want - below <= price[hi] as i32 - want { lo } else { hi };
        let cost = |q: usize| if q == 0 { 0 } else { price[q] as i32 + 1 };
        self.left -= cost(q);
        while self.left < 0 && q > 0 { self.left += cost(q); q -= 1; self.left -= cost(q); }
        if q == 0 { return; }
        let k = if q < 8 { q } else { (8 + (q & 7)) << ((q >> 3) - 1) };
        match n {
            2..=8 => self.few::<1>(x, k as i32),
            9..=16 => self.few::<2>(x, k as i32),
            17..=24 => self.few::<3>(x, k as i32),
            _ => self.search(x, k as i32),
        }
        // the number of this pattern among all that there are
        let y = &self.pulses[..n];
        let mut i = (y[n - 1] < 0) as u32;
        let mut p = y[n - 1].unsigned_abs() as usize;
        // the signs are as good as random: no branch that depends on them
        let mut from = y[..n - 1].iter().rev();
        for (w, v) in WAYS[2..].iter().zip(&mut from) {
            i = i.wrapping_add(w[p & 255]);
            p += v.unsigned_abs() as usize;
            i = i.wrapping_add(w[(p + 1) & 255] & (v >> 31) as u32);
        }
        // more than 15 places: fewer than 15 pulses then
        for (m, v) in (16..256).zip(from) {
            i = i.wrapping_add(WAYS[p & 15][m]);
            p += v.unsigned_abs() as usize;
            i = i.wrapping_add(WAYS[(p + 1) & 15][m] & (v >> 31) as u32);
        }
        debug_assert_eq!(p, k);
        self.ec.uint(i, ways(n, k).wrapping_add(ways(n, k + 1)));
    }

    /// `search` for at most 24 values, V times 8: nearly all there are. Everything stays in registers. Whether there is a pulse
    /// too many or too few, or neither, is as good as random: that step is always done, with nothing to add if nothing is to be.
    #[target_feature(enable = "avx2,fma,bmi1,bmi2,lzcnt")]
    fn few<const V: usize>(&mut self, x: &[f32], k: i32) {
        use std::arch::x86_64::*;
        let n = x.len();
        assert!(V >= 1 && n > V * 8 - 8 && n <= V * 8 && V <= 3);
        // SAFETY: `x` is read below n only, and `pulses` has more than 24 places
        unsafe {
            let (none, abs) = (_mm256_setzero_ps(), _mm256_castsi256_ps(_mm256_set1_epi32(0x7fff_ffff)));
            let inside = _mm256_loadu_si256(LAST.as_ptr().add(V * 8 - n) as *const __m256i);
            let (mut v, mut mag, mut s) = ([none; V], [none; V], none);
            for j in 0..V {
                v[j] = if j + 1 < V { _mm256_loadu_ps(x.as_ptr().add(j * 8)) } else { _mm256_maskload_ps(x.as_ptr().add(j * 8), inside) };
                mag[j] = _mm256_and_ps(abs, v[j]);
                s = _mm256_add_ps(s, mag[j]);
            }
            let mut sum = add8(s);
            if !(sum > 1e-15 && sum < 64.0) { mag = [none; V]; mag[0] = _mm256_setr_ps(1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0); sum = 1.0; }
            let g = _mm256_set1_ps(k as f32 / sum);
            let (mut y, mut xy, mut yy, mut cnt) = ([_mm256_setzero_si256(); V], none, none, _mm256_setzero_si256());
            for j in 0..V {
                y[j] = _mm256_cvtps_epi32(_mm256_mul_ps(mag[j], g));
                let f = _mm256_cvtepi32_ps(y[j]);
                cnt = _mm256_add_epi32(cnt, y[j]);
                xy = _mm256_fmadd_ps(mag[j], f, xy);
                yy = _mm256_fmadd_ps(f, f, yy);
            }
            let c = _mm_add_epi32(_mm256_castsi256_si128(cnt), _mm256_extracti128_si256(cnt, 1));
            let c = _mm_add_epi32(c, _mm_shuffle_epi32(c, 0b01_00_11_10));
            let c = _mm_add_epi32(c, _mm_shuffle_epi32(c, 0b10_11_00_01));
            let mut left = k - _mm_cvtsi128_si32(c);
            let (mut xy, mut yy) = (add8(xy), add8(yy));
            let way = left.signum();
            let (one, put) = (_mm256_set1_ps(way as f32), _mm256_set1_epi32(-((way > 0) as i32)));
            let first = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
            loop {
                yy += 1.0;
                let (vxy, vyy) = (_mm256_set1_ps(xy), _mm256_set1_ps(yy));
                let (mut best, mut at, mut here) = (none, _mm256_setzero_si256(), first);
                for j in 0..V {
                    let f = _mm256_cvtepi32_ps(y[j]);
                    // how far the pattern then points the way `x` does
                    let r = _mm256_mul_ps(_mm256_fmadd_ps(one, mag[j], vxy), _mm256_rsqrt_ps(_mm256_max_ps(_mm256_fmadd_ps(one, _mm256_add_ps(f, f), vyy), _mm256_set1_ps(1e-3))));
                    // one is put anywhere inside, or taken away where there are some
                    let mut may = _mm256_or_si256(put, _mm256_cmpgt_epi32(y[j], _mm256_setzero_si256()));
                    if j + 1 == V { may = _mm256_and_si256(may, inside); }
                    let r = _mm256_and_ps(r, _mm256_castsi256_ps(may));
                    let better = _mm256_cmp_ps(r, best, _CMP_GT_OQ);
                    best = _mm256_max_ps(best, r);
                    at = _mm256_blendv_epi8(at, here, _mm256_castps_si256(better));
                    here = _mm256_add_epi32(here, _mm256_set1_epi32(8));
                }
                let h = _mm256_max_ps(best, _mm256_permute2f128_ps(best, best, 1));
                let h = _mm256_max_ps(h, _mm256_permute_ps(h, 0b01_00_11_10));
                let h = _mm256_max_ps(h, _mm256_permute_ps(h, 0b10_11_00_01));
                let lane = _mm256_movemask_ps(_mm256_cmp_ps(best, h, _CMP_EQ_OQ)).trailing_zeros() & 7;
                let place = _mm256_permutevar8x32_epi32(at, _mm256_castsi128_si256(_mm_cvtsi32_si128(lane as i32)));
                let (place, by) = (_mm256_broadcastd_epi32(_mm256_castsi256_si128(place)), _mm256_set1_epi32(way));
                let mut here = first;
                left -= way;
                if left != 0 {
                    let (mut m, mut f) = (none, none);
                    let mut here = first;
                    for j in 0..V {
                        let hit = _mm256_castsi256_ps(_mm256_cmpeq_epi32(here, place));
                        m = _mm256_or_ps(m, _mm256_and_ps(hit, mag[j]));
                        f = _mm256_or_ps(f, _mm256_and_ps(hit, _mm256_cvtepi32_ps(y[j])));
                        here = _mm256_add_epi32(here, _mm256_set1_epi32(8));
                    }
                    xy += way as f32 * add8(m);
                    yy += way as f32 * 2.0 * add8(f);
                }
                for y in &mut y {
                    *y = _mm256_add_epi32(*y, _mm256_and_si256(_mm256_cmpeq_epi32(here, place), by));
                    here = _mm256_add_epi32(here, _mm256_set1_epi32(8));
                }
                if left == 0 { break; }
            }
            for j in 0..V {
                let s = _mm256_srai_epi32(_mm256_castps_si256(v[j]), 31);
                _mm256_storeu_si256(self.pulses.as_mut_ptr().add(j * 8) as *mut __m256i, _mm256_sub_epi32(_mm256_xor_si256(y[j], s), s));
            }
        }
    }

    /// `k` pulses that point the way `x` does. Rounding to the nearest gets within a pulse or two of `k`; those are put, or
    /// taken away, where it helps most. As close as libopus' search, which starts lower and puts the rest one by one.
    #[target_feature(enable = "avx2,fma,bmi1,bmi2,lzcnt")]
    fn search(&mut self, x: &[f32], k: i32) {
        use std::arch::x86_64::*;
        let n = x.len();
        let m = n.div_ceil(8) * 8;
        assert!(n >= 2 && m <= 184);
        let (mag, twice, out) = (self.mag.as_mut_ptr(), self.twice.as_mut_ptr(), self.pulses.as_mut_ptr());
        // SAFETY: every place is below m, and there are 184 of each; `x` is read below n only
        unsafe {
            let abs = _mm256_castsi256_ps(_mm256_set1_epi32(0x7fff_ffff));
            let mut s = _mm256_setzero_ps();
            for j in (0..m - 8).step_by(8) {
                let v = _mm256_and_ps(abs, _mm256_loadu_ps(x.as_ptr().add(j)));
                _mm256_storeu_ps(mag.add(j), v);
                s = _mm256_add_ps(s, v);
            }
            // the last 1 to 8 values, and zeros
            let mask = _mm256_loadu_si256(LAST.as_ptr().add(m - n) as *const __m256i);
            let last = _mm256_maskload_ps(x.as_ptr().add(m - 8), mask);
            let v = _mm256_and_ps(abs, last);
            _mm256_storeu_ps(mag.add(m - 8), v);
            let mut sum = add8(_mm256_add_ps(s, v));
            if !(sum > 1e-15 && sum < 64.0) { for j in 0..m { *mag.add(j) = (j == 0) as i32 as f32; } sum = 1.0; }
            let g = _mm256_set1_ps(k as f32 / sum);
            let (mut xy, mut yy, mut cnt) = (_mm256_setzero_ps(), _mm256_setzero_ps(), _mm256_setzero_si256());
            for j in (0..m).step_by(8) {
                let v = _mm256_loadu_ps(mag.add(j));
                let i = _mm256_cvtps_epi32(_mm256_mul_ps(v, g));
                let y = _mm256_cvtepi32_ps(i);
                cnt = _mm256_add_epi32(cnt, i);
                xy = _mm256_fmadd_ps(v, y, xy);
                yy = _mm256_fmadd_ps(y, y, yy);
                _mm256_storeu_si256(out.add(j) as *mut __m256i, i);
                _mm256_storeu_ps(twice.add(j), _mm256_add_ps(y, y));
            }
            let c = _mm_add_epi32(_mm256_castsi256_si128(cnt), _mm256_extracti128_si256(cnt, 1));
            let c = _mm_add_epi32(c, _mm_shuffle_epi32(c, 0b01_00_11_10));
            let c = _mm_add_epi32(c, _mm_shuffle_epi32(c, 0b10_11_00_01));
            let mut left = k - _mm_cvtsi128_si32(c);
            let (mut xy, mut yy) = (add8(xy), add8(yy));
            let first = _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7);
            let put = left > 0;
            // never beyond the end (one is taken away only where there are some)
            if left > 0 { _mm256_storeu_ps(mag.add(m - 8), _mm256_blendv_ps(_mm256_set1_ps(-100.0), _mm256_loadu_ps(mag.add(m - 8)), _mm256_castsi256_ps(mask))); }
            while left != 0 {
                yy += 1.0;
                let (vxy, vyy) = (_mm256_set1_ps(xy), _mm256_set1_ps(yy));
                let (mut best, mut at, mut here) = (_mm256_setzero_ps(), _mm256_setzero_si256(), first);
                for j in (0..m).step_by(8) {
                    let (v, y) = (_mm256_loadu_ps(mag.add(j)), _mm256_loadu_ps(twice.add(j)));
                    // how far the pattern then points the way `x` does
                    let r = if put { _mm256_mul_ps(_mm256_add_ps(vxy, v), _mm256_rsqrt_ps(_mm256_add_ps(vyy, y))) } else {
                        let r = _mm256_mul_ps(_mm256_sub_ps(vxy, v), _mm256_rsqrt_ps(_mm256_max_ps(_mm256_sub_ps(vyy, y), _mm256_set1_ps(1e-3))));
                        _mm256_and_ps(r, _mm256_cmp_ps(y, _mm256_setzero_ps(), _CMP_GT_OQ))
                    };
                    let better = _mm256_cmp_ps(r, best, _CMP_GT_OQ);
                    best = _mm256_max_ps(best, r);
                    at = _mm256_blendv_epi8(at, here, _mm256_castps_si256(better));
                    here = _mm256_add_epi32(here, _mm256_set1_epi32(8));
                }
                let h = _mm256_max_ps(best, _mm256_permute2f128_ps(best, best, 1));
                let h = _mm256_max_ps(h, _mm256_permute_ps(h, 0b01_00_11_10));
                let h = _mm256_max_ps(h, _mm256_permute_ps(h, 0b10_11_00_01));
                let lane = _mm256_movemask_ps(_mm256_cmp_ps(best, h, _CMP_EQ_OQ)).trailing_zeros() as usize & 7;
                let mut lanes = [0i32; 8];
                _mm256_storeu_si256(lanes.as_mut_ptr() as *mut __m256i, at);
                let mut i = lanes[lane] as usize;
                if i >= n || (!put && *out.add(i) <= 0) { i = (0..n).find(|&i| put || *out.add(i) > 0).unwrap_or(0); }
                if put { xy += *mag.add(i); yy += *twice.add(i); *twice.add(i) += 2.0; *out.add(i) += 1; left -= 1; }
                else { xy -= *mag.add(i); yy -= *twice.add(i); *twice.add(i) -= 2.0; *out.add(i) -= 1; left += 1; }
            }
            for j in (0..m).step_by(8) {
                let v = if j + 8 < m { _mm256_loadu_ps(x.as_ptr().add(j)) } else { last };
                let s = _mm256_srai_epi32(_mm256_castps_si256(v), 31);
                let y = _mm256_loadu_si256(out.add(j) as *const __m256i);
                _mm256_storeu_si256(out.add(j) as *mut __m256i, _mm256_sub_epi32(_mm256_xor_si256(y, s), s));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use audiopus_sys as opus;

    /// what libopus' decoder makes of the packets; fails when it does not end each of them in the state the encoder did
    struct Ear(*mut opus::OpusDecoder);
    impl Ear {
        fn new() -> Self { let mut e = 0; Self(unsafe { opus::opus_decoder_create(48_000, 2, &mut e) }) }
        fn hear(&mut self, packet: &[u8], range: Option<u32>) -> Vec<f32> {
            let mut pcm = vec![0f32; N * 2];
            let n = unsafe { opus::opus_decode_float(self.0, packet.as_ptr(), packet.len() as i32, pcm.as_mut_ptr(), N as i32, 0) };
            assert_eq!(n, N as i32);
            let mut r = 0u32;
            unsafe { opus::opus_decoder_ctl(self.0, 4031, &mut r as *mut u32); }
            if let Some(range) = range { assert_eq!(r, range, "the decoder reads something else than was written"); }
            pcm
        }
    }
    impl Drop for Ear { fn drop(&mut self) { unsafe { opus::opus_decoder_destroy(self.0) } } }

    fn noise(seed: &mut u32) -> f32 { *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); (*seed >> 8) as f32 / 8_388_608.0 - 1.0 }
    /// chords, a bass, hits and a hiss, wide
    fn song(frames: usize) -> Vec<f32> {
        let (mut s, mut low) = (7u32, 0f32);
        (0..frames * N).flat_map(|i| {
            let t = i as f32 / 48_000.0;
            let tone = |hz: f32, a: f32| (t * hz * std::f32::consts::TAU).sin() * a;
            let hit = (-(t % 0.5) * 30.0).exp();
            let n = noise(&mut s);
            low += (n - low) * 0.2;
            let mid = tone(55.0, 0.2) + tone(440.0, 0.08) + tone(554.4, 0.06) + tone(1318.5, 0.04) + low * hit * 0.4 + n * 0.004;
            let side = tone(660.0, 0.05) + tone(3520.0, 0.02) + noise(&mut s) * 0.004;
            [mid + side, mid - side]
        }).collect()
    }
    /// dB of what is wrong against what is right, once the packets are decoded
    fn wrong(pcm: &[f32], heard: &[f32], late: usize) -> f64 {
        let (mut e, mut p) = (0f64, 0f64);
        for i in 9_600..pcm.len() - late * 2 - 2 { e += (pcm[i] as f64 - heard[i + late * 2] as f64).powi(2); p += (pcm[i] as f64).powi(2); }
        10.0 * (e / p).log10()
    }

    #[test]
    fn every_packet_is_read_as_it_was_written() {
        let song = song(60);
        let mut s = 3u32;
        let kinds: Vec<(&str, Vec<f32>)> = vec![
            ("one side only", song.iter().enumerate().map(|(i, v)| if i % 2 == 0 { *v } else { 0.0 }).collect()),
            ("both the same", song.as_chunks::<2>().0.iter().flat_map(|f| [f[0], f[0]]).collect()),
            ("opposite", song.as_chunks::<2>().0.iter().flat_map(|f| [f[0], -f[0]]).collect()),
            ("full noise", (0..60 * N * 2).map(|_| noise(&mut s)).collect()),
            ("far too loud", song.iter().map(|v| v * 50.0).collect()),
            ("hardly there", song.iter().map(|v| v * 1e-5).collect()),
            ("clicks", (0..60 * N * 2).map(|i| if i % 7_001 == 0 { 1.0 } else { 0.0 }).collect()),
            ("silence in between", song.iter().enumerate().map(|(i, v)| if (i / (N * 10)).is_multiple_of(2) { *v } else { 0.0 }).collect()),
            ("no numbers", song.iter().enumerate().map(|(i, v)| match i { 20_000 => f32::NAN, 40_001 => f32::INFINITY, _ => *v }).collect()),
            ("song", song),
        ];
        for rate in [330_000, 384_000, 510_000] { assert!(LightEnc::new(rate).is_none(), "{rate}"); }
        for rate in [48_000, 96_000, 128_000, 144_000, 192_000, 256_000, 320_000] {
            for (what, pcm) in &kinds {
                let Some(mut e) = LightEnc::new(rate) else { return };
                let (mut ear, mut out) = (Ear::new(), [0u8; 1500]);
                for f in pcm.as_chunks::<{ N * 2 }>().0 {
                    let n = e.encode(f, &mut out);
                    assert!(n == 3 || n == (rate as usize / 400).clamp(120, MOST), "{what}, {rate}: {n} bytes");
                    assert!(ear.hear(&out[..n], Some(e.range)).iter().all(|v| v.is_finite()), "{what}, {rate}");
                }
            }
        }
    }

    #[test]
    fn it_sounds_no_worse_than_libopus() {
        let pcm = song(150);
        let Some(mut e) = LightEnc::new(192_000) else { return };
        let (mut ear, mut out, mut ours) = (Ear::new(), [0u8; 1500], Vec::new());
        for f in pcm.as_chunks::<{ N * 2 }>().0 { let n = e.encode(f, &mut out); ours.extend(ear.hear(&out[..n], Some(e.range))); }
        let (mut ear, mut theirs, mut err) = (Ear::new(), Vec::new(), 0);
        unsafe {
            let e = opus::opus_encoder_create(48_000, 2, 2049, &mut err);
            for (k, v) in [(4002, 192_000), (4006, 1), (4010, 0), (4004, 1105), (4024, 3002)] { opus::opus_encoder_ctl(e, k, v); }
            for f in pcm.as_chunks::<{ N * 2 }>().0 { let n = opus::opus_encode_float(e, f.as_ptr(), N as i32, out.as_mut_ptr(), 1500); theirs.extend(ear.hear(&out[..n as usize], None)); }
            opus::opus_encoder_destroy(e);
        }
        let (ours, theirs) = (wrong(&pcm, &ours, OVERLAP), wrong(&pcm, &theirs, 312));
        assert!(ours < -20.0 && ours < theirs + 1.0, "{ours:.1} dB, libopus {theirs:.1} dB");
    }

    #[test]
    fn a_listener_who_joins_late_hears_the_same_soon() {
        let pcm = song(60);
        let Some(mut e) = LightEnc::new(192_000) else { return };
        let (mut first, mut late, mut out) = (Ear::new(), Ear::new(), [0u8; 1500]);
        for (i, f) in pcm.as_chunks::<{ N * 2 }>().0.iter().enumerate() {
            if i == 30 { e.stand_alone(); }
            let n = e.encode(f, &mut out);
            let a = first.hear(&out[..n], Some(e.range));
            if i < 30 { continue; }
            let b = late.hear(&out[..n], Some(e.range));
            // the first packet lacks only what overlaps with the one before
            let from = if i == 30 { OVERLAP * 2 } else { 0 };
            if i > 31 { assert!(a[from..].iter().zip(&b[from..]).all(|(a, b)| (a - b).abs() < 1e-3), "packet {i}"); }
        }
    }

    #[test]
    fn room_that_is_too_small_is_refused() {
        let Some(mut e) = LightEnc::new(192_000) else { return };
        let pcm = song(1);
        assert_eq!(e.encode(&pcm, &mut [0u8; 479]), 0);
        assert_eq!(e.encode(&pcm, &mut [0u8; 480]), 480);
        e.set_bitrate(128_000);
        assert_eq!(e.encode(&pcm, &mut [0u8; 1500]), 320);
    }
}
