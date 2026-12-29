// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Changed for AnyaWave: a bit reader that only knows a place. 57 bits or more can be looked at in one go, which is more
//! than the longest code with its signs, so the end of the data has to be checked once per band and not once per bit.

use std::convert::TryInto;
use std::io;

#[cold]
fn end() -> io::Error {
    io::Error::new(io::ErrorKind::Other, "unexpected end of bitstream")
}

pub struct Bits<'a> {
    buf: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Bits { buf, at: 0 }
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
    /// `check` tells whether there were so many.
    #[inline(always)]
    pub fn skip(&mut self, n: u32) {
        self.at += n as usize;
    }
    #[inline(always)]
    pub fn check(&self) -> io::Result<()> {
        if self.at <= self.buf.len() * 8 {
            Ok(())
        }
        else {
            Err(end())
        }
    }
    pub fn bits_left(&self) -> u64 {
        (self.buf.len() * 8).saturating_sub(self.at) as u64
    }
    pub fn realign(&mut self) {
        self.at = (self.at + 7) & !7;
    }
    pub fn ignore_bits(&mut self, n: u32) -> io::Result<()> {
        self.skip(n);
        self.check()
    }
    #[inline(always)]
    pub fn read_bits_leq32(&mut self, n: u32) -> io::Result<u32> {
        debug_assert!(n <= 32);
        let v = (self.peek() >> 1 >> (63 - n)) as u32;
        self.skip(n);
        self.check()?;
        Ok(v)
    }
    #[inline(always)]
    pub fn read_bool(&mut self) -> io::Result<bool> {
        Ok(self.read_bits_leq32(1)? != 0)
    }
}
