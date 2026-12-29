# Symphonia MP3 (and MP1, MP2) Codec

[![Docs](https://docs.rs/symphonia-bundle-mp3/badge.svg)](https://docs.rs/symphonia-bundle-mp3)

MPEG-1 and MPEG-2 Layer I, II, III (MP1, MP2, MP3) decoder for Project Symphonia.

**Note:** This crate is part of Symphonia. Please use the [`symphonia`](https://crates.io/crates/symphonia) crate instead of this one directly.

## Changed for AnyaWave

This is a copy of version 0.5.5 from crates.io that needs about half the CPU. What comes out is the same to the last bit, for whole and for broken files. The changed files say so at the top; everything here stays under the MPL 2.0 (`LICENSE`).

- `layer3/bits.rs`, `layer3/codebooks.rs`, `layer3/requantize.rs`: Huffman tables that give the values, the signs and the length in one look; the gains come from a table.
- `lanes.rs`, `synthesis.rs`, `layer3/hybrid_synthesis.rs`: the filter bank for 8 blocks, and the transform for 8 sub-bands at a time (AVX2). Other processors go the old way.

## Support

This decoder implements Layer I, II, III of MPEG-1 Part 3 (ISO/IEC 11172-3), and all the extensions and enhancements defined in MPEG-2 Part 3 (ISO/IEC 13818-3).

## Conformance

The decoder will ideally conform to ISO/IEC 11172-4 and ISO/IEC 13818-4.

## License

Symphonia is provided under the MPL v2.0 license. Please refer to the LICENSE file for more details.

## Contributing

Symphonia is a free and open-source project that welcomes contributions! To get started, please read our [Contribution Guidelines](https://github.com/pdeljanov/Symphonia/tree/master/CONTRIBUTING.md).
