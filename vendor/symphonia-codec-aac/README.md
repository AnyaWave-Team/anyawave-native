# Symphonia AAC Codec

[![Docs](https://docs.rs/symphonia-codec-aac/badge.svg)](https://docs.rs/symphonia-codec-aac)

Advanced Audio Coding (AAC) decoder for Project Symphonia.

**Note:** This crate is part of Symphonia. Please use the [`symphonia`](https://crates.io/crates/symphonia) crate instead of this one directly.

## Changed for AnyaWave

This is a copy of version 0.5.5 from crates.io that needs about half the CPU. What comes out is the same to the last bit, for whole and for broken files; two kinds of damage that made the original panic are an error here (`Ics::decode_section_data`). The changed files say so at the top; everything here stays under the MPL 2.0 (`LICENSE`).

- `bits.rs`, `aac/codebooks.rs`, `aac/ics/mod.rs`: a bit reader that only knows a place, and Huffman tables that give the values and the number of sign bits in one look.
- `aac/dsp.rs`: the transform and the windows of long blocks 8 values at a time (AVX2, with `rustfft`). Short blocks and other processors go the old way.

## Support

This decoder implements the low-complexity (LC) profile as defined in ISO/IEC 14496-3.

## Attribution

Symphonia's AAC decoder was ported and relicensed from the [NihAV](https://nihav.org/) project with permission from the original author, Kostya Shishkov. The first commit with the original decoder is `3aeeb22`.

## License

Symphonia is provided under the MPL v2.0 license. Please refer to the LICENSE file for more details.

## Contributing

Symphonia is a free and open-source project that welcomes contributions! To get started, please read our [Contribution Guidelines](https://github.com/pdeljanov/Symphonia/tree/master/CONTRIBUTING.md).
