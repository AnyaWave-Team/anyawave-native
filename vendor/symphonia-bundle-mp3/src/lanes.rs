// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Added for AnyaWave: 8 numbers that are added and multiplied at once. The transforms are written for any kind of number,
//! so 8 of them are done in the time of one, with the same sums in the same order: the result is the same to the last bit.

use std::arch::x86_64::*;
use std::ops::{Add, Mul, Sub};

#[inline(always)]
pub fn usable() -> bool {
    is_x86_feature_detected!("avx2") && is_x86_feature_detected!("avx")
}

/// Only to be used in functions that are compiled for AVX2.
#[derive(Copy, Clone)]
pub struct F8(pub __m256);

impl Add for F8 {
    type Output = F8;
    #[inline(always)]
    fn add(self, o: F8) -> F8 {
        // SAFETY: see above; the same for all of these.
        unsafe { F8(_mm256_add_ps(self.0, o.0)) }
    }
}
impl Sub for F8 {
    type Output = F8;
    #[inline(always)]
    fn sub(self, o: F8) -> F8 {
        unsafe { F8(_mm256_sub_ps(self.0, o.0)) }
    }
}
impl Mul<f32> for F8 {
    type Output = F8;
    #[inline(always)]
    fn mul(self, o: f32) -> F8 {
        unsafe { F8(_mm256_mul_ps(self.0, _mm256_set1_ps(o))) }
    }
}
impl F8 {
    #[inline(always)]
    pub unsafe fn load(p: *const f32) -> F8 {
        F8(_mm256_loadu_ps(p))
    }
    #[inline(always)]
    pub unsafe fn store(self, p: *mut f32) {
        _mm256_storeu_ps(p, self.0)
    }
    #[inline(always)]
    pub unsafe fn zero() -> F8 {
        F8(_mm256_setzero_ps())
    }
}

/// Rows to columns
#[inline(always)]
pub unsafe fn turn(r: [F8; 8]) -> [F8; 8] {
    let (a0, a1) = (_mm256_unpacklo_ps(r[0].0, r[1].0), _mm256_unpackhi_ps(r[0].0, r[1].0));
    let (a2, a3) = (_mm256_unpacklo_ps(r[2].0, r[3].0), _mm256_unpackhi_ps(r[2].0, r[3].0));
    let (a4, a5) = (_mm256_unpacklo_ps(r[4].0, r[5].0), _mm256_unpackhi_ps(r[4].0, r[5].0));
    let (a6, a7) = (_mm256_unpacklo_ps(r[6].0, r[7].0), _mm256_unpackhi_ps(r[6].0, r[7].0));
    let (b0, b1) = (_mm256_shuffle_ps(a0, a2, 0x44), _mm256_shuffle_ps(a0, a2, 0xee));
    let (b2, b3) = (_mm256_shuffle_ps(a1, a3, 0x44), _mm256_shuffle_ps(a1, a3, 0xee));
    let (b4, b5) = (_mm256_shuffle_ps(a4, a6, 0x44), _mm256_shuffle_ps(a4, a6, 0xee));
    let (b6, b7) = (_mm256_shuffle_ps(a5, a7, 0x44), _mm256_shuffle_ps(a5, a7, 0xee));
    [
        F8(_mm256_permute2f128_ps(b0, b4, 0x20)),
        F8(_mm256_permute2f128_ps(b1, b5, 0x20)),
        F8(_mm256_permute2f128_ps(b2, b6, 0x20)),
        F8(_mm256_permute2f128_ps(b3, b7, 0x20)),
        F8(_mm256_permute2f128_ps(b0, b4, 0x31)),
        F8(_mm256_permute2f128_ps(b1, b5, 0x31)),
        F8(_mm256_permute2f128_ps(b2, b6, 0x31)),
        F8(_mm256_permute2f128_ps(b3, b7, 0x31)),
    ]
}
