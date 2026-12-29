// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Added for AnyaWave: a bit reader that only knows a place, and codebooks that say everything about a code in one look.

use std::convert::TryInto;

pub struct Bits<'a> {
    pub buf: &'a [u8],
    pub at: usize,
}

impl<'a> Bits<'a> {
    pub fn new(buf: &'a [u8], at: usize) -> Self {
        Bits { buf, at }
    }
    /// The next bits, the first one at the top; 57 of them count. Zeros behind the end.
    #[inline(always)]
    pub fn peek(&self) -> u64 {
        let i = self.at >> 3;
        let v = match self.buf.get(i..i + 8) {
            Some(b) => u64::from_be_bytes(b.try_into().unwrap()),
            None => self.last(i),
        };
        v << (self.at & 7)
    }
    #[cold]
    #[inline(never)]
    fn last(&self, i: usize) -> u64 {
        (0..8).fold(0, |v, k| v << 8 | u64::from(self.buf.get(i + k).copied().unwrap_or(0)))
    }
    /// The next `n` bits, at most 32
    #[inline(always)]
    pub fn read(&mut self, n: u32) -> u32 {
        let v = (self.peek() >> 1 >> (63 - n)) as u32;
        self.at += n as usize;
        v
    }
    /// Whether all that was read was there
    #[inline(always)]
    pub fn inside(&self) -> bool {
        self.at <= self.buf.len() * 8
    }
}

/// So many bits are looked up at once
const FIRST: u32 = 9;
/// In an entry: there is a second table for this beginning
const MORE: u32 = 1 << 31;

/// An entry holds, from the lowest bit on: the length of the code (5 bits), its length with the signs behind it (5), which
/// of its values have a sign (4), and its value. 0: there is no such code.
pub struct Codebook {
    first: [u32; 1 << FIRST],
    more: Vec<u32>,
}

impl Codebook {
    /// `values`: the value of each code, and which parts of it are followed by a sign, the first one in the highest bit
    pub fn new(codes: &[u32], lens: &[u8], values: &[(u32, u32)]) -> Codebook {
        assert!(codes.len() == lens.len() && codes.len() == values.len());
        let mut book = Codebook { first: [0; 1 << FIRST], more: Vec::new() };
        let entry = |i: usize| {
            let (len, (value, nz)) = (u32::from(lens[i]), values[i]);
            len | (len + nz.count_ones()) << 5 | nz << 10 | value << 14
        };
        for i in (0..codes.len()).filter(|&i| u32::from(lens[i]) <= FIRST && lens[i] > 0) {
            let free = FIRST - u32::from(lens[i]);
            let from = (codes[i] << free) as usize;
            book.first[from..from + (1 << free)].fill(entry(i));
        }
        for begin in 0..1u32 << FIRST {
            let of_it = |i: &usize| {
                u32::from(lens[*i]) > FIRST && codes[*i] >> (u32::from(lens[*i]) - FIRST) == begin
            };
            let width = match (0..codes.len()).filter(of_it).map(|i| u32::from(lens[i]) - FIRST).max() {
                Some(w) => w,
                None => continue,
            };
            let at = book.more.len();
            book.first[begin as usize] = MORE | width | (at as u32) << 5;
            book.more.resize(at + (1 << width), 0);
            for i in (0..codes.len()).filter(of_it) {
                let free = width - (u32::from(lens[i]) - FIRST);
                let from = at + (((codes[i] << free) as usize) & ((1 << width) - 1));
                book.more[from..from + (1 << free)].fill(entry(i));
            }
        }
        book
    }
    /// The entry for what the bits at the top of `bits` begin with
    #[inline(always)]
    pub fn find(&self, bits: u64) -> u32 {
        let e = self.first[(bits >> (64 - FIRST)) as usize];
        if e & MORE == 0 {
            return e;
        }
        self.more[((e & !MORE) >> 5) as usize + (bits << FIRST >> (64 - (e & 31))) as usize]
    }
}

/// -1, 0 or 1 for each of 4 values: by [which are not 0][the next bits]
pub fn ones() -> [[f32; 4]; 256] {
    let mut t = [[0.0; 4]; 256];
    for (at, t) in t.iter_mut().enumerate() {
        let (nz, mut bits) = (at >> 4, at & 15);
        for (i, t) in t.iter_mut().enumerate() {
            if nz >> (3 - i) & 1 != 0 {
                *t = if bits & 8 != 0 { -1.0 } else { 1.0 };
                bits <<= 1;
            }
        }
    }
    t
}
