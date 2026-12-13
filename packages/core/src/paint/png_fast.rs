// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Fast RGBA8 PNG encoding: fused pure-`u8x16` SIMD128 Paeth row filtering + Adler-32,
//! and a branchless single-block fdeflate-compatible zlib compressor that avoids
//! per-pixel zero-run stalls on opaque RGBA streams.

/// PNG filter type 4 (Paeth).
pub(crate) const PNG_FILTER_PAETH: u8 = 4;

/// Static single-block dynamic-Huffman zlib header matching `fdeflate`'s fixed tree.
const ZLIB_FDEFLATE_HEADER: [u8; 54] = [
    120, 1, 237, 192, 3, 160, 36, 89, 150, 198, 241, 255, 119, 238, 141, 200, 204, 167, 114, 75,
    99, 174, 109, 219, 182, 109, 219, 182, 109, 219, 182, 109, 105, 140, 158, 150, 74, 175, 158,
    50, 51, 34, 238, 249, 118, 183, 106, 122, 166, 135, 59, 107, 213, 15,
];

/// Fixed Huffman code lengths (max 12 bits) for filtered PNG streams (from `fdeflate`).
const HUFFMAN_LENGTHS: [u8; 286] = [
    2, 3, 4, 5, 5, 6, 6, 7, 7, 7, 8, 8, 8, 8, 8, 9, 9, 9, 9, 9, 9, 9, 10, 10, 10, 10, 10, 10, 10,
    10, 10, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 11, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 11, 11, 11, 11, 11, 11, 11,
    11, 11, 11, 10, 11, 10, 10, 10, 10, 10, 10, 10, 10, 10, 9, 9, 9, 9, 9, 8, 9, 8, 8, 8, 8, 8, 7,
    7, 7, 6, 6, 6, 5, 4, 3, 12, 12, 12, 9, 9, 11, 10, 11, 11, 10, 11, 11, 11, 11, 11, 11, 12, 11,
    12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12, 9,
];

const fn compute_codes(lengths: &[u8; 286]) -> [u16; 286] {
    let mut codes = [0u16; 286];
    let mut code = 0u32;
    let mut len = 1u8;
    while len <= 16 {
        let mut i = 0;
        while i < 286 {
            if lengths[i] == len {
                codes[i] = (code as u16).reverse_bits() >> (16 - len);
                code += 1;
            }
            i += 1;
        }
        code <<= 1;
        len += 1;
    }
    assert!(code == 2 << 16, "invalid Huffman code length table");
    codes
}

const HUFFMAN_CODES: [u16; 286] = compute_codes(&HUFFMAN_LENGTHS);

/// Packed `(code | (len << 16))` literal table for single-load encoding.
const LITERAL_PACKED: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        assert!(
            HUFFMAN_LENGTHS[i] <= 12,
            "4-literal batch requires len <= 12"
        );
        t[i] = (HUFFMAN_CODES[i] as u32) | ((HUFFMAN_LENGTHS[i] as u32) << 16);
        i += 1;
    }
    t
};

/// RFC 1951 deflate match-length bases and extra-bit counts (symbols 257..=285).
const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// Prepacked `(bits | (nbits << 24))` for zero-run lengths `3..=258` (code + extra + dist 0).
const RUN_MATCH_PACKED: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0usize;
    let mut k = 0usize;
    while i < 256 {
        let len = (i + 3) as u16;
        while k + 1 < 29 && len >= LEN_BASE[k + 1] {
            k += 1;
        }
        let sym = 257 + k;
        let code = HUFFMAN_CODES[sym] as u32;
        let clen = HUFFMAN_LENGTHS[sym] as u32;
        let extra_len = LEN_EXTRA[k] as u32;
        let extra = (len - LEN_BASE[k]) as u32;
        // Distance code 0 is a single 0 bit (`0 << (clen + extra_len)`).
        let bits = code | (extra << clen);
        let nbits = clen + extra_len + 1;
        t[i] = bits | (nbits << 24);
        i += 1;
    }
    t
};

/// RFC 1950 NMAX: largest byte count before `s2` could overflow `u32`.
const ADLER_NMAX: usize = 5552;
const ADLER_MOD: u32 = 65521;
/// Max 16-byte SIMD chunks per Adler-32 reduction (`340 * 16 = 5440 < ADLER_NMAX`).
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
const ADLER_SIMD_CHUNKS_PER_REDUCE: usize = 340;

pub(crate) struct FastAdler32 {
    s1: u32,
    s2: u32,
}

impl FastAdler32 {
    pub(crate) const fn new() -> Self {
        Self { s1: 1, s2: 0 }
    }

    pub(crate) fn update(&mut self, mut data: &[u8]) {
        let mut s1 = self.s1;
        let mut s2 = self.s2;
        while !data.is_empty() {
            let take = data.len().min(ADLER_NMAX);
            let (block, rest) = data.split_at(take);
            data = rest;
            #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
            {
                let (chunks, tail) = block.as_chunks::<16>();
                if !chunks.is_empty() {
                    (s1, s2) = adler32_simd128_block(s1, s2, chunks);
                }
                for &b in tail {
                    s1 += u32::from(b);
                    s2 += s1;
                }
            }
            #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
            {
                for &b in block {
                    s1 += u32::from(b);
                    s2 += s1;
                }
            }
            s1 %= ADLER_MOD;
            s2 %= ADLER_MOD;
        }
        self.s1 = s1;
        self.s2 = s2;
    }

    pub(crate) const fn finish(&self) -> u32 {
        (self.s2 << 16) | self.s1
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn hsum_u32x4(v: core::arch::wasm32::v128) -> u64 {
    use core::arch::wasm32::*;
    u64::from(u32x4_extract_lane::<0>(v))
        + u64::from(u32x4_extract_lane::<1>(v))
        + u64::from(u32x4_extract_lane::<2>(v))
        + u64::from(u32x4_extract_lane::<3>(v))
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn adler32_reduce_simd(
    s1: u32,
    s2: u32,
    nchunks: usize,
    s1_v: core::arch::wasm32::v128,
    s2_v: core::arch::wasm32::v128,
    weighted_v: core::arch::wasm32::v128,
) -> (u32, u32) {
    let s1_delta = hsum_u32x4(s1_v);
    let s2_total = u64::from(s2)
        + (u64::from(s1) * (nchunks as u64) + hsum_u32x4(s2_v)) * 16
        + hsum_u32x4(weighted_v);
    let new_s1 = ((u64::from(s1) + s1_delta) % u64::from(ADLER_MOD)) as u32;
    let new_s2 = (s2_total % u64::from(ADLER_MOD)) as u32;
    (new_s1, new_s2)
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline]
fn adler32_simd128_block(s1: u32, s2: u32, chunks: &[[u8; 16]]) -> (u32, u32) {
    use core::arch::wasm32::*;
    let w_lo = i16x8(16, 15, 14, 13, 12, 11, 10, 9);
    let w_hi = i16x8(8, 7, 6, 5, 4, 3, 2, 1);
    let mut s1_v = i32x4_splat(0);
    let mut s2_v = i32x4_splat(0);
    let mut weighted_v = i32x4_splat(0);

    for chunk in chunks {
        // SAFETY: `chunk` is 16 readable bytes; `v128_load` permits unaligned access.
        let v = unsafe { v128_load(chunk.as_ptr().cast()) };
        s2_v = i32x4_add(s2_v, s1_v);
        let lo = u16x8_extend_low_u8x16(v);
        let hi = u16x8_extend_high_u8x16(v);
        let sum16 = u16x8_extadd_pairwise_u8x16(v);
        s1_v = i32x4_add(s1_v, u32x4_extadd_pairwise_u16x8(sum16));
        weighted_v = i32x4_add(
            weighted_v,
            i32x4_add(i32x4_dot_i16x8(lo, w_lo), i32x4_dot_i16x8(hi, w_hi)),
        );
    }

    adler32_reduce_simd(s1, s2, chunks.len(), s1_v, s2_v, weighted_v)
}

/// Pure 16-lane `u8x16` exact PNG Paeth predictor.
/// Uses `pc = same_sign ? 255 : |pa - pb|` because `|a + b - 2c| >= max(pa, pb)` when signs match.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn paeth_u8x16(
    a: core::arch::wasm32::v128,
    b: core::arch::wasm32::v128,
    c: core::arch::wasm32::v128,
) -> core::arch::wasm32::v128 {
    use core::arch::wasm32::*;
    let pa = i8x16_sub(u8x16_max(b, c), u8x16_min(b, c));
    let pb = i8x16_sub(u8x16_max(a, c), u8x16_min(a, c));
    let same_sign = i8x16_eq(u8x16_ge(b, c), u8x16_ge(a, c));
    let pc_diff = i8x16_sub(u8x16_max(pa, pb), u8x16_min(pa, pb));
    let pc = v128_or(pc_diff, same_sign);
    let use_a = u8x16_le(pa, u8x16_min(pb, pc));
    let bc = v128_bitselect(b, c, u8x16_le(pb, pc));
    v128_bitselect(a, bc, use_a)
}

/// Fused Paeth row filter + Adler-32 checksum update in a single pass.
/// Keeps filtered vectors in SIMD registers so Adler-32 never re-reads the scanline.
/// Returns `true` when every filtered pixel byte in `out[1..]` is zero.
pub(crate) fn filter_paeth_rgba_and_adler32(
    previous: &[u8],
    row: &[u8],
    out: &mut [u8],
    adler: &mut FastAdler32,
) -> bool {
    debug_assert_eq!(out.len(), row.len() + 1);
    debug_assert!(previous.is_empty() || previous.len() == row.len());
    out[0] = PNG_FILTER_PAETH;
    if row.is_empty() {
        adler.update(&out[..1]);
        return true;
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        let dst = &mut out[1..];
        let mut s1 = adler.s1 + u32::from(PNG_FILTER_PAETH);
        let mut s2 = adler.s2 + s1;
        let first = row.len().min(4);
        let mut scalar_or = 0u8;
        let mut vec_or = i32x4_splat(0);
        if previous.is_empty() {
            for k in 0..first {
                let d = row[k];
                dst[k] = d;
                scalar_or |= d;
                s1 += u32::from(d);
                s2 += s1;
            }
            s1 %= ADLER_MOD;
            s2 %= ADLER_MOD;
            let w_lo = i16x8(16, 15, 14, 13, 12, 11, 10, 9);
            let w_hi = i16x8(8, 7, 6, 5, 4, 3, 2, 1);
            let mut i = 4usize;
            if i + 16 <= row.len() {
                // SAFETY: `row.len() >= 20 >= 4`, so 4 bytes at `row[0..4]` are readable.
                let mut prev_cur =
                    unsafe { v128_load32_lane::<3>(i32x4_splat(0), row.as_ptr().cast()) };
                while i + 16 <= row.len() {
                    let mut s1_v = i32x4_splat(0);
                    let mut s2_v = i32x4_splat(0);
                    let mut weighted_v = i32x4_splat(0);
                    let mut nchunks = 0usize;
                    while i + 16 <= row.len() && nchunks < ADLER_SIMD_CHUNKS_PER_REDUCE {
                        // SAFETY: `i + 16 <= row.len() == dst.len()`.
                        let out_v = unsafe {
                            let cur = v128_load(row.as_ptr().add(i).cast());
                            let a = i8x16_shuffle::<
                                12,
                                13,
                                14,
                                15,
                                16,
                                17,
                                18,
                                19,
                                20,
                                21,
                                22,
                                23,
                                24,
                                25,
                                26,
                                27,
                            >(prev_cur, cur);
                            prev_cur = cur;
                            let diff = i8x16_sub(cur, a);
                            v128_store(dst.as_mut_ptr().add(i).cast(), diff);
                            diff
                        };
                        vec_or = v128_or(vec_or, out_v);
                        s2_v = i32x4_add(s2_v, s1_v);
                        let lo = u16x8_extend_low_u8x16(out_v);
                        let hi = u16x8_extend_high_u8x16(out_v);
                        let sum16 = u16x8_extadd_pairwise_u8x16(out_v);
                        s1_v = i32x4_add(s1_v, u32x4_extadd_pairwise_u16x8(sum16));
                        weighted_v = i32x4_add(
                            weighted_v,
                            i32x4_add(i32x4_dot_i16x8(lo, w_lo), i32x4_dot_i16x8(hi, w_hi)),
                        );
                        i += 16;
                        nchunks += 1;
                    }
                    (s1, s2) = adler32_reduce_simd(s1, s2, nchunks, s1_v, s2_v, weighted_v);
                }
            }
            while i < row.len() {
                let d = row[i].wrapping_sub(row[i - 4]);
                dst[i] = d;
                scalar_or |= d;
                s1 += u32::from(d);
                s2 += s1;
                i += 1;
            }
            adler.s1 = s1 % ADLER_MOD;
            adler.s2 = s2 % ADLER_MOD;
            return scalar_or == 0 && !v128_any_true(vec_or);
        }

        // First pixel: `a = 0, c = 0`, so Paeth always predicts `b`.
        for k in 0..first {
            let d = row[k].wrapping_sub(previous[k]);
            dst[k] = d;
            scalar_or |= d;
            s1 += u32::from(d);
            s2 += s1;
        }
        s1 %= ADLER_MOD;
        s2 %= ADLER_MOD;

        let w_lo = i16x8(16, 15, 14, 13, 12, 11, 10, 9);
        let w_hi = i16x8(8, 7, 6, 5, 4, 3, 2, 1);
        let mut i = 4usize;
        if i + 16 <= row.len() {
            // SAFETY: `row.len() >= 20`, `previous.len() == row.len()`.
            let mut prev_cur =
                unsafe { v128_load32_lane::<3>(i32x4_splat(0), row.as_ptr().cast()) };
            let mut prev_b =
                unsafe { v128_load32_lane::<3>(i32x4_splat(0), previous.as_ptr().cast()) };
            while i + 16 <= row.len() {
                let mut s1_v = i32x4_splat(0);
                let mut s2_v = i32x4_splat(0);
                let mut weighted_v = i32x4_splat(0);
                let mut nchunks = 0usize;
                while i + 16 <= row.len() && nchunks < ADLER_SIMD_CHUNKS_PER_REDUCE {
                    // SAFETY: `i + 16 <= row.len() == previous.len() == dst.len()`.
                    let out_v = unsafe {
                        let cur = v128_load(row.as_ptr().add(i).cast());
                        let b = v128_load(previous.as_ptr().add(i).cast());
                        let a = i8x16_shuffle::<
                            12,
                            13,
                            14,
                            15,
                            16,
                            17,
                            18,
                            19,
                            20,
                            21,
                            22,
                            23,
                            24,
                            25,
                            26,
                            27,
                        >(prev_cur, cur);
                        let c = i8x16_shuffle::<
                            12,
                            13,
                            14,
                            15,
                            16,
                            17,
                            18,
                            19,
                            20,
                            21,
                            22,
                            23,
                            24,
                            25,
                            26,
                            27,
                        >(prev_b, b);
                        prev_cur = cur;
                        prev_b = b;
                        let pred = paeth_u8x16(a, b, c);
                        let diff = i8x16_sub(cur, pred);
                        v128_store(dst.as_mut_ptr().add(i).cast(), diff);
                        diff
                    };
                    vec_or = v128_or(vec_or, out_v);
                    s2_v = i32x4_add(s2_v, s1_v);
                    let lo = u16x8_extend_low_u8x16(out_v);
                    let hi = u16x8_extend_high_u8x16(out_v);
                    let sum16 = u16x8_extadd_pairwise_u8x16(out_v);
                    s1_v = i32x4_add(s1_v, u32x4_extadd_pairwise_u16x8(sum16));
                    weighted_v = i32x4_add(
                        weighted_v,
                        i32x4_add(i32x4_dot_i16x8(lo, w_lo), i32x4_dot_i16x8(hi, w_hi)),
                    );
                    i += 16;
                    nchunks += 1;
                }
                (s1, s2) = adler32_reduce_simd(s1, s2, nchunks, s1_v, s2_v, weighted_v);
            }
        }
        while i < row.len() {
            let a = i32::from(row[i - 4]);
            let b = i32::from(previous[i]);
            let c = i32::from(previous[i - 4]);
            let pa = (b - c).abs();
            let pb = (a - c).abs();
            let pc = (a + b - c - c).abs();
            let pred = if pa <= pb && pa <= pc {
                a
            } else if pb <= pc {
                b
            } else {
                c
            };
            let d = row[i].wrapping_sub(pred as u8);
            dst[i] = d;
            scalar_or |= d;
            s1 += u32::from(d);
            s2 += s1;
            i += 1;
        }
        adler.s1 = s1 % ADLER_MOD;
        adler.s2 = s2 % ADLER_MOD;
        scalar_or == 0 && !v128_any_true(vec_or)
    }

    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    {
        let dst = &mut out[1..];
        let first = row.len().min(4);
        let mut scalar_or = 0u8;
        if previous.is_empty() {
            dst[..first].copy_from_slice(&row[..first]);
            for &d in &row[..first] {
                scalar_or |= d;
            }
            for i in first..row.len() {
                let d = row[i].wrapping_sub(row[i - 4]);
                dst[i] = d;
                scalar_or |= d;
            }
        } else {
            for k in 0..first {
                let d = row[k].wrapping_sub(previous[k]);
                dst[k] = d;
                scalar_or |= d;
            }
            for i in first..row.len() {
                let a = i32::from(row[i - 4]);
                let b = i32::from(previous[i]);
                let c = i32::from(previous[i - 4]);
                let pa = (b - c).abs();
                let pb = (a - c).abs();
                let pc = (a + b - c - c).abs();
                let pred = if pa <= pb && pa <= pc {
                    a
                } else if pb <= pc {
                    b
                } else {
                    c
                };
                let d = row[i].wrapping_sub(pred as u8);
                dst[i] = d;
                scalar_or |= d;
            }
        }
        adler.update(out);
        scalar_or == 0
    }
}

/// Fast single-block RFC 1950 zlib compressor using `fdeflate`'s fixed Huffman tree.
/// Writes directly into a `Vec<u8>` via a branchless bitstream cursor without `try_table` overhead.
pub(crate) struct FastZlibCompressor {
    checksum: FastAdler32,
    /// Pending low bits (`0..nbits`); invariant `nbits <= 7` between operations.
    buffer: u64,
    nbits: u32,
}

impl FastZlibCompressor {
    pub(crate) fn new(out: &mut Vec<u8>) -> Self {
        out.extend_from_slice(&ZLIB_FDEFLATE_HEADER[..53]);
        Self {
            checksum: FastAdler32::new(),
            buffer: u64::from(ZLIB_FDEFLATE_HEADER[53]),
            nbits: 5,
        }
    }

    /// Branchless bitstream append: requires `*nbits <= 7` and `n <= 48`, so `total <= 55 < 64`.
    #[inline(always)]
    unsafe fn write_bits_branchless(
        buffer: &mut u64,
        nbits: &mut u32,
        dst: &mut *mut u8,
        bits: u64,
        n: u32,
    ) {
        debug_assert!(*nbits <= 7 && n <= 48);
        let b = *buffer | (bits << *nbits);
        let total = *nbits + n;
        // SAFETY: caller reserved worst-case bytes + 16 slack bytes in the output `Vec<u8>`.
        unsafe { (*dst).cast::<u64>().write_unaligned(b.to_le()) };
        let bytes = total >> 3;
        // SAFETY: `bytes <= 6` and remains inside the reserved slice.
        *dst = unsafe { (*dst).add(bytes as usize) };
        *buffer = b >> (bytes << 3);
        *nbits = total & 7;
    }

    #[inline]
    unsafe fn write_run(
        buffer: &mut u64,
        nbits: &mut u32,
        dst: &mut *mut u8,
        mut run: u32,
        prev_was_zero: bool,
    ) {
        if !prev_was_zero {
            // Emit one literal 0 (`code = 0, len = 2`) so distance-1 matches repeat zero.
            unsafe { Self::write_bits_branchless(buffer, nbits, dst, 0, 2) };
            run -= 1;
        }

        const MAX_ENTRY: u32 = RUN_MATCH_PACKED[255];
        const MAX_BITS: u64 = (MAX_ENTRY & 0x00FF_FFFF) as u64;
        const MAX_NBITS: u32 = MAX_ENTRY >> 24;
        // Pack 4 × 258-byte matches (`4 * 10 = 40 <= 48` bits) into one branchless write.
        const MAX4_BITS: u64 = MAX_BITS
            | (MAX_BITS << MAX_NBITS)
            | (MAX_BITS << (MAX_NBITS * 2))
            | (MAX_BITS << (MAX_NBITS * 3));
        const MAX4_NBITS: u32 = MAX_NBITS * 4;

        while run >= 1032 {
            unsafe { Self::write_bits_branchless(buffer, nbits, dst, MAX4_BITS, MAX4_NBITS) };
            run -= 1032;
        }
        while run >= 258 {
            unsafe { Self::write_bits_branchless(buffer, nbits, dst, MAX_BITS, MAX_NBITS) };
            run -= 258;
        }

        if run > 4 {
            let entry = RUN_MATCH_PACKED[run as usize - 3];
            unsafe {
                Self::write_bits_branchless(
                    buffer,
                    nbits,
                    dst,
                    u64::from(entry & 0x00FF_FFFF),
                    entry >> 24,
                );
            }
        } else if run > 0 {
            unsafe { Self::write_bits_branchless(buffer, nbits, dst, 0, run * 2) };
        }
    }

    #[inline(never)]
    fn write_all_zero_paeth_row(&mut self, row_len: usize, out: &mut Vec<u8>) {
        // Entire filtered row is `[PNG_FILTER_PAETH, 0, 0, ...]`: skip re-reading `filtered`.
        let need = (row_len / 258) * 2 + 64;
        out.reserve(need);
        let base = out.as_mut_ptr();
        let start_len = out.len();
        // SAFETY: `start_len + need <= out.capacity()`.
        let mut dst = unsafe { base.add(start_len) };
        let mut buffer = self.buffer;
        let mut nbits = self.nbits;
        let e = LITERAL_PACKED[PNG_FILTER_PAETH as usize];
        unsafe {
            Self::write_bits_branchless(
                &mut buffer,
                &mut nbits,
                &mut dst,
                u64::from(e & 0xFFFF),
                e >> 16,
            );
            Self::write_run(&mut buffer, &mut nbits, &mut dst, row_len as u32, false);
            let new_len = dst.offset_from(base) as usize;
            out.set_len(new_len);
        }
        self.buffer = buffer;
        self.nbits = nbits;
    }

    /// Filter one RGBA scanline with Paeth, update Adler-32 in the same pass, and deflate it.
    pub(crate) fn write_paeth_row(
        &mut self,
        previous: &[u8],
        row: &[u8],
        filtered: &mut [u8],
        out: &mut Vec<u8>,
    ) {
        if filter_paeth_rgba_and_adler32(previous, row, filtered, &mut self.checksum)
            && row.len() >= 4
        {
            self.write_all_zero_paeth_row(row.len(), out);
            return;
        }
        self.deflate_slice_no_checksum(filtered, out);
    }

    /// Deflate an already-checksummed slice directly into `out`.
    fn deflate_slice_no_checksum(&mut self, data: &[u8], out: &mut Vec<u8>) {
        // Worst case: every literal is 12 bits (1.5 bytes/byte), plus 64 bytes slack for 8B stores.
        let need = data
            .len()
            .saturating_add(data.len() >> 1)
            .saturating_add(64);
        out.reserve(need);

        let base = out.as_mut_ptr();
        let start_len = out.len();
        // SAFETY: `start_len <= out.capacity()`, and `need` bytes are available after `start_len`.
        let mut dst = unsafe { base.add(start_len) };
        let mut buffer = self.buffer;
        let mut nbits = self.nbits;
        let len = data.len();
        let mut i = 0usize;

        // First byte of a PNG scanline is the filter tag (non-zero for Paeth); emit it up front
        // so the remaining RGBA pixel bytes stay 4-byte aligned with `[dR, dG, dB, dA]`.
        if len >= 5 && data[0] != 0 {
            let e = LITERAL_PACKED[data[0] as usize];
            unsafe {
                Self::write_bits_branchless(
                    &mut buffer,
                    &mut nbits,
                    &mut dst,
                    u64::from(e & 0xFFFF),
                    e >> 16,
                );
            }
            i = 1;
        }

        let data_ptr = data.as_ptr();
        while i + 4 <= len {
            // SAFETY: `i + 4 <= len`.
            let w = u32::from_le_bytes(unsafe { *(data_ptr.add(i) as *const [u8; 4]) });
            if w == 0 {
                // If the immediately preceding emitted byte was 0 (e.g. opaque `dA == 0`), a
                // distance-1 match can start right away without emitting another literal 0.
                // SAFETY: `i > 0` implies `i - 1 < len`.
                let prev_was_zero = i > 0 && unsafe { *data_ptr.add(i - 1) } == 0;
                let mut run = 4u32;
                i += 4;
                #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
                {
                    use core::arch::wasm32::*;
                    while i + 16 <= len {
                        // SAFETY: `i + 16 <= len`.
                        let v = unsafe { v128_load(data_ptr.add(i).cast()) };
                        if v128_any_true(v) {
                            break;
                        }
                        run += 16;
                        i += 16;
                    }
                }
                while i + 4 <= len {
                    // SAFETY: `i + 4 <= len`.
                    let nw = u32::from_le_bytes(unsafe { *(data_ptr.add(i) as *const [u8; 4]) });
                    if nw != 0 {
                        break;
                    }
                    run += 4;
                    i += 4;
                }
                while i < len && unsafe { *data_ptr.add(i) } == 0 {
                    run += 1;
                    i += 1;
                }
                unsafe { Self::write_run(&mut buffer, &mut nbits, &mut dst, run, prev_was_zero) };
                continue;
            }

            // 4 bytes × max 12 bits = max 48 bits, fitting in a single branchless `u64` write.
            let b0 = (w & 0xFF) as usize;
            let b1 = ((w >> 8) & 0xFF) as usize;
            let b2 = ((w >> 16) & 0xFF) as usize;
            let b3 = (w >> 24) as usize;
            let e0 = LITERAL_PACKED[b0];
            let e1 = LITERAL_PACKED[b1];
            let e2 = LITERAL_PACKED[b2];
            let e3 = LITERAL_PACKED[b3];
            let n0 = e0 >> 16;
            let n01 = n0 + (e1 >> 16);
            let n012 = n01 + (e2 >> 16);
            let ntot = n012 + (e3 >> 16);
            let bits = u64::from(e0 & 0xFFFF)
                | (u64::from(e1 & 0xFFFF) << n0)
                | (u64::from(e2 & 0xFFFF) << n01)
                | (u64::from(e3 & 0xFFFF) << n012);
            unsafe { Self::write_bits_branchless(&mut buffer, &mut nbits, &mut dst, bits, ntot) };
            i += 4;
        }

        while i < len {
            let e = LITERAL_PACKED[data[i] as usize];
            unsafe {
                Self::write_bits_branchless(
                    &mut buffer,
                    &mut nbits,
                    &mut dst,
                    u64::from(e & 0xFFFF),
                    e >> 16,
                );
            }
            i += 1;
        }

        // SAFETY: `dst >= base` and `dst - base <= out.capacity()`, all bytes up to `dst` written.
        let new_len = unsafe { dst.offset_from(base) as usize };
        debug_assert!(new_len <= out.capacity());
        unsafe { out.set_len(new_len) };

        self.buffer = buffer;
        self.nbits = nbits;
    }

    #[cfg(test)]
    pub(crate) fn write_data(&mut self, data: &[u8], out: &mut Vec<u8>) {
        self.checksum.update(data);
        self.deflate_slice_no_checksum(data, out);
    }

    pub(crate) fn finish(mut self, out: &mut Vec<u8>) {
        out.reserve(32);
        let base = out.as_mut_ptr();
        // SAFETY: `out.len() + 32 <= out.capacity()`.
        let mut dst = unsafe { base.add(out.len()) };
        unsafe {
            Self::write_bits_branchless(
                &mut self.buffer,
                &mut self.nbits,
                &mut dst,
                u64::from(HUFFMAN_CODES[256]),
                u32::from(HUFFMAN_LENGTHS[256]),
            );
        }
        let new_len = unsafe { dst.offset_from(base) as usize };
        debug_assert!(new_len <= out.capacity());
        unsafe { out.set_len(new_len) };

        if self.nbits > 0 {
            out.push(self.buffer as u8);
        }
        out.extend_from_slice(&self.checksum.finish().to_be_bytes());
    }
}

/// Encode an RGBA8 buffer directly into a complete PNG file (`IHDR` + single `IDAT` + `IEND`).
pub(crate) fn encode_png_rgba(buffer: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let stride = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| "png width overflow".to_string())?;
    let expected = stride
        .checked_mul(height as usize)
        .ok_or_else(|| "png size overflow".to_string())?;
    if width == 0 || height == 0 || buffer.len() < expected {
        return Err("png invalid dimensions or buffer".to_string());
    }

    // Reserve a modest initial buffer (typical web frame compresses 6-15x).
    let mut out = Vec::with_capacity((expected / 6).max(4096));
    write_png_header(&mut out, width, height);

    // IDAT chunk placeholder: length written after zlib finishes.
    let idat_len_pos = out.len();
    out.extend_from_slice(&0u32.to_be_bytes());
    out.extend_from_slice(b"IDAT");
    let idat_data_start = out.len();

    let mut comp = FastZlibCompressor::new(&mut out);
    let mut filtered = vec![0u8; stride + 1];
    let mut prev: &[u8] = &[];
    for row in buffer[..expected].chunks_exact(stride) {
        comp.write_paeth_row(prev, row, &mut filtered, &mut out);
        prev = row;
    }
    comp.finish(&mut out);

    let idat_data_len = out.len() - idat_data_start;
    let idat_u32 = u32::try_from(idat_data_len).map_err(|_| "png idat overflow".to_string())?;
    out[idat_len_pos..idat_len_pos + 4].copy_from_slice(&idat_u32.to_be_bytes());
    let mut crc = crc32fast::Hasher::new();
    crc.update(b"IDAT");
    crc.update(&out[idat_data_start..]);
    out.extend_from_slice(&crc.finalize().to_be_bytes());

    append_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Write the 8-byte PNG signature and 13-byte RGBA8 IHDR chunk.
pub(crate) fn write_png_header(out: &mut Vec<u8>, width: u32, height: u32) {
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6;
    append_chunk(out, b"IHDR", &ihdr);
}

pub(crate) fn append_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = crc32fast::Hasher::new();
    crc.update(kind);
    crc.update(data);
    out.extend_from_slice(&crc.finalize().to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_zlib_roundtrips_small_and_runs() {
        for case in [
            vec![4u8, 15, 23, 42, 255],
            vec![4u8, 15, 23, 42, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3],
            {
                let mut v = vec![4u8, 15, 23, 42, 255];
                v.resize(5 + 273, 0);
                v.extend_from_slice(&[1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 4, 5]);
                v
            },
            {
                let mut v = vec![4u8, 1, 2, 3, 0];
                v.resize(5 + 2500, 0);
                v.extend_from_slice(&[7, 8, 9, 0]);
                v
            },
        ] {
            let mut out = Vec::new();
            let mut comp = FastZlibCompressor::new(&mut out);
            comp.write_data(&case, &mut out);
            comp.finish(&mut out);
            let dec = fdeflate::decompress_to_vec(&out).unwrap_or_else(|e| {
                panic!("failed on len {}: {:?}", case.len(), e);
            });
            assert_eq!(dec, case);
        }
    }

    #[test]
    fn encode_png_rgba_roundtrips_edge_widths_and_patterns() {
        for &(w, h) in &[
            (1u32, 1u32),
            (1, 5),
            (2, 4),
            (3, 3),
            (4, 4),
            (5, 6),
            (7, 5),
            (15, 4),
            (16, 4),
            (17, 4),
            (19, 4),
            (20, 4),
            (64, 8),
            (320, 12),
        ] {
            let mut rgba = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                for x in 0..w {
                    let off = ((y * w + x) * 4) as usize;
                    match y % 4 {
                        // Solid constant row (triggers all-zero Paeth row after row 0)
                        0 | 1 => {
                            rgba[off] = 42;
                            rgba[off + 1] = 128;
                            rgba[off + 2] = 200;
                            rgba[off + 3] = 255;
                        }
                        // Smooth horizontal + vertical gradient
                        2 => {
                            rgba[off] = (x * 7 + y * 13) as u8;
                            rgba[off + 1] = (x * 3 + y * 29) as u8;
                            rgba[off + 2] = (x * 17) as u8;
                            rgba[off + 3] = 255;
                        }
                        // High-entropy pseudo-random bytes
                        _ => {
                            let h0 = x.wrapping_mul(2654435761) ^ y.wrapping_mul(2246822519);
                            rgba[off] = (h0 & 0xFF) as u8;
                            rgba[off + 1] = ((h0 >> 8) & 0xFF) as u8;
                            rgba[off + 2] = ((h0 >> 16) & 0xFF) as u8;
                            rgba[off + 3] = ((h0 >> 24) & 0xFF) as u8;
                        }
                    }
                }
            }
            let png_bytes = encode_png_rgba(&rgba, w, h).expect("encode_png_rgba");
            let mut dec = png::Decoder::new(std::io::Cursor::new(&png_bytes))
                .read_info()
                .expect("read_info");
            let mut out = vec![0u8; dec.output_buffer_size().unwrap()];
            let info = dec.next_frame(&mut out).expect("next_frame");
            assert_eq!((info.width, info.height), (w, h));
            assert_eq!(&out[..info.buffer_size()], &rgba[..]);
        }

        // Negative controls: invalid dimensions / truncated input must return Err.
        assert!(encode_png_rgba(&[], 0, 4).is_err());
        assert!(encode_png_rgba(&[], 4, 0).is_err());
        assert!(encode_png_rgba(&[0u8; 12], 2, 2).is_err());
    }
}
