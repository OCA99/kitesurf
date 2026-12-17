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

/// Code length of literal byte `0`, whose Huffman code value is zero.
const ZERO_LITERAL_LEN: u32 = LITERAL_PACKED[0] >> 16;

/// Pack the three low bytes of `w` followed by an implicit zero literal into `(bits, nbits)`.
#[inline(always)]
fn pack_three_literals(w: u32) -> (u64, u32) {
    let e0 = LITERAL_PACKED[(w & 0xFF) as usize];
    let e1 = LITERAL_PACKED[((w >> 8) & 0xFF) as usize];
    let e2 = LITERAL_PACKED[((w >> 16) & 0xFF) as usize];
    let n0 = e0 >> 16;
    let n01 = n0 + (e1 >> 16);
    let ntot = n01 + (e2 >> 16) + ZERO_LITERAL_LEN;
    let bits =
        u64::from(e0 & 0xFFFF) | (u64::from(e1 & 0xFFFF) << n0) | (u64::from(e2 & 0xFFFF) << n01);
    (bits, ntot)
}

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

    /// Update with a Paeth-tagged all-zero filtered row (`[PNG_FILTER_PAETH, 0, ...]`).
    fn update_paeth_zero_row(&mut self, row_len: usize) {
        let tag_s1 = u64::from(self.s1) + u64::from(PNG_FILTER_PAETH);
        let adler_mod = u64::from(ADLER_MOD);
        self.s1 = if tag_s1 >= adler_mod {
            (tag_s1 - adler_mod) as u32
        } else {
            tag_s1 as u32
        };
        self.s2 = ((u64::from(self.s2) + (row_len as u64 + 1) * tag_s1) % adler_mod) as u32;
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn hsum_u32x4(v: core::arch::wasm32::v128) -> u64 {
    use core::arch::wasm32::*;
    let pair = i32x4_add(v, i32x4_shuffle::<1, 0, 3, 2>(v, v));
    let sum = i32x4_add(pair, i32x4_shuffle::<2, 3, 0, 1>(pair, pair));
    u64::from(u32x4_extract_lane::<0>(sum))
}

/// Load 16 bytes into a `v128` in memory order (little-endian lanes).
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
pub(crate) fn load_v128(bytes: &[u8; 16]) -> core::arch::wasm32::v128 {
    use core::arch::wasm32::*;
    u64x2(
        u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
        u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
    )
}

/// Store a `v128` to 16 bytes in memory order; inverse of `load_v128`.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn store_v128(dst: &mut [u8; 16], v: core::arch::wasm32::v128) {
    use core::arch::wasm32::*;
    dst[0..8].copy_from_slice(&u64x2_extract_lane::<0>(v).to_le_bytes());
    dst[8..16].copy_from_slice(&u64x2_extract_lane::<1>(v).to_le_bytes());
}

/// Build a `v128` with `px` in lane 3 and zeros in lanes 0..=2.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn load_v128_lane3(px: &[u8; 4]) -> core::arch::wasm32::v128 {
    use core::arch::wasm32::*;
    i32x4(0, 0, 0, i32::from_le_bytes(*px))
}

/// Reduces combined `16 * s2_v + weighted_v` accumulator; `hsum` fits `u32` for <=347 chunks.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn adler32_reduce_simd(
    s1: u32,
    s2: u32,
    nchunks: usize,
    s1_v: core::arch::wasm32::v128,
    acc_v: core::arch::wasm32::v128,
) -> (u32, u32) {
    let s1_delta = hsum_u32x4(s1_v);
    let s2_total = u64::from(s2) + u64::from(s1) * (nchunks as u64) * 16 + hsum_u32x4(acc_v);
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
    let ones = i16x8_splat(1);
    let mut s1_v = i32x4_splat(0);
    let mut acc_v = i32x4_splat(0);

    for chunk in chunks {
        let v = load_v128(chunk);
        let lo = u16x8_extend_low_u8x16(v);
        let hi = u16x8_extend_high_u8x16(v);
        let weighted = i32x4_add(i32x4_dot_i16x8(lo, w_lo), i32x4_dot_i16x8(hi, w_hi));
        acc_v = i32x4_add(acc_v, i32x4_add(i32x4_shl(s1_v, 4), weighted));
        s1_v = i32x4_add(s1_v, i32x4_dot_i16x8(i16x8_add(lo, hi), ones));
    }

    adler32_reduce_simd(s1, s2, chunks.len(), s1_v, acc_v)
}

/// Fast scanline equality check; an equal row Paeth-filters to all zeros.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline]
fn rows_equal(row: &[u8], previous: &[u8]) -> bool {
    use core::arch::wasm32::*;
    let (row_chunks, row_tail) = row.as_chunks::<16>();
    let (prev_chunks, prev_tail) = previous.as_chunks::<16>();
    if row_chunks.len() != prev_chunks.len() {
        return false;
    }
    for (rc, pc) in row_chunks.iter().zip(prev_chunks) {
        if v128_any_true(v128_xor(load_v128(rc), load_v128(pc))) {
            return false;
        }
    }
    row_tail == prev_tail
}

#[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
#[inline]
fn rows_equal(row: &[u8], previous: &[u8]) -> bool {
    row == previous
}

/// Pure 16-lane `u8x16` exact PNG Paeth predictor.
/// Uses `pc = max(pa, pb)` when signs match, else `|pa - pb|`; the former keeps
/// every Paeth comparison decision identical because it still bounds both `pa` and `pb`.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn paeth_u8x16(
    a: core::arch::wasm32::v128,
    b: core::arch::wasm32::v128,
    c: core::arch::wasm32::v128,
) -> core::arch::wasm32::v128 {
    use core::arch::wasm32::*;
    let max_bc = u8x16_max(b, c);
    let min_bc = u8x16_min(b, c);
    let max_ac = u8x16_max(a, c);
    let min_ac = u8x16_min(a, c);
    let different_sign = v128_xor(i8x16_eq(min_bc, c), i8x16_eq(min_ac, c));
    let pa = i8x16_sub(max_bc, min_bc);
    let pb = i8x16_sub(max_ac, min_ac);
    let max_ab = u8x16_max(pa, pb);
    let min_ab = u8x16_min(pa, pb);
    let pc = i8x16_sub(max_ab, v128_and(min_ab, different_sign));
    let use_a = u8x16_le(pa, u8x16_min(pb, pc));
    let bc = v128_bitselect(b, c, u8x16_le(pb, pc));
    v128_bitselect(a, bc, use_a)
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline(always)]
fn adler_add_pixel_diff(s1: u32, s2: u32, diff: u32) -> (u32, u32) {
    let bytes = diff.to_le_bytes();
    let b0 = u32::from(bytes[0]);
    let b1 = u32::from(bytes[1]);
    let b2 = u32::from(bytes[2]);
    let b3 = u32::from(bytes[3]);
    (
        s1 + b0 + b1 + b2 + b3,
        s2 + 4 * s1 + 4 * b0 + 3 * b1 + 2 * b2 + b3,
    )
}

/// Paeth row filter fused with Adler-32 checksum update in one pass.
pub(crate) fn filter_paeth_rgba_and_adler32(
    previous: &[u8],
    row: &[u8],
    out: &mut [u8],
    adler: &mut FastAdler32,
) {
    debug_assert_eq!(out.len(), row.len() + 1);
    debug_assert_eq!(previous.len(), row.len());
    out[0] = PNG_FILTER_PAETH;
    if row.is_empty() {
        adler.update(&out[..1]);
        return;
    }

    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        let dst = &mut out[1..];
        let mut s1 = adler.s1 + u32::from(PNG_FILTER_PAETH);
        let mut s2 = adler.s2 + s1;
        // First pixel: `a = 0, c = 0`, so Paeth always predicts `b`.
        if row.len() >= 4 {
            let r = u32::from_le_bytes(row[..4].try_into().unwrap());
            let p = u32::from_le_bytes(previous[..4].try_into().unwrap());
            let diff = i8x16_sub(i32x4(r as i32, 0, 0, 0), i32x4(p as i32, 0, 0, 0));
            let d = i32x4_extract_lane::<0>(diff) as u32;
            let d4: &mut [u8; 4] = (&mut dst[..4]).try_into().unwrap();
            *d4 = d.to_le_bytes();
            (s1, s2) = adler_add_pixel_diff(s1, s2, d);
        } else {
            for k in 0..row.len() {
                let d = row[k].wrapping_sub(previous[k]);
                dst[k] = d;
                s1 += u32::from(d);
                s2 += s1;
            }
        }

        let w_lo = i16x8(16, 15, 14, 13, 12, 11, 10, 9);
        let w_hi = i16x8(8, 7, 6, 5, 4, 3, 2, 1);
        let ones = i16x8_splat(1);
        let mut i = 4usize;
        if i + 16 <= row.len() {
            let mut prev_cur = load_v128_lane3(row[0..4].try_into().unwrap());
            let mut prev_b = load_v128_lane3(previous[0..4].try_into().unwrap());
            let (row_chunks, _) = row[4..].as_chunks::<16>();
            let (prev_chunks, _) = previous[4..].as_chunks::<16>();
            let (dst_chunks, _) = dst[4..].as_chunks_mut::<16>();
            let total_chunks = row_chunks
                .len()
                .min(prev_chunks.len())
                .min(dst_chunks.len());
            let row_chunks = &row_chunks[..total_chunks];
            let prev_chunks = &prev_chunks[..total_chunks];
            let dst_chunks = &mut dst_chunks[..total_chunks];
            let mut chunk_idx = 0usize;
            while chunk_idx < total_chunks {
                let mut s1_v = i32x4_splat(0);
                let mut acc_v = i32x4_splat(0);
                let end = (chunk_idx + ADLER_SIMD_CHUNKS_PER_REDUCE).min(total_chunks);
                for ((rc, pc), dc) in row_chunks[chunk_idx..end]
                    .iter()
                    .zip(&prev_chunks[chunk_idx..end])
                    .zip(&mut dst_chunks[chunk_idx..end])
                {
                    let cur = load_v128(rc);
                    let b = load_v128(pc);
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
                    store_v128(dc, diff);
                    let lo = u16x8_extend_low_u8x16(diff);
                    let hi = u16x8_extend_high_u8x16(diff);
                    let weighted = i32x4_add(i32x4_dot_i16x8(lo, w_lo), i32x4_dot_i16x8(hi, w_hi));
                    acc_v = i32x4_add(acc_v, i32x4_add(i32x4_shl(s1_v, 4), weighted));
                    s1_v = i32x4_add(s1_v, i32x4_dot_i16x8(i16x8_add(lo, hi), ones));
                }
                let nchunks = end - chunk_idx;
                chunk_idx = end;
                (s1, s2) = adler32_reduce_simd(s1, s2, nchunks, s1_v, acc_v);
            }
            i = 4 + total_chunks * 16;
            if i < row.len() {
                let mut a_px = i32x4_extract_lane::<3>(prev_cur) as u32;
                let mut c_px = i32x4_extract_lane::<3>(prev_b) as u32;
                let (row4, _) = row[i..].as_chunks::<4>();
                let (prev4, _) = previous[i..].as_chunks::<4>();
                let (dst4, _) = dst[i..].as_chunks_mut::<4>();
                let n4 = row4.len().min(prev4.len()).min(dst4.len());
                for ((rc, pc), dc) in row4[..n4].iter().zip(&prev4[..n4]).zip(&mut dst4[..n4]) {
                    let cur_px = u32::from_le_bytes(*rc);
                    let b_px = u32::from_le_bytes(*pc);
                    let cur = i32x4(cur_px as i32, 0, 0, 0);
                    let b = i32x4(b_px as i32, 0, 0, 0);
                    let a = i32x4(a_px as i32, 0, 0, 0);
                    let c = i32x4(c_px as i32, 0, 0, 0);
                    let diff = i8x16_sub(cur, paeth_u8x16(a, b, c));
                    let d_px = i32x4_extract_lane::<0>(diff) as u32;
                    *dc = d_px.to_le_bytes();
                    (s1, s2) = adler_add_pixel_diff(s1, s2, d_px);
                    a_px = cur_px;
                    c_px = b_px;
                }
                i += n4 * 4;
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
            s1 += u32::from(d);
            s2 += s1;
            i += 1;
        }
        if s1 >= ADLER_MOD {
            s1 -= ADLER_MOD;
        }
        adler.s1 = s1;
        adler.s2 = s2 % ADLER_MOD;
    }

    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    {
        let dst = &mut out[1..];
        let first = row.len().min(4);
        for k in 0..first {
            let d = row[k].wrapping_sub(previous[k]);
            dst[k] = d;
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
        }
        adler.update(out);
    }
}

/// Power-of-two staging buffer size for branchless 8-byte bitstream writes.
/// Masking `*pos & (BIT_BUF_LEN - 1)` lets LLVM prove `p + 8 <= BIT_BUF_LEN + 8` safely.
const BIT_BUF_LEN: usize = 16384;
/// Flush threshold leaving 64 bytes of headroom before `BIT_BUF_LEN` on wide rows.
const BIT_BUF_FLUSH: usize = BIT_BUF_LEN - 64;
/// Max scanline bytes handled in one call-free loop without inner flush checks (<= 2719 px wide).
const MAX_FAST_ROW_BYTES: usize = 10880;
const _: () = assert!(
    BIT_BUF_LEN.is_power_of_two()
        && BIT_BUF_FLUSH + 8 <= BIT_BUF_LEN
        && MAX_FAST_ROW_BYTES + (MAX_FAST_ROW_BYTES >> 1) + 16 <= BIT_BUF_LEN
);

/// Count consecutive leading zero bytes across 16-byte SIMD, 4-byte, and 1-byte tiers.
#[inline(always)]
fn scan_zero_run(mut rest: &[u8]) -> (usize, &[u8]) {
    let mut run = 0usize;
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        let (z16, _) = rest.as_chunks::<16>();
        let mut n16 = 0usize;
        for c in z16 {
            if core::arch::wasm32::v128_any_true(load_v128(c)) {
                break;
            }
            n16 += 1;
        }
        let bytes16 = n16 * 16;
        run += bytes16;
        rest = &rest[bytes16..];
    }
    let (z4, _) = rest.as_chunks::<4>();
    let mut n4 = 0usize;
    for c in z4 {
        if u32::from_le_bytes(*c) != 0 {
            break;
        }
        n4 += 1;
    }
    let bytes4 = n4 * 4;
    run += bytes4;
    rest = &rest[bytes4..];
    let mut n1 = 0usize;
    for &b in rest {
        if b != 0 {
            break;
        }
        n1 += 1;
    }
    (run + n1, &rest[n1..])
}

/// Fast single-block RFC 1950 zlib compressor using `fdeflate`'s fixed Huffman tree.
/// Writes into a reusable staging buffer via a branchless bitstream cursor without `try_table`.
pub(crate) struct FastZlibCompressor {
    checksum: FastAdler32,
    /// Pending low bits (`0..nbits`); invariant `nbits <= 7` between operations.
    buffer: u64,
    nbits: u32,
    buf: [u8; BIT_BUF_LEN + 8],
    pos: usize,
}

impl FastZlibCompressor {
    pub(crate) fn new(out: &mut Vec<u8>) -> Self {
        out.extend_from_slice(&ZLIB_FDEFLATE_HEADER[..53]);
        Self {
            checksum: FastAdler32::new(),
            buffer: u64::from(ZLIB_FDEFLATE_HEADER[53]),
            nbits: 5,
            buf: [0u8; BIT_BUF_LEN + 8],
            pos: 0,
        }
    }

    #[inline(never)]
    fn flush_bit_buf(dst: &[u8; BIT_BUF_LEN + 8], pos: &mut usize, out: &mut Vec<u8>) {
        debug_assert!(*pos <= BIT_BUF_LEN);
        if *pos > 0 {
            out.extend_from_slice(&dst[..(*pos).min(BIT_BUF_LEN)]);
            *pos = 0;
        }
    }

    /// Branchless bitstream append: requires `*nbits <= 7`, `n <= 48`, and `*pos < BIT_BUF_LEN`.
    /// Only the first `(nbits + n) >> 3` bytes are retained when `*pos` advances.
    #[inline(always)]
    fn write_bits_branchless(
        buffer: &mut u64,
        nbits: &mut u32,
        dst: &mut [u8; BIT_BUF_LEN + 8],
        pos: &mut usize,
        bits: u64,
        n: u32,
    ) {
        debug_assert!(*nbits <= 7 && n <= 48 && *pos < BIT_BUF_LEN);
        let b = *buffer | (bits << *nbits);
        let total = *nbits + n;
        let bytes = (total >> 3) as usize;
        let p = *pos & (BIT_BUF_LEN - 1);
        dst[p..p + 8].copy_from_slice(&b.to_le_bytes());
        *pos += bytes;
        *buffer = b >> (total & !7);
        *nbits = total & 7;
    }

    /// Emit a zero-run into `dst` without flushing; caller guarantees enough room in `dst`.
    #[inline(always)]
    fn write_run_no_flush(
        buffer: &mut u64,
        nbits: &mut u32,
        dst: &mut [u8; BIT_BUF_LEN + 8],
        pos: &mut usize,
        mut run: u32,
        prev_was_zero: bool,
    ) {
        if !prev_was_zero {
            // Emit one literal 0 (`code = 0, len = 2`) so distance-1 matches repeat zero.
            Self::write_bits_branchless(buffer, nbits, dst, pos, 0, 2);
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
            Self::write_bits_branchless(buffer, nbits, dst, pos, MAX4_BITS, MAX4_NBITS);
            run -= 1032;
        }
        while run >= 258 {
            Self::write_bits_branchless(buffer, nbits, dst, pos, MAX_BITS, MAX_NBITS);
            run -= 258;
        }

        if run > 4 {
            let entry = RUN_MATCH_PACKED[run as usize - 3];
            Self::write_bits_branchless(
                buffer,
                nbits,
                dst,
                pos,
                u64::from(entry & 0x00FF_FFFF),
                entry >> 24,
            );
        } else if run > 0 {
            Self::write_bits_branchless(buffer, nbits, dst, pos, 0, run * 2);
        }
    }

    #[cold]
    #[inline(never)]
    fn write_run_flushing(
        buffer: &mut u64,
        nbits: &mut u32,
        dst: &mut [u8; BIT_BUF_LEN + 8],
        pos: &mut usize,
        out: &mut Vec<u8>,
        mut run: u32,
        prev_was_zero: bool,
    ) {
        if *pos >= BIT_BUF_FLUSH {
            Self::flush_bit_buf(dst, pos, out);
        }
        if !prev_was_zero {
            Self::write_bits_branchless(buffer, nbits, dst, pos, 0, 2);
            run -= 1;
        }
        // 1032 * 256 = 264,192 zero bytes emit at most 1,280 bytes (< BIT_BUF_LEN - 64).
        const CHUNK: u32 = 1032 * 256;
        while run > CHUNK {
            if *pos + 1400 > BIT_BUF_LEN {
                Self::flush_bit_buf(dst, pos, out);
            }
            Self::write_run_no_flush(buffer, nbits, dst, pos, CHUNK, true);
            run -= CHUNK;
        }
        if *pos + 1400 > BIT_BUF_LEN {
            Self::flush_bit_buf(dst, pos, out);
        }
        Self::write_run_no_flush(buffer, nbits, dst, pos, run, true);
    }

    #[inline(never)]
    fn write_all_zero_paeth_row(&mut self, row_len: usize, out: &mut Vec<u8>) {
        // Entire filtered row is `[PNG_FILTER_PAETH, 0, 0, ...]`: skip re-reading `filtered`.
        let buf = &mut self.buf;
        let mut pos = self.pos;
        let mut buffer = self.buffer;
        let mut nbits = self.nbits;
        let max_out = ((row_len >> 8) * 2) + 16;
        if pos + max_out > BIT_BUF_LEN {
            Self::flush_bit_buf(buf, &mut pos, out);
        }
        let e = LITERAL_PACKED[PNG_FILTER_PAETH as usize];
        Self::write_bits_branchless(
            &mut buffer,
            &mut nbits,
            buf,
            &mut pos,
            u64::from(e & 0xFFFF),
            e >> 16,
        );
        if max_out <= BIT_BUF_LEN {
            Self::write_run_no_flush(
                &mut buffer,
                &mut nbits,
                buf,
                &mut pos,
                row_len as u32,
                false,
            );
        } else {
            Self::write_run_flushing(
                &mut buffer,
                &mut nbits,
                buf,
                &mut pos,
                out,
                row_len as u32,
                false,
            );
        }
        self.pos = pos;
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
        // A Paeth-filtered RGBA row is all zero iff `row == previous`, so identical
        // scanlines skip the filter pass and emit the all-zero row directly.
        if row.len() >= 4 && rows_equal(row, previous) {
            self.checksum.update_paeth_zero_row(row.len());
            self.write_all_zero_paeth_row(row.len(), out);
            return;
        }
        filter_paeth_rgba_and_adler32(previous, row, filtered, &mut self.checksum);
        self.deflate_slice_no_checksum(filtered, out);
    }

    /// Deflate an already-checksummed slice directly into `out`.
    fn deflate_slice_no_checksum(&mut self, data: &[u8], out: &mut Vec<u8>) {
        if data.len() > MAX_FAST_ROW_BYTES {
            self.deflate_slice_wide(data, out);
            return;
        }
        let buf = &mut self.buf;
        let mut pos = self.pos;
        let max_out = data.len() + (data.len() >> 1) + 16;
        if pos + max_out > BIT_BUF_LEN {
            Self::flush_bit_buf(buf, &mut pos, out);
        }

        let mut buffer = self.buffer;
        let mut nbits = self.nbits;
        let mut rest = data;
        let mut prev_was_zero = false;

        // First byte of a PNG scanline is the filter tag (always Paeth); emit it up front
        // so the remaining RGBA pixel bytes stay 4-byte aligned with `[dR, dG, dB, dA]`.
        debug_assert!(rest.len() < 5 || rest[0] == PNG_FILTER_PAETH);
        if rest.len() >= 5 {
            let e = LITERAL_PACKED[PNG_FILTER_PAETH as usize];
            Self::write_bits_branchless(
                &mut buffer,
                &mut nbits,
                buf,
                &mut pos,
                u64::from(e & 0xFFFF),
                e >> 16,
            );
            rest = &rest[1..];
        }

        // Call-free hot loop: `pos + max_out <= BIT_BUF_LEN` holds for the entire row.
        loop {
            if let Some((px, next)) = rest.split_first_chunk::<8>() {
                let w64 = u64::from_le_bytes(*px);
                let w0 = w64 as u32;
                let w1 = (w64 >> 32) as u32;
                // Opaque rows have a zero alpha delta in both pixels; skip its table lookup.
                // `(w - 1) | ...` stays below `0xFF_FFFF` only for `1..=0xFF_FFFF` (rare aliases
                // fall back to the general path).
                let key = w0.wrapping_sub(1) | w1.wrapping_sub(1);
                if key < 0x00FF_FFFF {
                    let (bits0, n0) = pack_three_literals(w0);
                    Self::write_bits_branchless(&mut buffer, &mut nbits, buf, &mut pos, bits0, n0);
                    let (bits1, n1) = pack_three_literals(w1);
                    Self::write_bits_branchless(&mut buffer, &mut nbits, buf, &mut pos, bits1, n1);
                    prev_was_zero = true;
                    rest = next;
                    continue;
                }
            }
            let Some((px, next)) = rest.split_first_chunk::<4>() else {
                break;
            };
            let w = u32::from_le_bytes(*px);
            if w == 0 {
                let (extra, after) = scan_zero_run(next);
                Self::write_run_no_flush(
                    &mut buffer,
                    &mut nbits,
                    buf,
                    &mut pos,
                    (4 + extra) as u32,
                    prev_was_zero,
                );
                prev_was_zero = true;
                rest = after;
                continue;
            }
            // 4 bytes × max 12 bits = max 48 bits, fitting in a single branchless `u64` write.
            let e0 = LITERAL_PACKED[(w & 0xFF) as usize];
            let e1 = LITERAL_PACKED[((w >> 8) & 0xFF) as usize];
            let e2 = LITERAL_PACKED[((w >> 16) & 0xFF) as usize];
            let e3 = LITERAL_PACKED[(w >> 24) as usize];
            let n0 = e0 >> 16;
            let n01 = n0 + (e1 >> 16);
            let n012 = n01 + (e2 >> 16);
            let ntot = n012 + (e3 >> 16);
            let bits = u64::from(e0 & 0xFFFF)
                | (u64::from(e1 & 0xFFFF) << n0)
                | (u64::from(e2 & 0xFFFF) << n01)
                | (u64::from(e3 & 0xFFFF) << n012);
            Self::write_bits_branchless(&mut buffer, &mut nbits, buf, &mut pos, bits, ntot);
            prev_was_zero = (w >> 24) == 0;
            rest = next;
        }

        for &b in rest {
            let e = LITERAL_PACKED[b as usize];
            Self::write_bits_branchless(
                &mut buffer,
                &mut nbits,
                buf,
                &mut pos,
                u64::from(e & 0xFFFF),
                e >> 16,
            );
        }

        self.pos = pos;
        self.buffer = buffer;
        self.nbits = nbits;
    }

    /// Cold fallback for scanlines wider than `MAX_FAST_ROW_BYTES` (> 2719 px RGBA).
    #[cold]
    #[inline(never)]
    fn deflate_slice_wide(&mut self, data: &[u8], out: &mut Vec<u8>) {
        let buf = &mut self.buf;
        let mut pos = self.pos;
        let mut buffer = self.buffer;
        let mut nbits = self.nbits;
        let mut rest = data;
        let mut prev_was_zero = false;

        debug_assert!(rest.len() < 5 || rest[0] == PNG_FILTER_PAETH);
        if rest.len() >= 5 {
            if pos >= BIT_BUF_FLUSH {
                Self::flush_bit_buf(buf, &mut pos, out);
            }
            let e = LITERAL_PACKED[PNG_FILTER_PAETH as usize];
            Self::write_bits_branchless(
                &mut buffer,
                &mut nbits,
                buf,
                &mut pos,
                u64::from(e & 0xFFFF),
                e >> 16,
            );
            rest = &rest[1..];
        }

        while let Some((px, next)) = rest.split_first_chunk::<4>() {
            let w = u32::from_le_bytes(*px);
            if w == 0 {
                let (extra, after) = scan_zero_run(next);
                Self::write_run_flushing(
                    &mut buffer,
                    &mut nbits,
                    buf,
                    &mut pos,
                    out,
                    (4 + extra) as u32,
                    prev_was_zero,
                );
                prev_was_zero = true;
                rest = after;
                continue;
            }
            if pos >= BIT_BUF_FLUSH {
                Self::flush_bit_buf(buf, &mut pos, out);
            }
            let e0 = LITERAL_PACKED[(w & 0xFF) as usize];
            let e1 = LITERAL_PACKED[((w >> 8) & 0xFF) as usize];
            let e2 = LITERAL_PACKED[((w >> 16) & 0xFF) as usize];
            let e3 = LITERAL_PACKED[(w >> 24) as usize];
            let n0 = e0 >> 16;
            let n01 = n0 + (e1 >> 16);
            let n012 = n01 + (e2 >> 16);
            let ntot = n012 + (e3 >> 16);
            let bits = u64::from(e0 & 0xFFFF)
                | (u64::from(e1 & 0xFFFF) << n0)
                | (u64::from(e2 & 0xFFFF) << n01)
                | (u64::from(e3 & 0xFFFF) << n012);
            Self::write_bits_branchless(&mut buffer, &mut nbits, buf, &mut pos, bits, ntot);
            prev_was_zero = (w >> 24) == 0;
            rest = next;
        }

        if !rest.is_empty() {
            if pos >= BIT_BUF_FLUSH {
                Self::flush_bit_buf(buf, &mut pos, out);
            }
            for &b in rest {
                let e = LITERAL_PACKED[b as usize];
                Self::write_bits_branchless(
                    &mut buffer,
                    &mut nbits,
                    buf,
                    &mut pos,
                    u64::from(e & 0xFFFF),
                    e >> 16,
                );
            }
        }

        self.pos = pos;
        self.buffer = buffer;
        self.nbits = nbits;
    }

    pub(crate) fn finish(mut self, out: &mut Vec<u8>) {
        Self::flush_bit_buf(&self.buf, &mut self.pos, out);
        self.buffer |= u64::from(HUFFMAN_CODES[256]) << self.nbits;
        self.nbits += u32::from(HUFFMAN_LENGTHS[256]);
        while self.nbits >= 8 {
            out.push(self.buffer as u8);
            self.buffer >>= 8;
            self.nbits -= 8;
        }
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
    let zeros = vec![0u8; stride];
    let mut prev: &[u8] = &zeros;
    for row in buffer[..expected].chunks_exact(stride) {
        comp.write_paeth_row(prev, row, &mut filtered, &mut out);
        prev = row;
    }
    comp.finish(&mut out);

    let mut idat_data_len = out.len() - idat_data_start;
    let stored_len = (stride + 1)
        .checked_mul(height as usize)
        .and_then(|raw_len| {
            let blocks = raw_len.div_ceil(u16::MAX as usize).max(1);
            raw_len
                .checked_add(5 * blocks)
                .and_then(|len| len.checked_add(6))
        });
    if let Some(stored_len) = stored_len {
        if idat_data_len > stored_len {
            out.truncate(idat_data_start);
            write_stored_zlib(&buffer[..expected], stride, height, &mut filtered, &mut out);
            idat_data_len = out.len() - idat_data_start;
        }
    }

    let idat_u32 = u32::try_from(idat_data_len).map_err(|_| "png idat overflow".to_string())?;
    out[idat_len_pos..idat_len_pos + 4].copy_from_slice(&idat_u32.to_be_bytes());
    let mut crc = crc32fast::Hasher::new();
    crc.update(b"IDAT");
    crc.update(&out[idat_data_start..]);
    out.extend_from_slice(&crc.finalize().to_be_bytes());

    append_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Emit an uncompressed zlib stream of filter-0 rows for a frame deflate expanded.
#[cold]
#[inline(never)]
fn write_stored_zlib(
    rows: &[u8],
    stride: usize,
    height: u32,
    row_buf: &mut [u8],
    out: &mut Vec<u8>,
) {
    const MAX_BLOCK: usize = u16::MAX as usize;
    let raw_len = (stride + 1) * height as usize;
    out.extend_from_slice(&[0x78, 0x01]);
    out.reserve(raw_len + 5 * raw_len.div_ceil(MAX_BLOCK).max(1));
    let mut adler = FastAdler32::new();
    let mut remaining = raw_len;
    let mut block_remaining = 0usize;
    for row in rows.chunks_exact(stride) {
        row_buf[0] = 0;
        row_buf[1..].copy_from_slice(row);
        adler.update(row_buf);
        let mut data = &row_buf[..];
        while !data.is_empty() {
            if block_remaining == 0 {
                let size = remaining.min(MAX_BLOCK) as u16;
                out.push(u8::from(usize::from(size) == remaining));
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(&(!size).to_le_bytes());
                block_remaining = usize::from(size);
            }
            let n = data.len().min(block_remaining);
            out.extend_from_slice(&data[..n]);
            data = &data[n..];
            block_remaining -= n;
            remaining -= n;
        }
    }
    out.extend_from_slice(&adler.finish().to_be_bytes());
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
    fn encode_png_rgba_roundtrips_edge_widths_and_patterns() {
        for &(w, h) in &[
            (1u32, 1u32),
            (3, 3),
            (15, 4),
            (16, 4),
            (17, 4),
            (320, 12),
            (511, 4),
            (512, 4),
            (513, 4),
            (1024, 4),
            (3000, 4),
            (1, 5),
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

    #[test]
    fn encode_png_rgba_incompressible_checkerboard_falls_back_to_stored() {
        let (width, height) = (2560u32, 1440u32);
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                let v = if (x + y) & 1 == 0 { 0x80 } else { 0x00 };
                rgba.extend_from_slice(&[v, v, v, 0xFF]);
            }
        }
        let png_bytes = encode_png_rgba(&rgba, width, height).expect("encode_png_rgba");
        let stride = width as usize * 4;
        let raw_len = (stride + 1) * height as usize;
        let blocks = raw_len.div_ceil(u16::MAX as usize).max(1);
        let stored_zlib_len = 2 + raw_len + 5 * blocks + 4;
        let stored_png_len = 57 + stored_zlib_len;
        assert!(
            png_bytes.len() <= stored_png_len,
            "checkerboard PNG {} bytes exceeded stored {} bytes",
            png_bytes.len(),
            stored_png_len
        );
        assert!(
            png_bytes.len() < 16_777_216,
            "checkerboard PNG {} bytes exceeds 16 MiB",
            png_bytes.len()
        );
        assert_eq!(&png_bytes[41..43], &[0x78, 0x01]);
        assert!(
            png_bytes[43] <= 1,
            "expected a stored DEFLATE block header, got {}",
            png_bytes[43]
        );
        let mut dec = png::Decoder::new(std::io::Cursor::new(&png_bytes))
            .read_info()
            .expect("read_info");
        let mut out = vec![0u8; dec.output_buffer_size().unwrap()];
        let info = dec.next_frame(&mut out).expect("next_frame");
        assert_eq!((info.width, info.height), (width, height));
        assert_eq!(&out[..info.buffer_size()], &rgba[..]);
    }
}
