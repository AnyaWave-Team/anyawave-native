// Symphonia
// Copyright (c) 2019-2022 The Project Symphonia Developers.
//
// Previous Author: Kostya Shishkov <kostya.shiskov@gmail.com>
//
// This source file includes code originally written for the NihAV
// project. With the author's permission, it has been relicensed for,
// and ported to the Symphonia project.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Changed for AnyaWave, see README.md.

use symphonia_core::dsp::mdct::Imdct;

use crate::aac::common::*;
use crate::aac::window::*;

const SHORT_WIN_POINT0: usize = 512 - 64;
const SHORT_WIN_POINT1: usize = 512 + 64;

pub struct Dsp {
    kbd_long_win: [f32; 1024],
    kbd_short_win: [f32; 128],
    sine_long_win: [f32; 1024],
    sine_short_win: [f32; 128],
    imdct_long: Imdct,
    #[cfg(target_arch = "x86_64")]
    fast: Option<Box<fast::Long>>,
    imdct_short: Imdct,
    pcm_long: [f32; 2048],
    pcm_short: [f32; 1152],
}

impl Dsp {
    pub fn new() -> Self {
        let mut kbd_long_win: [f32; 1024] = [0.0; 1024];
        let mut kbd_short_win: [f32; 128] = [0.0; 128];
        generate_window(WindowType::KaiserBessel(4.0), 1.0, 1024, true, &mut kbd_long_win);
        generate_window(WindowType::KaiserBessel(6.0), 1.0, 128, true, &mut kbd_short_win);
        let mut sine_long_win: [f32; 1024] = [0.0; 1024];
        let mut sine_short_win: [f32; 128] = [0.0; 128];
        generate_window(WindowType::Sine, 1.0, 1024, true, &mut sine_long_win);
        generate_window(WindowType::Sine, 1.0, 128, true, &mut sine_short_win);

        Self {
            kbd_long_win,
            kbd_short_win,
            sine_long_win,
            sine_short_win,
            imdct_long: Imdct::new_scaled(1024, 1.0 / 2048.0),
            #[cfg(target_arch = "x86_64")]
            fast: fast::Long::new(1.0 / 2048.0).map(Box::new),
            imdct_short: Imdct::new_scaled(128, 1.0 / 256.0),
            pcm_long: [0.0; 2048],
            pcm_short: [0.0; 1152],
        }
    }

    #[allow(clippy::cognitive_complexity)]
    pub fn synth(
        &mut self,
        coeffs: &[f32; 1024],
        delay: &mut [f32; 1024],
        seq: u8,
        window_shape: bool,
        prev_window_shape: bool,
        dst: &mut [f32],
    ) {
        let (long_win, short_win) = match window_shape {
            true => (&self.kbd_long_win, &self.kbd_short_win),
            false => (&self.sine_long_win, &self.sine_short_win),
        };

        let (prev_long_win, prev_short_win) = match prev_window_shape {
            true => (&self.kbd_long_win, &self.kbd_short_win),
            false => (&self.sine_long_win, &self.sine_short_win),
        };

        #[cfg(target_arch = "x86_64")]
        if seq == ONLY_LONG_SEQUENCE {
            if let Some(f) = &mut self.fast {
                assert!(dst.len() >= 1024);
                // SAFETY: there is one only where the processor can do it, and `dst` is long enough.
                unsafe {
                    f.imdct(coeffs);
                    f.overlap(delay, prev_long_win, long_win, dst);
                }
                return;
            }
        }

        // Inverse MDCT
        if seq != EIGHT_SHORT_SEQUENCE {
            self.imdct_long.imdct(coeffs, &mut self.pcm_long);
        }
        else {
            for (ain, aout) in coeffs.chunks_exact(128).zip(self.pcm_long.chunks_exact_mut(256)) {
                self.imdct_short.imdct(ain, aout);
            }

            // Zero the eight short sequence buffer.
            self.pcm_short.fill(0.0);

            for (w, src) in self.pcm_long.chunks_exact(256).enumerate() {
                if w > 0 {
                    for i in 0..128 {
                        self.pcm_short[w * 128 + i] += src[i] * short_win[i];
                        self.pcm_short[w * 128 + i + 128] += src[i + 128] * short_win[127 - i];
                    }
                }
                else {
                    for i in 0..128 {
                        self.pcm_short[i] = src[i] * prev_short_win[i];
                        self.pcm_short[i + 128] = src[i + 128] * short_win[127 - i];
                    }
                }
            }
        }

        // Output new audio samples.
        match seq {
            ONLY_LONG_SEQUENCE | LONG_START_SEQUENCE => {
                for i in 0..1024 {
                    dst[i] = delay[i] + (self.pcm_long[i] * prev_long_win[i]);
                }
            }
            EIGHT_SHORT_SEQUENCE => {
                dst[..SHORT_WIN_POINT0].copy_from_slice(&delay[..SHORT_WIN_POINT0]);

                for i in SHORT_WIN_POINT0..1024 {
                    dst[i] = delay[i] + self.pcm_short[i - SHORT_WIN_POINT0];
                }
            }
            LONG_STOP_SEQUENCE => {
                dst[..SHORT_WIN_POINT0].copy_from_slice(&delay[..SHORT_WIN_POINT0]);

                for i in SHORT_WIN_POINT0..SHORT_WIN_POINT1 {
                    dst[i] = delay[i] + self.pcm_long[i] * prev_short_win[i - SHORT_WIN_POINT0];
                }
                for i in SHORT_WIN_POINT1..1024 {
                    dst[i] = delay[i] + self.pcm_long[i];
                }
            }
            _ => unreachable!(),
        };

        // Save delay for overlap.
        match seq {
            ONLY_LONG_SEQUENCE | LONG_STOP_SEQUENCE => {
                for i in 0..1024 {
                    delay[i] = self.pcm_long[i + 1024] * long_win[1023 - i];
                }
            }
            EIGHT_SHORT_SEQUENCE => {
                for i in 0..SHORT_WIN_POINT1 {
                    // Last part is already windowed.
                    delay[i] = self.pcm_short[i + 512 + 64];
                }

                delay[SHORT_WIN_POINT1..].fill(0.0);
            }
            LONG_START_SEQUENCE => {
                delay[..SHORT_WIN_POINT0]
                    .copy_from_slice(&self.pcm_long[1024..(SHORT_WIN_POINT0 + 1024)]);

                for i in SHORT_WIN_POINT0..SHORT_WIN_POINT1 {
                    delay[i] = self.pcm_long[i + 1024] * short_win[127 - (i - SHORT_WIN_POINT0)];
                }

                delay[SHORT_WIN_POINT1..].fill(0.0);
            }
            _ => unreachable!(),
        };
    }
}

/// The transform of one long block and its window, 8 values at a time: nearly every block is one. The sums are the same ones
/// in the same order, so what comes out is the same to the last bit.
#[cfg(target_arch = "x86_64")]
mod fast {
    use rustfft::{num_complex::Complex, Fft, FftPlanner};
    use std::arch::x86_64::*;
    use std::sync::Arc;

    /// size of the complex transform
    const H: usize = 512;

    pub struct Long {
        fft: Arc<dyn Fft<f32>>,
        scratch: Vec<Complex<f32>>,
        x: [Complex<f32>; H],
        re: [f32; H],
        im: [f32; H],
        /// Of the four quarters of a block the first is the second backwards with a minus, and the third the fourth backwards.
        second: [f32; H],
        fourth: [f32; H],
    }

    #[target_feature(enable = "avx,avx2")]
    #[inline]
    unsafe fn backwards(v: __m256) -> __m256 {
        _mm256_permutevar8x32_ps(v, _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0))
    }
    /// the even and the odd places of 16 values
    #[target_feature(enable = "avx,avx2")]
    #[inline]
    unsafe fn split(p: *const f32) -> (__m256, __m256) {
        let (a, b) = (_mm256_loadu_ps(p), _mm256_loadu_ps(p.add(8)));
        let (a, b) = (_mm256_permute2f128_ps(a, b, 0x20), _mm256_permute2f128_ps(a, b, 0x31));
        (_mm256_shuffle_ps(a, b, 0b10_00_10_00), _mm256_shuffle_ps(a, b, 0b11_01_11_01))
    }
    #[target_feature(enable = "avx,avx2")]
    #[inline]
    unsafe fn join(p: *mut f32, even: __m256, odd: __m256) {
        let (lo, hi) = (_mm256_unpacklo_ps(even, odd), _mm256_unpackhi_ps(even, odd));
        _mm256_storeu_ps(p, _mm256_permute2f128_ps(lo, hi, 0x20));
        _mm256_storeu_ps(p.add(8), _mm256_permute2f128_ps(lo, hi, 0x31));
    }

    impl Long {
        /// None on a processor that cannot do it
        pub fn new(scale: f64) -> Option<Long> {
            if !is_x86_feature_detected!("avx") || !is_x86_feature_detected!("avx2") {
                return None;
            }
            let fft = FftPlanner::new().plan_fft_forward(H);
            let (mut re, mut im) = ([0.0; H], [0.0; H]);
            for k in 0..H {
                let theta = std::f64::consts::PI / (2 * H) as f64 * (1.0 / 8.0 + k as f64);
                re[k] = (scale.sqrt() * theta.cos()) as f32;
                im[k] = (scale.sqrt() * theta.sin()) as f32;
            }
            let zero = Complex::new(0.0, 0.0);
            let scratch = vec![zero; fft.get_inplace_scratch_len()];
            Some(Long { fft, scratch, x: [zero; H], re, im, second: [0.0; H], fourth: [0.0; H] })
        }

        #[target_feature(enable = "avx,avx2")]
        pub unsafe fn imdct(&mut self, spec: &[f32; 2 * H]) {
            // SAFETY: H is a whole number of eights; each place read or written is explained by that.
            let x = self.x.as_mut_ptr() as *mut f32;
            let minus = _mm256_set1_ps(-0.0);
            for i in (0..H).step_by(8) {
                let (even, _) = split(spec.as_ptr().add(2 * i));
                let (_, odd) = split(spec.as_ptr().add(2 * H - 16 - 2 * i));
                let odd = _mm256_xor_ps(minus, backwards(odd));
                let (c, s) = (_mm256_loadu_ps(self.re.as_ptr().add(i)), _mm256_loadu_ps(self.im.as_ptr().add(i)));
                let re = _mm256_sub_ps(_mm256_mul_ps(odd, s), _mm256_mul_ps(even, c));
                let im = _mm256_add_ps(_mm256_mul_ps(odd, c), _mm256_mul_ps(even, s));
                join(x.add(2 * i), re, im);
            }
            self.fft.process_with_scratch(&mut self.x, &mut self.scratch);
            let x = self.x.as_ptr() as *const f32;
            // Each value times its angle: the first half of them forwards, the second half from its end.
            let (cos, sin) = (self.re.as_ptr(), self.im.as_ptr());
            let turned = |i: usize| {
                let (r, m) = split(x.add(2 * i));
                let (c, s) = (_mm256_loadu_ps(cos.add(i)), _mm256_loadu_ps(sin.add(i)));
                (_mm256_add_ps(_mm256_mul_ps(c, r), _mm256_mul_ps(s, m)), _mm256_sub_ps(_mm256_mul_ps(s, r), _mm256_mul_ps(c, m)))
            };
            for i in (0..H / 2).step_by(8) {
                let (re, im) = turned(i);
                let (re2, im2) = turned(H - 8 - i);
                join(self.second.as_mut_ptr().add(2 * i), im, backwards(re2));
                join(self.fourth.as_mut_ptr().add(2 * i), re, backwards(im2));
            }
        }

        /// The first half is added to what the block before has left, the second half is kept for the next one.
        #[target_feature(enable = "avx,avx2")]
        pub unsafe fn overlap(&self, delay: &mut [f32; 2 * H], rise: &[f32; 2 * H], fall: &[f32; 2 * H], dst: &mut [f32]) {
            // SAFETY: all of them are 1024 long (`dst` at least), and i goes to 512 in eights.
            let (d, o) = (delay.as_mut_ptr(), dst.as_mut_ptr());
            let (rise, fall) = (rise.as_ptr(), fall.as_ptr());
            for i in (0..H).step_by(8) {
                let v = _mm256_loadu_ps(self.second.as_ptr().add(i));
                let back = 504 - i;
                let first = _mm256_mul_ps(backwards(v), _mm256_loadu_ps(rise.add(back)));
                _mm256_storeu_ps(o.add(back), _mm256_sub_ps(_mm256_loadu_ps(d.add(back)), first));
                let second = _mm256_mul_ps(v, _mm256_loadu_ps(rise.add(H + i)));
                _mm256_storeu_ps(o.add(H + i), _mm256_add_ps(_mm256_loadu_ps(d.add(H + i)), second));
            }
            for i in (0..H).step_by(8) {
                let v = _mm256_loadu_ps(self.fourth.as_ptr().add(i));
                // the window falls: it is read from its end
                _mm256_storeu_ps(d.add(504 - i), _mm256_mul_ps(backwards(v), backwards(_mm256_loadu_ps(fall.add(H + i)))));
                _mm256_storeu_ps(d.add(H + i), _mm256_mul_ps(v, backwards(_mm256_loadu_ps(fall.add(504 - i)))));
            }
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    /// Long blocks 8 values at a time and the old way, with every pair of windows
    #[test]
    fn both_ways_give_the_same() {
        let (mut new, mut old) = (Dsp::new(), Dsp::new());
        old.fast = None;
        if new.fast.is_none() {
            return;
        }
        let (mut d1, mut d2) = ([0f32; 1024], [0f32; 1024]);
        let (mut o1, mut o2) = ([0f32; 1024], [0f32; 1024]);
        let mut seed = 1u32;
        for n in 0..12 {
            let mut x = [0f32; 1024];
            for x in x.iter_mut() {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *x = (seed >> 8) as f32 / 8_388_608.0 - 1.0;
            }
            // A start, short and stop block in between: what is left over goes from one way to the other.
            let seq = match n {
                5 => LONG_START_SEQUENCE,
                6 => EIGHT_SHORT_SEQUENCE,
                7 => LONG_STOP_SEQUENCE,
                _ => ONLY_LONG_SEQUENCE,
            };
            new.synth(&x, &mut d1, seq, n & 1 != 0, n & 2 != 0, &mut o1);
            old.synth(&x, &mut d2, seq, n & 1 != 0, n & 2 != 0, &mut o2);
            // The same bits if both use the same FFT; without `opt-simd` the old way has one of its own.
            let peak = o2.iter().chain(&d2).fold(0f32, |m, v| m.max(v.abs()));
            let far = o1.iter().zip(&o2).chain(d1.iter().zip(&d2)).fold(0f32, |m, (a, b)| m.max((a - b).abs()));
            assert!(peak > 0.001 && far <= peak * 2e-6, "block {}: {} of {}", n, far, peak);
        }
    }
}
