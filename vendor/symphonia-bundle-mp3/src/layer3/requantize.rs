// Symphonia
// Copyright (c) 2019-2022 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Changed for AnyaWave, see README.md.

use symphonia_core::errors::{decode_error, Result};
use super::bits::{Bits, Codebook};

use crate::common::FrameHeader;

use super::{codebooks, common::*, GranuleChannel};

use std::cmp::min;
use std::convert::TryInto;
use std::{f32, f64};

use lazy_static::lazy_static;

use log::debug;

lazy_static! {
    /// Lookup table for computing x(i) = s(i)^(4/3) where s(i) is a decoded Huffman sample. The
    /// value of s(i) is bound between 0..8207.
    static ref REQUANTIZE_POW43: [f32; 8207] = {
        // It is wasteful to initialize to 0.. however, Symphonia policy is to limit unsafe code to
        // only symphonia-core.
        //
        // TODO: Implement generic lookup table initialization in the core library.
        let mut pow43 = [0f32; 8207];
        for (i, pow43) in pow43.iter_mut().enumerate() {
            *pow43 = f32::powf(i as f32, 4.0 / 3.0);
        }
        pow43
    };
}

lazy_static! {
    /// 2^(0.25 * (i - 512)): all steps that a gain of 8 bits and the scale factors can ask for
    static ref POW2_QUARTER: [f32; 600] = {
        let mut t = [0f32; 600];
        for (i, t) in t.iter_mut().enumerate() {
            *t = f64::powf(2.0, 0.25 * (i as f64 - 512.0)) as f32;
        }
        t
    };
}

#[inline(always)]
fn pow2_quarter(x: i32) -> f32 {
    match POW2_QUARTER.get((x + 512) as usize) {
        Some(v) => *v,
        None => f64::powf(2.0, 0.25 * f64::from(x)) as f32,
    }
}

/// Zero a sample buffer.
#[inline(always)]
pub(super) fn zero(buf: &mut [f32; 576]) {
    buf.fill(0.0);
}

/// Reads the Huffman coded spectral samples for a given channel in a granule from a `BitStream`
/// into a provided sample buffer. Returns the number of decoded samples (the starting index of the
/// rzero partition).
///
/// Note, each spectral sample is raised to the (4/3)-rd power. This is not actually part of the
/// Huffman decoding process, but, by converting the integer sample to floating point here we don't
/// need to do pointless casting or use an extra buffer.
pub(super) fn read_huffman_samples(
    bs: &mut Bits<'_>,
    channel: &GranuleChannel,
    part3_bits: u32,
    buf: &mut [f32; 576],
) -> Result<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx,bmi1,bmi2")]
        unsafe fn with_bmi(bs: &mut Bits<'_>, channel: &GranuleChannel, part3_bits: u32, buf: &mut [f32; 576]) -> Result<usize> {
            huffman_samples(bs, channel, part3_bits, buf)
        }
        if is_x86_feature_detected!("avx") && is_x86_feature_detected!("bmi1") && is_x86_feature_detected!("bmi2") {
            // SAFETY: the processor can do it.
            return unsafe { with_bmi(bs, channel, part3_bits, buf) };
        }
    }
    huffman_samples(bs, channel, part3_bits, buf)
}

#[inline(always)]
fn huffman_samples(bs: &mut Bits<'_>, channel: &GranuleChannel, part3_bits: u32, buf: &mut [f32; 576]) -> Result<usize> {
    // If there are no Huffman code bits, zero all samples and return immediately.
    if part3_bits == 0 {
        buf.fill(0.0);
        return Ok(0);
    }

    // Dereference the tables once per granule since there is a tiny overhead each time a
    // lazy_static is dereferenced that should be amortized over as many samples as possible.
    let pow43_table: &[f32; 8207] = &REQUANTIZE_POW43;
    let small: &[f32; 16] = pow43_table[..16].try_into().unwrap();
    let books: &[Option<Codebook>] = &codebooks::CODEBOOK_TABLES;
    let ones: &[[f32; 4]; 256] = &codebooks::ONES;

    // The place behind the last of the Huffman code bits.
    let end = bs.at + part3_bits as usize;
    let mut i = 0;

    // There are two samples per big_value, therefore multiply big_values by 2 to get number of
    // samples in the big_value partition.
    let big_values_len = 2 * channel.big_values as usize;

    // There are up-to 3 regions in the big_value partition. Determine the sample index denoting the
    // end of each region (non-inclusive). Clamp to the end of the big_values partition.
    let regions: [usize; 3] = [
        min(channel.region1_start, big_values_len),
        min(channel.region2_start, big_values_len),
        min(576, big_values_len),
    ];

    // Two samples that need no more bits than the code and the signs behind it: at most 21.
    let two = |e: u32, bits: u64, out: &mut [f32]| {
        let signs = (bits << (e & 31) >> 62) as u32;
        // The first bit is for the first sample that is not 0, the second one for the other.
        let (x, y) = ((e >> 18 & 15) as usize, (e >> 14 & 15) as usize);
        let minus_x = (signs & (e >> 10)) >> 1;
        let minus_y = (signs >> (1 ^ (e >> 11 & 1))) & (e >> 10) & 1;
        out[0] = f32::from_bits(small[x].to_bits() ^ minus_x << 31);
        out[1] = f32::from_bits(small[y].to_bits() ^ minus_y << 31);
    };

    // Iterate over each region in big_values.
    for (region_idx, region_end) in regions.iter().enumerate() {
        // Select the Huffman table based on the region's table select value.
        let table_select = channel.table_select[region_idx] as usize;

        // Tables 0..16 are all unique, while tables 16..24 and 24..32 each use one table but
        // differ in the number of linbits to use.
        let codebook = match table_select {
            0..=15 => &books[table_select],
            16..=23 => &books[16],
            24..=31 => &books[17],
            _ => unreachable!(),
        };

        let linbits = codebooks::CODEBOOK_LINBITS[table_select];

        // If the table for a region is empty, fill the region with zeros and move on to the next
        // region.
        let codebook = match codebook {
            Some(c) => c,
            None => {
                while i < *region_end {
                    buf[i] = 0.0;
                    buf[i + 1] = 0.0;
                    i += 2;
                }
                continue;
            }
        };

        // A value of 15 has more bits behind it, if the table has such bits.
        let has_more = |e: u32| linbits > 0 && (e >> 18 & 15 == 15 || e >> 14 & 15 == 15);

        while i < *region_end && bs.at < end {
            let mut bits = bs.peek();
            let mut e = codebook.find(bits);

            // Two codes in one go, as long as the second one begins before the end for sure.
            if i + 4 <= *region_end && bs.at + 21 < end && !has_more(e) && e != 0 {
                two(e, bits, &mut buf[i..i + 2]);
                bits <<= e >> 5 & 31;
                bs.at += (e >> 5 & 31) as usize;
                i += 2;
                e = codebook.find(bits);
            }
            if e == 0 {
                return decode_error("mpa: huffman decode overrun");
            }
            if !has_more(e) {
                two(e, bits, &mut buf[i..i + 2]);
                bs.at += (e >> 5 & 31) as usize;
                i += 2;
                continue;
            }

            // For each of the two samples: the bits that are added to it, then its sign.
            bs.at += (e & 31) as usize;
            for v in [(e >> 18 & 15) as usize, (e >> 14 & 15) as usize].iter() {
                let v = if *v == 15 { 15 + bs.read(linbits) as usize } else { *v };
                buf[i] = if v > 0 && bs.read(1) != 0 { -pow43_table[v] } else { pow43_table[v] };
                i += 1;
            }
        }
    }

    let count1_codebook = &codebooks::QUADS_CODEBOOK_TABLE[usize::from(channel.count1table_select)];

    // Read the count1 partition.
    while i <= 572 && bs.at < end {
        // In the count1 partition, each Huffman code decodes to 4 samples: v, w, x, and y.
        // Each sample is 1-bit long (1 or 0). Behind the code there is a sign for each 1.
        let bits = bs.peek();
        let e = count1_codebook.find(bits);
        if e == 0 {
            return decode_error("mpa: huffman decode overrun");
        }
        let signs = (bits << (e & 31) >> 60) as usize;
        buf[i..i + 4].copy_from_slice(&ones[((e >> 10 & 15) << 4) as usize | signs]);
        bs.at += (e >> 5 & 31) as usize;
        i += 4;
    }

    if !bs.inside() || (bs.at < end && !Bits { at: end, ..*bs }.inside()) {
        return decode_error("mpa: huffman decode overrun");
    }

    // Word on the street is that some encoders are poor at "stuffing" bits, resulting in part3_len
    // being ever so slightly too large. This causes the Huffman decode loop to decode the next few
    // bits as spectral samples. However, these bits are actually random data and are not real
    // samples, therefore, undo them! The caller will be reponsible for re-aligning the bitstream
    // reader. Candy Pop confirms this.
    if bs.at > end && i > big_values_len {
        debug!("count1 overrun, malformed bitstream");
        i -= 4;
    }
    else if bs.at > end {
        // It seems that most other decoders don't undo overruns of the big values. We'll just print
        // a message for now.
        debug!("big_values overrun, malformed bitstream");
    }

    // The final partition after the count1 partition is the rzero partition. Samples in this
    // partition are all 0.
    buf[i..].fill(0.0);

    Ok(i)
}

/// Requantize long block samples in `buf`.
fn requantize_long(channel: &GranuleChannel, bands: &[usize], buf: &mut [f32; 576]) {
    // For long blocks dequantization and scaling is governed by the following equation:
    //
    //                     xr(i) = s(i)^(4/3) * 2^(0.25*A) * 2^(-B)
    // where:
    //       s(i) is the decoded Huffman sample
    //      xr(i) is the dequantized sample
    // and:
    //      A = global_gain[gr] - 210
    //      B = scalefac_multiplier * (scalefacs[gr][ch][sfb] + (preflag[gr] * pretab[sfb]))
    //
    // Note: The samples in buf are the result of s(i)^(4/3) for each sample i.
    debug_assert!(bands.len() <= 23);

    // The preemphasis table is from table B.6 in ISO/IEC 11172-3.
    const PRE_EMPHASIS: [u8; 22] =
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 3, 2, 0];

    // Calculate A, it is constant for the entire requantization.
    let a = i32::from(channel.global_gain) - 210;

    let scalefac_shift = if channel.scalefac_scale { 2 } else { 1 };

    // Requantize each scale-factor band in buf.
    for (i, (start, end)) in bands.iter().zip(&bands[1..]).enumerate() {
        // Do not requantize bands starting after the rzero sample since all samples from there on
        // are 0.
        if *start >= channel.rzero {
            break;
        }

        // Lookup the pre-emphasis amount if required.
        let pre_emphasis = if channel.preflag { PRE_EMPHASIS[i] } else { 0 };

        // Calculate B.
        let b = i32::from((channel.scalefacs[i] + pre_emphasis) << scalefac_shift);

        // Calculate 2^(0.25*A) * 2^(-B). This can be rewritten as 2^{ 0.25 * (A - 4 * B) }.
        // Since scalefac_shift was multiplies by 4 above, the final equation becomes
        // 2^{ 0.25 * (A - B) }.
        let pow2ab = pow2_quarter(a - b);

        // Calculate the ending sample index for the scale-factor band, clamping it to the length of
        // the sample buffer.
        let band_end = min(*end, channel.rzero);

        // The sample buffer contains s(i)^(4/3), now multiply in 2^(0.25*A) * 2^(-B) to get xr(i).
        for sample in &mut buf[*start..band_end] {
            *sample *= pow2ab;
        }
    }
}

/// Requantize short block samples in `buf` starting at scale-factor band `sfb_init`.
fn requantize_short(
    channel: &GranuleChannel,
    bands: &[usize],
    switch: usize,
    buf: &mut [f32; 576],
) {
    // For short blocks dequantization and scaling is governed by the following equation:
    //
    //                     xr(i) = s(i)^(4/3) * 2^(0.25*A) * 2^(-B)
    // where:
    //       s(i) is the decoded Huffman sample
    //      xr(i) is the dequantized sample
    // and:
    //      A = global_gain[gr] - 210 - (8 * subblock_gain[gr][win])
    //      B = scalefac_multiplier * scalefacs[gr][ch][sfb][win]
    //
    // Note: The samples in buf are the result of s(i)^(4/3) for each sample i.
    debug_assert!(bands.len() <= 40);

    // Calculate the window-independant part of A: global_gain[gr] - 210.
    let gain = i32::from(channel.global_gain) - 210;

    // Calculate A for each window.
    let a = [
        gain - 8 * i32::from(channel.subblock_gain[0]),
        gain - 8 * i32::from(channel.subblock_gain[1]),
        gain - 8 * i32::from(channel.subblock_gain[2]),
    ];

    // Likweise, the scalefac_multiplier is constant for the granule. The actual scale is multiplied
    // by 4 to combine the two pow2 operations into one by adding the exponents. The sum of the
    // exponent is multiplied by 0.25 so B must be multiplied by 4 to counter the quartering. A
    // bitshift operation is used for the actual multiplication, so scalefac_multiplier is named
    // scalefac_shift in this case.
    let scalefac_shift = if channel.scalefac_scale { 2 } else { 1 };

    for (i, (start, end)) in bands.iter().zip(&bands[1..]).enumerate() {
        // Do not requantize bands starting after the rzero sample since all samples from there on
        // are 0.
        if *start >= channel.rzero {
            break;
        }

        // Calculate B.
        let b = i32::from(channel.scalefacs[switch + i] << scalefac_shift);

        // Calculate 2^(0.25*A) * 2^(-B). This can be rewritten as 2^{ 0.25 * (A - 4 * B) }.
        // Since scalefac_shift multiplies by 4 above, the final equation becomes
        // 2^{ 0.25 * (A - B) }.
        let pow2ab = pow2_quarter(a[i % 3] - b);

        // Clamp the ending sample index to the rzero sample index. Since samples starting from
        // rzero are 0, there is no point in requantizing them.
        let win_end = min(*end, channel.rzero);

        // The sample buffer contains s(i)^(4/3), now multiply in 2^(0.25*A) * 2^(-B) to get
        // xr(i).
        for sample in &mut buf[*start..win_end] {
            *sample *= pow2ab;
        }
    }
}

/// Requantize samples in `buf` regardless of block type.
pub(super) fn requantize(header: &FrameHeader, channel: &GranuleChannel, buf: &mut [f32; 576]) {
    match channel.block_type {
        BlockType::Short { is_mixed: false } => {
            requantize_short(channel, &SFB_SHORT_BANDS[header.sample_rate_idx], 0, buf);
        }
        BlockType::Short { is_mixed: true } => {
            // A mixed block is a combination of a long block and short blocks. The first few scale
            // factor bands, and thus samples, belong to a single long block, while the remaining
            // bands and samples belong to short blocks. Therefore, requantization for mixed blocks
            // can be decomposed into short and long block requantizations.
            //
            // As per ISO/IEC 11172-3, the short scale factor band at which the long block ends and
            // the short blocks begin is denoted by switch_point_s.
            let bands = SFB_MIXED_BANDS[header.sample_rate_idx];
            let switch = SFB_MIXED_SWITCH_POINT[header.sample_rate_idx];

            requantize_long(channel, &bands[..switch], buf);
            requantize_short(channel, &bands[switch..], switch, buf);
        }
        _ => {
            requantize_long(channel, &SFB_LONG_BANDS[header.sample_rate_idx], buf);
        }
    }
}
