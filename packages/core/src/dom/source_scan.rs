// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Pre-navigation source scans folded into [`super::scan::DocScanner`]: font requirements,
//! leading doctype byte offset, and inline `on*=` event-handler attribute detection.

use serde::Serialize;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct SourceFontScan {
    pub outline: bool,
    #[serde(rename = "outlineNonLatin")]
    pub outline_non_latin: bool,
    pub symbols: bool,
    pub symbols2: bool,
    pub math: bool,
    pub emoji: bool,
    pub cjk: bool,
    #[serde(rename = "cjkRegions")]
    pub cjk_regions: Vec<&'static str>,
    pub mono: bool,
    pub serif: bool,
    pub scripts: Vec<&'static str>,
    #[serde(rename = "namedRefs")]
    pub named_refs: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct SourceDoctype {
    pub markup: String,
    #[serde(rename = "utf8End")]
    pub utf8_end: usize,
    pub name: String,
    #[serde(rename = "publicId")]
    pub public_id: String,
    #[serde(rename = "systemId")]
    pub system_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct SourceScan {
    pub fonts: SourceFontScan,
    #[serde(rename = "eventHandlerAttributes")]
    pub event_handler_attributes: bool,
    pub doctype: Option<SourceDoctype>,
}

/// Script face tags in registration order, matching `SCRIPT_RANGES` in `source-scan.ts`.
pub(crate) const SCRIPT_TAGS: [&str; 20] = [
    "Latn", "Arab", "Hebr", "Deva", "Thai", "Beng", "Taml", "Ethi", "Guru", "Gujr", "Knda", "Mlym",
    "Telu", "Sinh", "Mymr", "Khmr", "Laoo", "Geor", "Armn", "Hang",
];

const FLAG_ARAB: u32 = 1 << 1;
const FLAG_HEBR: u32 = 1 << 2;
const FLAG_ARMN: u32 = 1 << 18;
const FLAG_HANG: u32 = 1 << 19;
const FLAG_EMOJI: u32 = 1 << 20;
const FLAG_CJK: u32 = 1 << 21;
const FLAG_CJK_JP: u32 = 1 << 22;
const FLAG_SYMBOLS: u32 = 1 << 23;
const FLAG_SYMBOLS2: u32 = 1 << 24;
const FLAG_MATH: u32 = 1 << 25;
const ALL_CODEPOINT_FLAGS: u32 = (1 << 26) - 1;

/// Codepoints outside NotoSans's guaranteed Latin/Greek/Cyrillic, Latin Extended Additional,
/// General Punctuation, and Currency Symbols; matches `NON_LATIN_SVG` in `source-scan.ts`.
#[inline]
pub(crate) fn is_non_latin_svg(cp: u32) -> bool {
    matches!(
        cp,
        0x0530..=0x1DFF | 0x1F00..=0x1FFF | 0x2070..=0x209F | 0x20D0..=0x10FFFF
    )
}

#[inline]
pub(crate) fn is_emoji_cp(cp: u32) -> bool {
    matches!(
        cp,
        0x1F000..=0x1FFFF
            | 0x231A..=0x231B
            | 0x23E9..=0x23EC
            | 0x23F0
            | 0x23F3
            | 0x25FD..=0x25FE
            | 0x2614..=0x2615
            | 0x2648..=0x2653
            | 0x267F
            | 0x2693
            | 0x26A1
            | 0x26AA..=0x26AB
            | 0x26BD..=0x26BE
            | 0x26C4..=0x26C5
            | 0x26CE
            | 0x26D4
            | 0x26EA
            | 0x26F2..=0x26F3
            | 0x26F5
            | 0x26FA
            | 0x26FD
            | 0x2705
            | 0x270A..=0x270B
            | 0x2728
            | 0x274C
            | 0x274E
            | 0x2753..=0x2755
            | 0x2757
            | 0x2795..=0x2797
            | 0x27B0
            | 0x27BF
            | 0x2B1B..=0x2B1C
            | 0x2B50
            | 0x2B55
            | 0xFE0F
    )
}

#[inline]
pub(crate) fn is_cjk_cp(cp: u32) -> bool {
    matches!(
        cp,
        0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
    )
}

#[inline]
pub(crate) fn is_cjk_jp_cp(cp: u32) -> bool {
    matches!(cp, 0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F)
}

#[inline]
pub(crate) fn is_symbols2_exclusive(cp: u32) -> bool {
    matches!(
        cp,
        0x21AF
            | 0x21E6..=0x21F0
            | 0x21F3
            | 0x2218..=0x2219
            | 0x2299
            | 0x22C4..=0x22C6
            | 0x2316
            | 0x2318
            | 0x231A..=0x231B
            | 0x2324..=0x2328
            | 0x232B
            | 0x237B
            | 0x237D..=0x237F
            | 0x23CE..=0x23CF
            | 0x23E9..=0x23EA
            | 0x23ED..=0x23EF
            | 0x23F1..=0x2426
            | 0x2440..=0x244A
            | 0x25A0..=0x25CB
            | 0x25CD..=0x2609
            | 0x260E..=0x2612
            | 0x2614..=0x2623
            | 0x2630..=0x2637
            | 0x263C
            | 0x2654..=0x2668
            | 0x267F..=0x268F
            | 0x269E..=0x26A1
            | 0x26AA..=0x26AC
            | 0x26BD..=0x26CD
            | 0x26CF..=0x26E1
            | 0x2700..=0x2704
            | 0x2706..=0x2709
            | 0x270B..=0x271C
            | 0x2722..=0x2727
            | 0x2729..=0x274B
            | 0x274D
            | 0x274F..=0x2753
            | 0x2756..=0x2775
            | 0x2794
            | 0x2798..=0x27AF
            | 0x27B1..=0x27BE
            | 0x2800..=0x28FF
            | 0x2981
            | 0x29BF
            | 0x29EB
            | 0x2B00..=0x2B0D
            | 0x2B12..=0x2B2F
            | 0x2B4D..=0x2B73
            | 0x2B76..=0x2B95
            | 0x2B97..=0x2BFD
            | 0x2BFF
    )
}

#[inline]
pub(crate) fn is_math_exclusive(cp: u32) -> bool {
    matches!(
        cp,
        0x219A..=0x21AE
            | 0x21B0..=0x21E5
            | 0x21F1..=0x21F2
            | 0x21F4..=0x2211
            | 0x2213..=0x2217
            | 0x221A..=0x2298
            | 0x229A..=0x22C3
            | 0x22C7..=0x22FF
            | 0x2310
            | 0x2319
            | 0x2320..=0x2321
            | 0x2336..=0x237A
            | 0x2395
            | 0x239B..=0x23AE
            | 0x23B0..=0x23B9
            | 0x23DC..=0x23E1
            | 0x2500
            | 0x2506
            | 0x250C
            | 0x2510
            | 0x2514
            | 0x2518
            | 0x2550
            | 0x2571..=0x2572
            | 0x2577
            | 0x2580
            | 0x2584
            | 0x2588
            | 0x258C
            | 0x2590..=0x2593
            | 0x27C0..=0x27FF
            | 0x2900..=0x2920
            | 0x2923..=0x2980
            | 0x2982..=0x29BE
            | 0x29C0..=0x29EA
            | 0x29EC..=0x2AFF
            | 0x2B0E..=0x2B11
            | 0x2B30..=0x2B4C
            | 0x2BFE
    )
}

/// Bitmask of `SCRIPT_TAGS` indices (0..20) matched by `cp`.
#[inline]
pub(crate) fn script_bits_for_cp(cp: u32) -> u32 {
    match cp {
        0x10FB
        | 0x1ABF..=0x1AC0
        | 0x1AC5
        | 0x1AC7..=0x1ACE
        | 0x1DF6..=0x1DF9
        | 0x2E43..=0x2E5D
        | 0xA700..=0xA716
        | 0xA7AF
        | 0xA7B8..=0xA7CA
        | 0xA7D0..=0xA7D1
        | 0xA7D3
        | 0xA7D5..=0xA7D9
        | 0xA7F2..=0xA7F6
        | 0xAB66..=0xAB6B
        | 0xFB00
        | 0xFB05..=0xFB06 => 1 << 0, // Latn
        0x0600..=0x06FF | 0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => {
            1 << 1 // Arab
        }
        0x0590..=0x05FF | 0xFB1D..=0xFB4F => 1 << 2, // Hebr
        0x0900..=0x097F | 0xA8E0..=0xA8FF => 1 << 3, // Deva
        0x0E00..=0x0E7F => 1 << 4,                   // Thai
        0x0980..=0x09FF => 1 << 5,                   // Beng
        0x0B80..=0x0BFF => 1 << 6,                   // Taml
        0x1200..=0x139F | 0x2D80..=0x2DDF => 1 << 7, // Ethi
        0x0A00..=0x0A7F => 1 << 8,                   // Guru
        0x0A80..=0x0AFF => 1 << 9,                   // Gujr
        0x0C80..=0x0CFF => 1 << 10,                  // Knda
        0x0D00..=0x0D7F => 1 << 11,                  // Mlym
        0x0C00..=0x0C7F => 1 << 12,                  // Telu
        0x0D80..=0x0DFF => 1 << 13,                  // Sinh
        0x1000..=0x109F | 0xAA60..=0xAA7F | 0xA9E0..=0xA9FF => 1 << 14, // Mymr
        0x1780..=0x17FF | 0x19E0..=0x19FF => 1 << 15, // Khmr
        0x0E80..=0x0EFF => 1 << 16,                  // Laoo
        0x10A0..=0x10FA | 0x10FC..=0x10FF | 0x2D00..=0x2D2F | 0x1C90..=0x1CBF => 1 << 17, // Geor
        0x0530..=0x058F | 0xFB13..=0xFB17 => 1 << 18, // Armn
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7FF | 0xFFA0..=0xFFDC => {
            1 << 19 // Hang
        }
        _ => 0,
    }
}

/// Note: U+10FB is in both `Latn` and `Geor` in `SCRIPT_RANGES`; include both bits.
#[inline]
fn script_bits(cp: u32) -> u32 {
    if cp == 0x10FB {
        (1 << 0) | (1 << 17)
    } else {
        script_bits_for_cp(cp)
    }
}

#[inline]
fn classify_codepoint(cp: u32, flags: &mut u32, in_svg: bool, svg_non_latin: &mut bool) {
    if cp < 0x0530 || (0x2000..=0x206F).contains(&cp) {
        return;
    }
    if in_svg && !*svg_non_latin && is_non_latin_svg(cp) {
        *svg_non_latin = true;
    }
    if (0x2100..=0x2BFF).contains(&cp) {
        *flags |= FLAG_SYMBOLS;
        if (*flags & FLAG_SYMBOLS2) == 0 && is_symbols2_exclusive(cp) {
            *flags |= FLAG_SYMBOLS2;
        }
        if (*flags & FLAG_MATH) == 0 && is_math_exclusive(cp) {
            *flags |= FLAG_MATH;
        }
    }
    if (*flags & FLAG_EMOJI) == 0 && is_emoji_cp(cp) {
        *flags |= FLAG_EMOJI;
    }
    if (*flags & FLAG_CJK) == 0 && is_cjk_cp(cp) {
        *flags |= FLAG_CJK;
    }
    if (*flags & FLAG_CJK_JP) == 0 && is_cjk_jp_cp(cp) {
        *flags |= FLAG_CJK_JP;
    }
    *flags |= script_bits(cp);
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
const SIMD_LANE_BYTES: usize = 16;
#[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
const ASCII_HIGH_BITS_U64: u64 = 0x8080_8080_8080_8080;
const ASCII_HIGH_BIT: u8 = 0x80;
const ASCII_CASE_BIT: u8 = 0x20;
const MONO_TAIL_CAP: usize = 16;

/// Safe 16-byte unaligned wasm32 SIMD128 load; LLVM lowers `u64x2` of two little-endian `u64`s
/// directly to a single `v128.load` instruction without `unsafe`.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline]
pub(crate) fn load_v128(chunk: &[u8; SIMD_LANE_BYTES]) -> core::arch::wasm32::v128 {
    let lo = u64::from_le_bytes([
        chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
    ]);
    let hi = u64::from_le_bytes([
        chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14], chunk[15],
    ]);
    core::arch::wasm32::u64x2(lo, hi)
}

/// The four 16-byte vectors starting at `start`, or `None` when fewer than 64 bytes remain.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline]
fn simd_lanes(bytes: &[u8], start: usize) -> Option<[core::arch::wasm32::v128; 4]> {
    let lane = |offset: usize| {
        bytes
            .get(start + offset..start + offset + SIMD_LANE_BYTES)
            .and_then(|s| <&[u8; SIMD_LANE_BYTES]>::try_from(s).ok())
            .map(load_v128)
    };
    Some([
        lane(0)?,
        lane(SIMD_LANE_BYTES)?,
        lane(SIMD_LANE_BYTES * 2)?,
        lane(SIMD_LANE_BYTES * 3)?,
    ])
}

/// Index of the first non-ASCII byte (`>= 0x80`), or `bytes.len()` when all ASCII.
#[inline]
fn find_non_ascii(bytes: &[u8]) -> usize {
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::{i8x16_bitmask, v128_or};
        const SIMD_STRIDE_BYTES: usize = SIMD_LANE_BYTES * 4;
        let mut i = 0;
        while i + SIMD_STRIDE_BYTES <= bytes.len() {
            let Some(lanes) = simd_lanes(bytes, i) else {
                break;
            };
            let any = v128_or(v128_or(lanes[0], lanes[1]), v128_or(lanes[2], lanes[3]));
            if i8x16_bitmask(any) != 0 {
                for (lane, vector) in lanes.iter().enumerate() {
                    let mask = i8x16_bitmask(*vector);
                    if mask != 0 {
                        return i + lane * SIMD_LANE_BYTES + mask.trailing_zeros() as usize;
                    }
                }
            }
            i += SIMD_STRIDE_BYTES;
        }
        for chunk in bytes[i..].chunks_exact(SIMD_LANE_BYTES) {
            if let Ok(arr) = <&[u8; SIMD_LANE_BYTES]>::try_from(chunk) {
                let mask = i8x16_bitmask(load_v128(arr));
                if mask != 0 {
                    return i + (mask.trailing_zeros() as usize);
                }
            }
            i += SIMD_LANE_BYTES;
        }
        while i < bytes.len() && bytes[i] < ASCII_HIGH_BIT {
            i += 1;
        }
        i
    }
    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    {
        let mut i = 0;
        for chunk in bytes.chunks_exact(8) {
            let Ok(arr) = <[u8; 8]>::try_from(chunk) else {
                break;
            };
            let hi = u64::from_le_bytes(arr) & ASCII_HIGH_BITS_U64;
            if hi != 0 {
                return i + ((hi.trailing_zeros() as usize) >> 3);
            }
            i += 8;
        }
        while i < bytes.len() && bytes[i] < ASCII_HIGH_BIT {
            i += 1;
        }
        i
    }
}

/// Decodes one non-ASCII UTF-8 scalar at `bytes[0]` and returns `(codepoint, byte_len)`.
#[inline]
fn decode_utf8_non_ascii(bytes: &[u8]) -> (u32, usize) {
    let b0 = bytes[0];
    if b0 < 0xE0 {
        if bytes.len() >= 2 {
            let cp = (((b0 & 0x1F) as u32) << 6) | ((bytes[1] & 0x3F) as u32);
            return (cp, 2);
        }
        return (0, 1);
    }
    if b0 < 0xF0 {
        if bytes.len() >= 3 {
            let cp = (((b0 & 0x0F) as u32) << 12)
                | (((bytes[1] & 0x3F) as u32) << 6)
                | ((bytes[2] & 0x3F) as u32);
            return (cp, 3);
        }
        return (0, 1);
    }
    if bytes.len() >= 4 {
        let cp = (((b0 & 0x07) as u32) << 18)
            | (((bytes[1] & 0x3F) as u32) << 12)
            | (((bytes[2] & 0x3F) as u32) << 6)
            | ((bytes[3] & 0x3F) as u32);
        return (cp, 4);
    }
    (0, 1)
}

/// Fast lead-byte skip for UTF-8 blocks whose only possible flags are already set.
#[inline]
fn fast_skip_utf8_lead(bytes: &[u8], flags: u32, in_svg: bool) -> usize {
    let b0 = bytes[0];
    if b0 <= 0xD3 {
        // 0xC2..=0xD3 covers U+0080..=U+04FF (Latin/Greek/Cyrillic): never sets any flag.
        return if b0 >= 0xC2 { 2 } else { 1 };
    }
    if in_svg {
        return 0;
    }
    match b0 {
        // U+0500..=U+057F only sets FLAG_ARMN; U+0580..=U+05BF sets FLAG_ARMN | FLAG_HEBR.
        0xD4..=0xD5 if (flags & FLAG_ARMN) != 0 => 2,
        0xD6 if (flags & (FLAG_ARMN | FLAG_HEBR)) == (FLAG_ARMN | FLAG_HEBR) => 2,
        // U+05C0..=U+05FF only sets FLAG_HEBR.
        0xD7 if (flags & FLAG_HEBR) != 0 => 2,
        // U+0600..=U+06FF and U+0740..=U+077F only set FLAG_ARAB; 0xDC/0xDE..=0xDF set no flags.
        0xD8..=0xDB | 0xDD if (flags & FLAG_ARAB) != 0 => 2,
        0xDC | 0xDE..=0xDF => 2,
        // U+4000..=U+9FFF only ever sets FLAG_CJK.
        0xE4..=0xE9 if (flags & FLAG_CJK) != 0 => 3,
        // U+B000..=U+CFFF (Hangul) only ever sets FLAG_CJK | FLAG_HANG.
        0xEB..=0xEC if (flags & (FLAG_CJK | FLAG_HANG)) == (FLAG_CJK | FLAG_HANG) => 3,
        // U+3000..=U+30FF (`b1 <= 0x83`) only ever sets FLAG_CJK | FLAG_CJK_JP; U+3100..=U+3FFF
        // can also set FLAG_HANG.
        0xE3 if (bytes.len() >= 2
            && bytes[1] <= 0x83
            && (flags & (FLAG_CJK | FLAG_CJK_JP)) == (FLAG_CJK | FLAG_CJK_JP))
            || (flags & (FLAG_CJK | FLAG_CJK_JP | FLAG_HANG))
                == (FLAG_CJK | FLAG_CJK_JP | FLAG_HANG) =>
        {
            3
        }
        // U+10000..=U+3FFFF only ever sets FLAG_EMOJI.
        0xF0 if (flags & FLAG_EMOJI) != 0 => 4,
        // U+40000..=U+10FFFF sets no font-scan flags outside SVG.
        0xF1..=0xF4 => 4,
        _ => 0,
    }
}

fn scan_utf8_codepoints(mut bytes: &[u8], flags: &mut u32, in_svg: bool, svg_non_latin: &mut bool) {
    while !bytes.is_empty() {
        if bytes[0] < 0x80 {
            let skip = find_non_ascii(bytes);
            if skip >= bytes.len() {
                return;
            }
            bytes = &bytes[skip..];
            continue;
        }
        let fast = fast_skip_utf8_lead(bytes, *flags, in_svg && !*svg_non_latin);
        if fast > 0 {
            let step = fast.min(bytes.len());
            bytes = &bytes[step..];
            continue;
        }
        let (cp, len) = decode_utf8_non_ascii(bytes);
        classify_codepoint(cp, flags, in_svg, svg_non_latin);
        bytes = &bytes[len..];
    }
}

/// Scans for the next occurrence of `needle` using `simd128` on wasm32.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[inline]
fn find_byte(bytes: &[u8], needle: u8) -> Option<usize> {
    use core::arch::wasm32::{i8x16_bitmask, i8x16_eq, i8x16_splat};
    let target = i8x16_splat(needle as i8);
    let mut i = 0;
    for chunk in bytes.chunks_exact(SIMD_LANE_BYTES) {
        if let Ok(arr) = <&[u8; SIMD_LANE_BYTES]>::try_from(chunk) {
            let mask = i8x16_bitmask(i8x16_eq(load_v128(arr), target));
            if mask != 0 {
                return Some(i + mask.trailing_zeros() as usize);
            }
        }
        i += SIMD_LANE_BYTES;
    }
    bytes[i..]
        .iter()
        .position(|&b| b == needle)
        .map(|rel| i + rel)
}

#[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
#[inline]
fn find_byte(bytes: &[u8], needle: u8) -> Option<usize> {
    bytes.iter().position(|&b| b == needle)
}

/// Scans numeric character references (`&#...;` / `&#x...;`) inside raw-text bodies where
/// html5ever does not decode entities (e.g. `<script>` assigning `innerHTML = "&#x6F22;"`).
fn scan_numeric_refs(bytes: &[u8], flags: &mut u32, in_svg: bool, svg_non_latin: &mut bool) {
    let mut i = 0;
    while i + 2 < bytes.len() {
        let Some(rel) = find_byte(&bytes[i..], b'&') else {
            return;
        };
        i += rel + 1;
        if i >= bytes.len() || bytes[i] != b'#' {
            continue;
        }
        i += 1;
        let (cp, consumed) = parse_numeric_ref(&bytes[i..]);
        if let Some(cp) = cp {
            classify_codepoint(cp, flags, in_svg, svg_non_latin);
        }
        i += consumed;
    }
}

fn parse_numeric_ref(bytes: &[u8]) -> (Option<u32>, usize) {
    if bytes.is_empty() {
        return (None, 0);
    }
    let (radix, mut i) = if bytes[0] == b'x' || bytes[0] == b'X' {
        (16u32, 1usize)
    } else {
        (10u32, 0usize)
    };
    let start = i;
    let mut acc: u32 = 0;
    while i < bytes.len() {
        let Some(digit) = (bytes[i] as char).to_digit(radix) else {
            break;
        };
        acc = acc.saturating_mul(radix).saturating_add(digit);
        i += 1;
    }
    if i == start {
        return (None, 0);
    }
    let valid = acc > 0 && acc <= 0x10FFFF && !(0xD800..=0xDFFF).contains(&acc);
    (valid.then_some(acc), i)
}

#[inline]
fn is_ascii_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

#[inline]
fn is_event_handler_attr(bytes: &[u8]) -> bool {
    bytes.len() >= 3
        && (bytes[0] | 0x20) == b'o'
        && (bytes[1] | 0x20) == b'n'
        && bytes[2..].iter().all(|&b| is_ascii_word(b))
}

#[inline]
fn matches_ja_lang(val: &str) -> bool {
    let b = val.as_bytes();
    b.len() >= 2
        && b[..2].eq_ignore_ascii_case(b"ja")
        && (b.len() == 2 || !b[2].is_ascii_alphanumeric())
}

#[inline]
fn matches_tc_lang(val: &str) -> bool {
    let b = val.as_bytes();
    if b.len() < 5 || !b[..2].eq_ignore_ascii_case(b"zh") || (b[2] != b'-' && b[2] != b'_') {
        return false;
    }
    let rest = &b[3..];
    if rest.len() >= 4
        && rest[..4].eq_ignore_ascii_case(b"hant")
        && (rest.len() == 4 || !rest[4].is_ascii_alphanumeric())
    {
        return true;
    }
    let two = &rest[..2];
    let matches_region = two.eq_ignore_ascii_case(b"tw")
        || two.eq_ignore_ascii_case(b"hk")
        || two.eq_ignore_ascii_case(b"mo");
    matches_region && (rest.len() == 2 || !rest[2].is_ascii_alphanumeric())
}

/// Whether `ch` is ECMAScript `\s` whitespace, matching JS `trim()` and the doctype scans.
#[inline]
fn is_js_whitespace(ch: char) -> bool {
    let mut buf = [0u8; 4];
    js_ws_len(ch.encode_utf8(&mut buf).as_bytes()) == ch.len_utf8()
}

/// HTML ASCII whitespace, as the initial insertion mode skips before a doctype.
#[inline]
fn is_html_whitespace(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

#[inline]
fn trim_js_whitespace(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

#[inline]
fn trim_start_js_whitespace(s: &str) -> &str {
    s.trim_start_matches(is_js_whitespace)
}

/// Byte length of a leading JS `\s` whitespace character (ASCII or Unicode), or `0` if none.
#[inline]
fn js_ws_len(bytes: &[u8]) -> usize {
    let Some(&b0) = bytes.first() else {
        return 0;
    };
    if b0 < 0x80 {
        // ASCII JS `\s`: \t \n \x0B \x0C \r space.
        return usize::from(matches!(
            b0,
            b' ' | b'\t' | b'\n' | b'\x0B' | b'\x0C' | b'\r'
        ));
    }
    match b0 {
        // U+00A0 NO-BREAK SPACE (`C2 A0`).
        0xC2 if bytes.len() >= 2 && bytes[1] == 0xA0 => 2,
        // U+1680 OGHAM SPACE MARK (`E1 9A 80`).
        0xE1 if bytes.len() >= 3 && bytes[1] == 0x9A && bytes[2] == 0x80 => 3,
        // U+2000..=U+200A, U+2028..=U+2029, U+202F, U+205F (`E2 80 ...` / `E2 81 9F`).
        0xE2 if bytes.len() >= 3 => match (bytes[1], bytes[2]) {
            (0x80, 0x80..=0x8A | 0xA8..=0xA9 | 0xAF) | (0x81, 0x9F) => 3,
            _ => 0,
        },
        // U+3000 IDEOGRAPHIC SPACE (`E3 80 80`).
        0xE3 if bytes.len() >= 3 && bytes[1] == 0x80 && bytes[2] == 0x80 => 3,
        // U+FEFF BOM (`EF BB BF`).
        0xEF if bytes.len() >= 3 && bytes[1] == 0xBB && bytes[2] == 0xBF => 3,
        _ => 0,
    }
}

/// Byte length of a trailing JS `\s` whitespace character, or `0` if none.
#[inline]
fn js_ws_tail_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    let last = bytes[len - 1];
    if last < 0x80 {
        return usize::from(matches!(
            last,
            b' ' | b'\t' | b'\n' | b'\x0B' | b'\x0C' | b'\r'
        ));
    }
    if len >= 2 && js_ws_len(&bytes[len - 2..]) == 2 {
        return 2;
    }
    if len >= 3 && js_ws_len(&bytes[len - 3..]) == 3 {
        return 3;
    }
    0
}

#[inline]
fn dm_sep_len(bytes: &[u8]) -> usize {
    if let Some(&b'+') = bytes.first() {
        return 1;
    }
    if bytes.len() >= 3 && &bytes[..3] == b"%20" {
        return 3;
    }
    js_ws_len(bytes)
}

#[inline]
fn dm_sep_tail_len(bytes: &[u8]) -> usize {
    if let Some(&b'+') = bytes.last() {
        return 1;
    }
    if bytes.ends_with(b"%20") {
        return 3;
    }
    js_ws_tail_len(bytes)
}

/// Verifies `/(?:monospace|font-mono|DM(?:%20|\+|\s)+Mono)/i` anchored at a `"mono"` match.
#[inline]
fn matches_mono_at(bytes: &[u8], pos: usize) -> bool {
    if bytes.len() - pos >= 9 && bytes[pos + 4..pos + 9].eq_ignore_ascii_case(b"space") {
        return true;
    }
    if pos >= 5 && bytes[pos - 5..pos].eq_ignore_ascii_case(b"font-") {
        return true;
    }
    let mut j = pos;
    let mut had_sep = false;
    while j > 0 {
        let step = dm_sep_tail_len(&bytes[..j]);
        if step == 0 {
            break;
        }
        had_sep = true;
        j -= step;
    }
    had_sep && j >= 2 && bytes[j - 2..j].eq_ignore_ascii_case(b"dm")
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
#[cold]
#[inline(never)]
fn matches_mono_in_mask(bytes: &[u8], base: usize, mut mask: u16) -> bool {
    while mask != 0 {
        let lane = mask.trailing_zeros() as usize;
        if matches_mono_at(bytes, base + lane) {
            return true;
        }
        mask &= mask - 1;
    }
    false
}

/// Matches `/(?:monospace|font-mono|DM(?:%20|\+|\s)+Mono)/i` in UTF-8 bytes.
#[cfg_attr(hotpath_wasm, hotpath::measure)]
fn has_mono_face(bytes: &[u8]) -> bool {
    if bytes.len() < 7 {
        return false;
    }
    let mut i = 0;
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    if let Some(first) = bytes
        .get(..SIMD_LANE_BYTES)
        .and_then(|s| <&[u8; 16]>::try_from(s).ok())
    {
        use core::arch::wasm32::{
            i8x16_bitmask, i8x16_eq, i8x16_shuffle, i8x16_splat, u8x16_splat, v128_and, v128_or,
        };
        let case_bit = u8x16_splat(ASCII_CASE_BIT);
        let m_vec = i8x16_splat(b'm' as i8);
        let o_vec = i8x16_splat(b'o' as i8);
        let n_vec = i8x16_splat(b'n' as i8);
        let mut cur = v128_or(load_v128(first), case_bit);
        while let Some(nxt) = bytes
            .get(i + SIMD_LANE_BYTES..i + SIMD_LANE_BYTES * 2)
            .and_then(|s| <&[u8; 16]>::try_from(s).ok())
        {
            let next = v128_or(load_v128(nxt), case_bit);
            let c1 =
                i8x16_shuffle::<1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16>(cur, next);
            let c2 =
                i8x16_shuffle::<2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17>(cur, next);
            let c3 =
                i8x16_shuffle::<3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18>(cur, next);
            let hit = v128_and(
                v128_and(i8x16_eq(cur, m_vec), i8x16_eq(c1, o_vec)),
                v128_and(i8x16_eq(c2, n_vec), i8x16_eq(c3, o_vec)),
            );
            let mask = i8x16_bitmask(hit);
            if mask != 0 && matches_mono_in_mask(bytes, i, mask) {
                return true;
            }
            cur = next;
            i += SIMD_LANE_BYTES;
        }
    }
    while i + 4 <= bytes.len() {
        if (bytes[i] | ASCII_CASE_BIT) == b'm'
            && bytes[i + 1..i + 4].eq_ignore_ascii_case(b"ono")
            && matches_mono_at(bytes, i)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Streaming `<style>` body scanner for `MONO_FACE`, collapsing consecutive `DM` separators into
/// one space in a rolling overlap window so arbitrarily long separator runs stay chunk-invariant.
#[derive(Default)]
struct StyleMonoScanner {
    tail: [u8; MONO_TAIL_CAP],
    tail_len: usize,
}

impl StyleMonoScanner {
    fn reset(&mut self) {
        self.tail_len = 0;
    }

    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn push(&mut self, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return false;
        }
        if self.tail_len > 0 {
            let mut combined = [0u8; MONO_TAIL_CAP * 2];
            combined[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
            let mut len = self.tail_len;
            let mut i = 0;
            let mut prev_sep = false;
            while i < bytes.len() && len < self.tail_len + MONO_TAIL_CAP {
                let step = dm_sep_len(&bytes[i..]);
                if step > 0 {
                    if !prev_sep {
                        combined[len] = b' ';
                        len += 1;
                        prev_sep = true;
                    }
                    i += step;
                } else {
                    combined[len] = bytes[i];
                    len += 1;
                    prev_sep = false;
                    i += 1;
                }
            }
            if has_mono_face(&combined[..len]) {
                return true;
            }
        }
        if has_mono_face(bytes) {
            return true;
        }
        self.update_tail(bytes);
        false
    }

    fn update_tail(&mut self, bytes: &[u8]) {
        // Collect up to `MONO_TAIL_CAP` separator-collapsed bytes from the end of `bytes`.
        let mut rev = [0u8; MONO_TAIL_CAP];
        let mut rev_len = 0;
        let mut end = bytes.len();
        let mut prev_sep = false;
        while end > 0 && rev_len < MONO_TAIL_CAP {
            let step = dm_sep_tail_len(&bytes[..end]);
            if step > 0 {
                if !prev_sep {
                    rev[rev_len] = b' ';
                    rev_len += 1;
                    prev_sep = true;
                }
                end -= step;
            } else {
                rev[rev_len] = bytes[end - 1];
                rev_len += 1;
                prev_sep = false;
                end -= 1;
            }
        }
        if end > 0 {
            self.tail_len = 0;
        }
        for k in (0..rev_len).rev() {
            self.push_tail_byte(rev[k]);
        }
    }

    fn push_tail_byte(&mut self, b: u8) {
        if self.tail_len == MONO_TAIL_CAP {
            self.tail.copy_within(1..MONO_TAIL_CAP, 0);
            self.tail_len -= 1;
        }
        self.tail[self.tail_len] = b;
        self.tail_len += 1;
        let mut popped_sep = false;
        loop {
            let step = dm_sep_tail_len(&self.tail[..self.tail_len]);
            if step == 0 {
                break;
            }
            self.tail_len -= step;
            popped_sep = true;
        }
        if popped_sep {
            self.tail[self.tail_len] = b' ';
            self.tail_len += 1;
        }
    }
}

/// 3-byte ASCII anchor masks on offsets `[1, 2, 3]` of the 15 serif keyword roots (`eri`, `ime`,
/// `eor`, `ara`, `amb`, `ons`, `ala`, `lay`, `ask`, `ook`, `ido`, `err`, `lab`, `abo`, `obo`).
/// Anchoring at offset 1 avoids common prefixes like `con` (`context`, `content`) and `ser`.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
mod serif_simd {
    use super::load_v128;
    use core::arch::wasm32::{
        i8x16, i8x16_bitmask, i8x16_ne, i8x16_shuffle, i8x16_splat, i8x16_sub, i8x16_swizzle, v128,
        v128_and, v128_or,
    };

    struct PrefixTables {
        t0: [i8; 16],
        t1_nib: [i8; 16],
        t2_nib: [i8; 16],
    }

    // Bucket bits: 0=eri 1=ime 2=eor/err 3=ara/amb 4=ons/ook 5=ala/ask 6=lay/lab 7=ido/abo/obo.
    // All pos-0 letters (a, e, i, l, o) are in `a..=o` (exact 1-swizzle via `lc - 'a'`);
    // pos-1 and pos-2 use low-nibble 1-swizzle (`b & 0x0F`), verified by scalar prefix check.
    const fn make_tables() -> PrefixTables {
        let patterns: [([u8; 3], u8); 15] = [
            (*b"eri", 1 << 0),
            (*b"ime", 1 << 1),
            (*b"eor", 1 << 2),
            (*b"err", 1 << 2),
            (*b"ara", 1 << 3),
            (*b"amb", 1 << 3),
            (*b"ons", 1 << 4),
            (*b"ook", 1 << 4),
            (*b"ala", 1 << 5),
            (*b"ask", 1 << 5),
            (*b"lay", 1 << 6),
            (*b"lab", 1 << 6),
            (*b"ido", 1 << 7),
            (*b"abo", 1 << 7),
            (*b"obo", 1 << 7),
        ];
        let mut t0 = [0u8; 16];
        let mut t1_nib = [0u8; 16];
        let mut t2_nib = [0u8; 16];
        let mut idx = 0;
        while idx < patterns.len() {
            let (p, bit) = patterns[idx];
            t0[(p[0] - b'a') as usize] |= bit;
            t1_nib[(p[1] & 0x0F) as usize] |= bit;
            t2_nib[(p[2] & 0x0F) as usize] |= bit;
            idx += 1;
        }
        const fn to_i8(a: [u8; 16]) -> [i8; 16] {
            let mut out = [0i8; 16];
            let mut k = 0;
            while k < 16 {
                out[k] = a[k] as i8;
                k += 1;
            }
            out
        }
        PrefixTables {
            t0: to_i8(t0),
            t1_nib: to_i8(t1_nib),
            t2_nib: to_i8(t2_nib),
        }
    }

    const TABLES: PrefixTables = make_tables();

    #[inline]
    fn splat_table(t: [i8; 16]) -> v128 {
        i8x16(
            t[0], t[1], t[2], t[3], t[4], t[5], t[6], t[7], t[8], t[9], t[10], t[11], t[12], t[13],
            t[14], t[15],
        )
    }

    #[inline]
    fn block_hits(
        cur: v128,
        next: v128,
        t0: v128,
        t1_nib: v128,
        t2_nib: v128,
        a_vec: v128,
        nib_mask: v128,
    ) -> v128 {
        let v1 = i8x16_shuffle::<1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16>(cur, next);
        let v2 = i8x16_shuffle::<2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17>(cur, next);
        let m0 = i8x16_swizzle(t0, i8x16_sub(cur, a_vec));
        let m1 = i8x16_swizzle(t1_nib, v128_and(v1, nib_mask));
        let m2 = i8x16_swizzle(t2_nib, v128_and(v2, nib_mask));
        v128_and(v128_and(m0, m1), m2)
    }

    /// Scans `bytes[start..]` for any serif keyword (all >= 4 bytes) using offset `[1, 2, 3]`,
    /// calling `verify(pos)` with the keyword start index `pos`.
    pub(super) fn scan_prefixes(
        bytes: &[u8],
        start: usize,
        mut verify: impl FnMut(usize) -> bool,
    ) -> bool {
        use core::arch::wasm32::v128_any_true;
        if bytes.len() < start + 4 {
            return false;
        }
        let t0 = splat_table(TABLES.t0);
        let t1_nib = splat_table(TABLES.t1_nib);
        let t2_nib = splat_table(TABLES.t2_nib);
        let zero = i8x16_splat(0);
        let case_bit = i8x16_splat(0x20);
        let a_vec = i8x16_splat(b'a' as i8);
        let nib_mask = i8x16_splat(0x0F);

        #[inline]
        fn verify_hits<F: FnMut(usize) -> bool>(
            bytes: &[u8],
            base: usize,
            hits: v128,
            zero: v128,
            verify: &mut F,
        ) -> bool {
            let mut mask = i8x16_bitmask(i8x16_ne(hits, zero));
            while mask != 0 {
                let pos = base + (mask.trailing_zeros() as usize) - 1;
                if super::matches_serif_prefix_scalar(bytes, pos) && verify(pos) {
                    return true;
                }
                mask &= mask - 1;
            }
            false
        }

        let mut i = start + 1;
        if let Some(first) = bytes
            .get(i..i + 16)
            .and_then(|s| <&[u8; 16]>::try_from(s).ok())
        {
            let mut cur = v128_or(load_v128(first), case_bit);
            // Single 16 B stride keeps all 6 LUT/mask constants in x86-64's 16 XMMs without spills.
            while let Some(nxt) = bytes
                .get(i + 16..i + 32)
                .and_then(|s| <&[u8; 16]>::try_from(s).ok())
            {
                let next = v128_or(load_v128(nxt), case_bit);
                let hits = block_hits(cur, next, t0, t1_nib, t2_nib, a_vec, nib_mask);
                if v128_any_true(hits) && verify_hits(bytes, i, hits, zero, &mut verify) {
                    return true;
                }
                cur = next;
                i += 16;
            }
        }
        let mut pos = i - 1;
        while pos + 4 <= bytes.len() {
            if super::matches_serif_prefix_scalar(bytes, pos) && verify(pos) {
                return true;
            }
            pos += 1;
        }
        false
    }
}

/// Scalar 3-byte prefix table (used on non-wasm32 hosts and the `< 18`-byte tail on wasm32).
#[inline]
fn matches_serif_prefix_scalar(bytes: &[u8], i: usize) -> bool {
    let b0 = bytes[i] | 0x20;
    let b1 = bytes[i + 1] | 0x20;
    let b2 = bytes[i + 2] | 0x20;
    match b0 {
        b's' => {
            (b1 == b'e' && b2 == b'r') || (b1 == b'l' && b2 == b'a') || (b1 == b'a' && b2 == b'b')
        }
        b't' => b1 == b'i' && b2 == b'm',
        b'g' => (b1 == b'e' && b2 == b'o') || (b1 == b'a' && b2 == b'r'),
        b'c' => (b1 == b'a' && b2 == b'm') || (b1 == b'o' && b2 == b'n'),
        b'p' => (b1 == b'a' && b2 == b'l') || (b1 == b'l' && b2 == b'a'),
        b'b' => (b1 == b'a' && b2 == b's') || (b1 == b'o' && b2 == b'o'),
        b'd' => b1 == b'i' && b2 == b'd',
        b'm' => b1 == b'e' && b2 == b'r',
        b'r' => b1 == b'o' && b2 == b'b',
        _ => false,
    }
}

const SERIF_TAIL_CAP: usize = 48;
/// Left-context bytes preserved before the active 32-byte scan window so `pos - 10..pos`
/// (`sans-serif` / `sans-`) is always in bounds whenever preceding bytes existed.
const SERIF_LEFT_CTX: usize = 16;
const SERIF_BRIDGE_TAKE: usize = 64;
const SANS_SERIF_LEN: usize = 10;

/// Chunk-invariant streaming matcher for `needsSerif` in `source-scan.ts`.
/// Collapses consecutive JS whitespace in the rolling overlap window to a single space so
/// arbitrarily long whitespace runs in `roboto slab` / `book antiqua` stay chunk-invariant.
pub(crate) struct SerifScanner {
    found: bool,
    tail: [u8; SERIF_TAIL_CAP],
    tail_len: usize,
    has_dropped_prefix: bool,
}

impl Default for SerifScanner {
    fn default() -> Self {
        Self {
            found: false,
            tail: [0; SERIF_TAIL_CAP],
            tail_len: 0,
            has_dropped_prefix: false,
        }
    }
}

impl SerifScanner {
    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        if self.found || chunk.is_empty() {
            return;
        }
        if self.tail_len > 0 {
            let mut bridge = [0u8; SERIF_TAIL_CAP + SERIF_BRIDGE_TAKE];
            bridge[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
            let mut blen = self.tail_len;
            let mut i = 0;
            while i < chunk.len() && blen < self.tail_len + SERIF_BRIDGE_TAKE {
                let ws = js_ws_len(&chunk[i..]);
                if ws > 0 {
                    if blen == 0 || bridge[blen - 1] != b' ' {
                        bridge[blen] = b' ';
                        blen += 1;
                    }
                    i += ws;
                } else {
                    bridge[blen] = chunk[i];
                    blen += 1;
                    i += 1;
                }
            }
            let bridge_start = if self.has_dropped_prefix {
                SERIF_LEFT_CTX
            } else {
                0
            };
            if self.scan_slice(&bridge[..blen], bridge_start, true) {
                self.found = true;
                return;
            }
        }
        // Start at `SANS_SERIF_LEN` when a tail existed so `chunk[pos - 10..pos]` is always in
        // bounds; positions `0..10` already had up to `SERIF_BRIDGE_TAKE` right-context bytes.
        let interior_start = if self.tail_len > 0 { SANS_SERIF_LEN } else { 0 };
        if chunk.len() > interior_start && self.scan_slice(chunk, interior_start, true) {
            self.found = true;
            return;
        }
        self.update_tail(chunk);
    }

    pub(crate) fn finish(&mut self) -> bool {
        if self.found || self.tail_len == 0 {
            return self.found;
        }
        // Final pass on `tail` with EOF as the right boundary; start after `SERIF_LEFT_CTX` when
        // bytes preceded `tail`, so `sans-` / `sans-serif` left context is never clipped.
        let tail_copy = self.tail;
        let finish_start = if self.has_dropped_prefix {
            SERIF_LEFT_CTX
        } else {
            0
        };
        if self.scan_slice(&tail_copy[..self.tail_len], finish_start, false) {
            self.found = true;
        }
        self.found
    }

    fn scan_slice(&mut self, bytes: &[u8], start: usize, is_bridge: bool) -> bool {
        // When `is_bridge`, stop checking right-boundary-dependent matches that reach the end of
        // the truncated bridge; the main scan or `finish()` re-checks them with full right context.
        let verify = |pos: usize| verify_serif_at(bytes, pos, is_bridge);
        #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
        {
            serif_simd::scan_prefixes(bytes, start, verify)
        }
        #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
        {
            let mut i = start;
            while i + 3 <= bytes.len() {
                if matches_serif_prefix_scalar(bytes, i) && verify(i) {
                    return true;
                }
                i += 1;
            }
            false
        }
    }

    fn update_tail(&mut self, chunk: &[u8]) {
        // Walk backwards from `chunk` end, collapsing consecutive JS whitespace to one `b' '`,
        // until at most `SERIF_TAIL_CAP` collapsed bytes are collected.
        let mut rev = [0u8; SERIF_TAIL_CAP];
        let mut rlen = 0;
        let mut end = chunk.len();
        while end > 0 && rlen < SERIF_TAIL_CAP {
            let ws = js_ws_tail_len(&chunk[..end]);
            if ws > 0 {
                if rlen == 0 || rev[rlen - 1] != b' ' {
                    rev[rlen] = b' ';
                    rlen += 1;
                }
                end -= ws;
            } else {
                end -= 1;
                rev[rlen] = chunk[end];
                rlen += 1;
            }
        }
        if end > 0 {
            self.has_dropped_prefix = true;
            for k in 0..rlen {
                self.tail[k] = rev[rlen - 1 - k];
            }
            self.tail_len = rlen;
            return;
        }
        for k in (0..rlen).rev() {
            let b = rev[k];
            if b == b' ' && self.tail_len > 0 && self.tail[self.tail_len - 1] == b' ' {
                continue;
            }
            if self.tail_len == SERIF_TAIL_CAP {
                self.tail.copy_within(1..SERIF_TAIL_CAP, 0);
                self.tail[SERIF_TAIL_CAP - 1] = b;
                self.has_dropped_prefix = true;
            } else {
                self.tail[self.tail_len] = b;
                self.tail_len += 1;
            }
        }
    }
}

const SERIF_WORD_LEN: usize = 5;
const SANS_PREFIX_LEN: usize = 5;

/// Checks if a serif keyword starts at `bytes[pos]`.
fn verify_serif_at(bytes: &[u8], pos: usize, is_bridge: bool) -> bool {
    let rest = &bytes[pos..];
    let b0 = rest[0] | ASCII_CASE_BIT;
    if b0 == b's'
        && rest.len() >= SERIF_WORD_LEN
        && rest[..SERIF_WORD_LEN].eq_ignore_ascii_case(b"serif")
    {
        return verify_serif_token(bytes, pos, is_bridge);
    }
    if pos > 0 && is_ascii_word(bytes[pos - 1]) {
        return false;
    }
    match b0 {
        b'r' => match_two_word(rest, b"roboto", b"slab", is_bridge),
        b'b' => {
            match_word(rest, b"baskerville", is_bridge)
                || match_two_word(rest, b"book", b"antiqua", is_bridge)
        }
        b't' => match_word(rest, b"times", is_bridge),
        b'g' => match_word(rest, b"georgia", is_bridge) || match_word(rest, b"garamond", is_bridge),
        b'c' => {
            match_word(rest, b"cambria", is_bridge) || match_word(rest, b"constantia", is_bridge)
        }
        b'p' => {
            match_word(rest, b"palatino", is_bridge) || match_word(rest, b"playfair", is_bridge)
        }
        b'd' => match_word(rest, b"didot", is_bridge),
        b'm' => match_word(rest, b"merriweather", is_bridge),
        b's' => match_word(rest, b"slabo", is_bridge) || match_word(rest, b"sabon", is_bridge),
        _ => false,
    }
}

/// Exact `hasSerifOutsideSansSerif` rule: matches `serif` unless it is the tail of `sans-serif`,
/// allowing `sans-serif` immediately before or after to act as a word boundary.
fn verify_serif_token(bytes: &[u8], pos: usize, is_bridge: bool) -> bool {
    if pos >= SANS_PREFIX_LEN && bytes[pos - SANS_PREFIX_LEN..pos].eq_ignore_ascii_case(b"sans-") {
        return false;
    }
    let left_ok = if pos == 0 || !is_ascii_word(bytes[pos - 1]) {
        true
    } else {
        pos >= SANS_SERIF_LEN
            && bytes[pos - SANS_SERIF_LEN..pos].eq_ignore_ascii_case(b"sans-serif")
    };
    if !left_ok {
        return false;
    }
    let end = pos + SERIF_WORD_LEN;
    if end == bytes.len() {
        return !is_bridge;
    }
    if !is_ascii_word(bytes[end]) {
        return true;
    }
    bytes.len() >= end + SANS_SERIF_LEN
        && bytes[end..end + SANS_SERIF_LEN].eq_ignore_ascii_case(b"sans-serif")
}

#[inline]
fn match_word(rest: &[u8], word: &[u8], is_bridge: bool) -> bool {
    if rest.len() < word.len() || !rest[..word.len()].eq_ignore_ascii_case(word) {
        return false;
    }
    if rest.len() == word.len() {
        return !is_bridge;
    }
    !is_ascii_word(rest[word.len()])
}

fn match_two_word(rest: &[u8], first: &[u8], second: &[u8], is_bridge: bool) -> bool {
    if rest.len() <= first.len() || !rest[..first.len()].eq_ignore_ascii_case(first) {
        return false;
    }
    let mut i = first.len();
    while i < rest.len() {
        let step = js_ws_len(&rest[i..]);
        if step == 0 {
            break;
        }
        i += step;
    }
    if i == first.len() {
        return false;
    }
    match_word(&rest[i..], second, is_bridge)
}

/// Upper bound on buffered `<!doctype ...>` bytes so an unterminated or adversarial doctype
/// never grows wasm linear memory proportionally to the document.
const MAX_DOCTYPE_RAW_BYTES: usize = 4096;

/// Streaming leading `<!DOCTYPE ...>` parser, matching `sourceDoctypeOf` in `source-scan.ts`.
#[derive(Default)]
pub(crate) struct DoctypeScanner {
    state: DoctypeState,
    utf8_offset: usize,
    raw: String,
    raw_overflow: bool,
    body: DoctypeBodyParser,
    doctype_end: Option<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DoctypeKeyword {
    Public,
    System,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum DoctypeBodyStage {
    #[default]
    BeforeName,
    InName,
    AfterName,
    InKeyword,
    BeforeFirstQuote,
    InFirstId,
    AfterFirstId,
    InSecondId,
    AfterSecondId,
    Invalid,
}

#[derive(Default)]
struct DoctypeBodyParser {
    stage: DoctypeBodyStage,
    name: String,
    keyword_text: String,
    keyword: Option<DoctypeKeyword>,
    first_id: String,
    second_id: String,
    quote: char,
    retained: usize,
}

fn push_bounded(retained: &mut usize, target: &mut String, ch: char) -> bool {
    let len = ch.len_utf8();
    if *retained + len > MAX_DOCTYPE_RAW_BYTES {
        return false;
    }
    target.push(ch);
    *retained += len;
    true
}

impl DoctypeBodyParser {
    fn push(&mut self, ch: char) {
        if self.stage == DoctypeBodyStage::Invalid {
            return;
        }
        match self.stage {
            DoctypeBodyStage::BeforeName => {
                if is_js_whitespace(ch) {
                    return;
                }
                if push_bounded(&mut self.retained, &mut self.name, ch) {
                    self.stage = DoctypeBodyStage::InName;
                } else {
                    self.stage = DoctypeBodyStage::Invalid;
                }
            }
            DoctypeBodyStage::InName => {
                if is_js_whitespace(ch) {
                    self.stage = DoctypeBodyStage::AfterName;
                } else if !push_bounded(&mut self.retained, &mut self.name, ch) {
                    self.stage = DoctypeBodyStage::Invalid;
                }
            }
            DoctypeBodyStage::AfterName => {
                if is_js_whitespace(ch) {
                    return;
                }
                if !push_bounded(&mut self.retained, &mut self.keyword_text, ch)
                    || self.keyword_text.len() > 6
                {
                    self.stage = DoctypeBodyStage::Invalid;
                } else {
                    self.stage = DoctypeBodyStage::InKeyword;
                }
            }
            DoctypeBodyStage::InKeyword => {
                let keyword = self.keyword_from_text();
                if is_js_whitespace(ch) {
                    self.keyword = keyword;
                    self.stage = if self.keyword.is_some() {
                        DoctypeBodyStage::BeforeFirstQuote
                    } else {
                        DoctypeBodyStage::Invalid
                    };
                } else if ch == '"' || ch == '\'' {
                    self.keyword = keyword;
                    if self.keyword.is_some() {
                        self.quote = ch;
                        self.stage = DoctypeBodyStage::InFirstId;
                    } else {
                        self.stage = DoctypeBodyStage::Invalid;
                    }
                } else if !push_bounded(&mut self.retained, &mut self.keyword_text, ch)
                    || self.keyword_text.len() > 6
                {
                    self.stage = DoctypeBodyStage::Invalid;
                }
            }
            DoctypeBodyStage::BeforeFirstQuote => {
                if is_js_whitespace(ch) {
                    return;
                }
                if ch == '"' || ch == '\'' {
                    self.quote = ch;
                    self.stage = DoctypeBodyStage::InFirstId;
                } else {
                    self.stage = DoctypeBodyStage::Invalid;
                }
            }
            DoctypeBodyStage::InFirstId => {
                if ch == self.quote {
                    self.stage = DoctypeBodyStage::AfterFirstId;
                } else if !push_bounded(&mut self.retained, &mut self.first_id, ch) {
                    self.stage = DoctypeBodyStage::Invalid;
                }
            }
            DoctypeBodyStage::AfterFirstId => {
                if is_js_whitespace(ch) {
                    return;
                }
                if ch == '"' || ch == '\'' {
                    self.quote = ch;
                    self.stage = DoctypeBodyStage::InSecondId;
                } else {
                    self.stage = DoctypeBodyStage::Invalid;
                }
            }
            DoctypeBodyStage::InSecondId => {
                if ch == self.quote {
                    self.stage = DoctypeBodyStage::AfterSecondId;
                } else if !push_bounded(&mut self.retained, &mut self.second_id, ch) {
                    self.stage = DoctypeBodyStage::Invalid;
                }
            }
            DoctypeBodyStage::AfterSecondId => {
                if !is_js_whitespace(ch) {
                    self.stage = DoctypeBodyStage::Invalid;
                }
            }
            DoctypeBodyStage::Invalid => {}
        }
    }

    fn keyword_from_text(&self) -> Option<DoctypeKeyword> {
        match self.keyword_text.to_ascii_uppercase().as_str() {
            "PUBLIC" => Some(DoctypeKeyword::Public),
            "SYSTEM" => Some(DoctypeKeyword::System),
            _ => None,
        }
    }

    fn finish(self) -> Option<ParsedDoctype> {
        let name_lower = self.name.to_ascii_lowercase();
        let name_empty = self.name.is_empty();
        match self.stage {
            DoctypeBodyStage::InName | DoctypeBodyStage::AfterName
                if !name_empty && self.keyword.is_none() =>
            {
                Some(ParsedDoctype {
                    name: self.name,
                    public_id: String::new(),
                    system_id: String::new(),
                    markup: format!("<!DOCTYPE {name_lower}>"),
                })
            }
            DoctypeBodyStage::AfterFirstId => {
                let keyword = self.keyword?;
                let first = quote_id(&self.first_id);
                match keyword {
                    DoctypeKeyword::Public => Some(ParsedDoctype {
                        name: self.name,
                        public_id: self.first_id,
                        system_id: String::new(),
                        markup: format!("<!DOCTYPE {name_lower} PUBLIC {first}>"),
                    }),
                    DoctypeKeyword::System => Some(ParsedDoctype {
                        name: self.name,
                        public_id: String::new(),
                        system_id: self.first_id,
                        markup: format!("<!DOCTYPE {name_lower} SYSTEM {first}>"),
                    }),
                }
            }
            DoctypeBodyStage::AfterSecondId => {
                let keyword = self.keyword?;
                let first = quote_id(&self.first_id);
                let second = quote_id(&self.second_id);
                match keyword {
                    DoctypeKeyword::Public => Some(ParsedDoctype {
                        name: self.name,
                        public_id: self.first_id,
                        system_id: self.second_id,
                        markup: format!("<!DOCTYPE {name_lower} PUBLIC {first} {second}>"),
                    }),
                    DoctypeKeyword::System => Some(ParsedDoctype {
                        name: self.name,
                        public_id: String::new(),
                        system_id: self.first_id,
                        markup: format!("<!DOCTYPE {name_lower} SYSTEM {first}>"),
                    }),
                }
            }
            _ => None,
        }
    }
}

struct ParsedDoctype {
    name: String,
    public_id: String,
    system_id: String,
    markup: String,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum DoctypeState {
    #[default]
    Leading,
    Lt,
    LtBang,
    LtBangDash,
    Pi,
    PiQuestion,
    Comment,
    CommentDash,
    CommentDashDash,
    DoctypeKeyword(u8),
    DoctypeBody,
    Done,
}

impl DoctypeScanner {
    #[inline]
    pub(crate) fn is_done(&self) -> bool {
        self.state == DoctypeState::Done
    }

    fn push_raw(&mut self, ch: char) {
        if self.raw_overflow {
            return;
        }
        if self.raw.len() + ch.len_utf8() > MAX_DOCTYPE_RAW_BYTES {
            self.raw.clear();
            self.raw.shrink_to_fit();
            self.raw_overflow = true;
            return;
        }
        self.raw.push(ch);
    }

    pub(crate) fn push(&mut self, chunk: &str) {
        if self.state == DoctypeState::Done {
            return;
        }
        let bytes = chunk.as_bytes();
        let mut pos = 0;
        while pos < bytes.len() {
            if self.state == DoctypeState::Comment {
                match find_byte(&bytes[pos..], b'-') {
                    Some(rel) => {
                        self.utf8_offset += rel + 1;
                        pos += rel + 1;
                        self.state = DoctypeState::CommentDash;
                    }
                    None => {
                        self.utf8_offset += bytes.len() - pos;
                        return;
                    }
                }
                continue;
            }
            let Some(ch) = chunk[pos..].chars().next() else {
                return;
            };
            let len = ch.len_utf8();
            self.utf8_offset += len;
            pos += len;
            self.step(ch);
            if self.state == DoctypeState::Done {
                return;
            }
        }
    }

    fn step(&mut self, ch: char) {
        match self.state {
            DoctypeState::Leading => {
                if is_html_whitespace(ch) {
                    return;
                }
                self.state = if ch == '<' {
                    DoctypeState::Lt
                } else {
                    DoctypeState::Done
                };
            }
            DoctypeState::Lt => {
                self.state = match ch {
                    '!' => DoctypeState::LtBang,
                    '?' => DoctypeState::Pi,
                    _ => DoctypeState::Done,
                };
            }
            DoctypeState::LtBang => {
                if ch == '-' {
                    self.state = DoctypeState::LtBangDash;
                } else if ch == 'd' || ch == 'D' {
                    self.raw.clear();
                    self.raw.push_str("<!");
                    self.raw.push(ch);
                    self.state = DoctypeState::DoctypeKeyword(1);
                } else {
                    self.state = DoctypeState::Done;
                }
            }
            DoctypeState::LtBangDash => {
                self.state = if ch == '-' {
                    DoctypeState::Comment
                } else {
                    DoctypeState::Done
                };
            }
            DoctypeState::Pi => {
                if ch == '?' {
                    self.state = DoctypeState::PiQuestion;
                }
            }
            DoctypeState::PiQuestion => {
                self.state = match ch {
                    '>' => DoctypeState::Leading,
                    '?' => DoctypeState::PiQuestion,
                    _ => DoctypeState::Pi,
                };
            }
            DoctypeState::Comment => {
                if ch == '-' {
                    self.state = DoctypeState::CommentDash;
                }
            }
            DoctypeState::CommentDash => {
                self.state = if ch == '-' {
                    DoctypeState::CommentDashDash
                } else {
                    DoctypeState::Comment
                };
            }
            DoctypeState::CommentDashDash => {
                self.state = match ch {
                    '>' => DoctypeState::Leading,
                    '-' => DoctypeState::CommentDashDash,
                    _ => DoctypeState::Comment,
                };
            }
            DoctypeState::DoctypeKeyword(idx) => self.step_keyword(idx, ch),
            DoctypeState::DoctypeBody => {
                self.push_raw(ch);
                if ch == '>' {
                    self.doctype_end = Some(self.utf8_offset);
                    self.state = DoctypeState::Done;
                    return;
                }
                self.body.push(ch);
            }
            DoctypeState::Done => {}
        }
    }

    fn step_keyword(&mut self, idx: u8, ch: char) {
        const KEYWORD: &[u8] = b"doctype";
        let i = idx as usize;
        if i < KEYWORD.len() {
            if ch.is_ascii() && (ch as u8 | 0x20) == KEYWORD[i] {
                self.raw.push(ch);
                self.state = DoctypeState::DoctypeKeyword(idx + 1);
            } else {
                self.state = DoctypeState::Done;
            }
            return;
        }
        // Require a word boundary after `<!doctype` (`<!doctypes>` does not match).
        if ch.is_ascii() && is_ascii_word(ch as u8) {
            self.state = DoctypeState::Done;
            return;
        }
        self.push_raw(ch);
        if ch == '>' {
            self.doctype_end = Some(self.utf8_offset);
            self.state = DoctypeState::Done;
        } else {
            self.body.push(ch);
            self.state = DoctypeState::DoctypeBody;
        }
    }

    pub(crate) fn finish(self) -> Option<SourceDoctype> {
        let utf8_end = self.doctype_end?;
        let parsed = match self.body.finish() {
            Some(parsed) => parsed,
            None if !self.raw_overflow => normalize_doctype(&self.raw),
            None => return None,
        };
        Some(SourceDoctype {
            markup: parsed.markup,
            utf8_end,
            name: parsed.name,
            public_id: parsed.public_id,
            system_id: parsed.system_id,
        })
    }
}

/// Normalises `<!doctype ...>` to `<!DOCTYPE name [PUBLIC/SYSTEM "..."]>`, keeping original case
/// in the parsed fields.
fn normalize_doctype(raw: &str) -> ParsedDoctype {
    let inner = trim_js_whitespace(
        raw.get("<!doctype".len()..raw.len().saturating_sub(1))
            .unwrap_or(""),
    );
    let raw_result = |name: String, public_id: String, system_id: String| ParsedDoctype {
        name,
        public_id,
        system_id,
        markup: raw.to_string(),
    };
    let Some((name, rest)) = split_first_token(inner) else {
        return raw_result(String::new(), String::new(), String::new());
    };
    let name_owned = name.to_string();
    let name_lower = name.to_ascii_lowercase();
    let rest = trim_start_js_whitespace(rest);
    if rest.is_empty() {
        return ParsedDoctype {
            name: name_owned,
            public_id: String::new(),
            system_id: String::new(),
            markup: format!("<!DOCTYPE {name_lower}>"),
        };
    }
    let (kw_upper, after_kw) = match keyword_prefix(rest) {
        Some((kw, after)) => (kw, after),
        None => {
            let Some((kw, after)) = split_first_token(rest) else {
                return raw_result(name_owned, String::new(), String::new());
            };
            let upper = kw.to_ascii_uppercase();
            if upper != "PUBLIC" && upper != "SYSTEM" {
                return raw_result(name_owned, String::new(), String::new());
            }
            (
                if upper == "PUBLIC" {
                    "PUBLIC"
                } else {
                    "SYSTEM"
                },
                after,
            )
        }
    };
    let Some((first_id, after_first)) = take_quoted(trim_start_js_whitespace(after_kw)) else {
        return raw_result(name_owned, String::new(), String::new());
    };
    let (public_id, system_id) = if kw_upper == "PUBLIC" {
        (first_id.to_string(), String::new())
    } else {
        (String::new(), first_id.to_string())
    };
    let after_first = trim_start_js_whitespace(after_first);
    if after_first.is_empty() {
        return ParsedDoctype {
            name: name_owned,
            public_id,
            system_id,
            markup: format!("<!DOCTYPE {name_lower} {kw_upper} {}>", quote_id(first_id)),
        };
    }
    if let Some((second_id, tail)) = take_quoted(after_first) {
        let tail_empty = trim_js_whitespace(tail).is_empty();
        let (public_id, system_id, markup) = if kw_upper == "PUBLIC" {
            let markup = if tail_empty {
                format!(
                    "<!DOCTYPE {name_lower} PUBLIC {} {}>",
                    quote_id(first_id),
                    quote_id(second_id)
                )
            } else {
                raw.to_string()
            };
            (first_id.to_string(), second_id.to_string(), markup)
        } else {
            let markup = if tail_empty {
                format!("<!DOCTYPE {name_lower} SYSTEM {}>", quote_id(first_id))
            } else {
                raw.to_string()
            };
            (String::new(), first_id.to_string(), markup)
        };
        return ParsedDoctype {
            name: name_owned,
            public_id,
            system_id,
            markup,
        };
    }
    raw_result(name_owned, public_id, system_id)
}

/// Splits a leading `PUBLIC`/`SYSTEM` keyword that abuts its quote or whitespace.
fn keyword_prefix(rest: &str) -> Option<(&'static str, &str)> {
    let head = rest.get(..6)?;
    let keyword = if head.eq_ignore_ascii_case("PUBLIC") {
        "PUBLIC"
    } else if head.eq_ignore_ascii_case("SYSTEM") {
        "SYSTEM"
    } else {
        return None;
    };
    let after = &rest[6..];
    let next = after.chars().next()?;
    (is_js_whitespace(next) || next == '"' || next == '\'').then_some((keyword, after))
}

fn split_first_token(s: &str) -> Option<(&str, &str)> {
    if s.is_empty() {
        return None;
    }
    let end = s
        .find(|c: char| is_js_whitespace(c) || c == '>')
        .unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    Some((&s[..end], &s[end..]))
}

fn take_quoted(s: &str) -> Option<(&str, &str)> {
    let mut chars = s.chars();
    let q = chars.next()?;
    if q != '"' && q != '\'' {
        return None;
    }
    let rest = &s[1..];
    let end = rest.find(q)?;
    Some((&rest[..end], &rest[end + 1..]))
}

fn quote_id(value: &str) -> String {
    if value.contains('"') {
        format!("'{value}'")
    } else {
        format!("\"{value}\"")
    }
}

const PLAIN_NAMED_REFS: &[&[u8]] = &[
    b"amp", b"lt", b"gt", b"quot", b"apos", b"nbsp", b"shy", b"copy", b"reg", b"trade", b"deg",
    b"times", b"divide", b"middot", b"bull", b"hellip", b"mdash", b"ndash", b"lsquo", b"rsquo",
    b"ldquo", b"rdquo", b"sbquo", b"sdquo", b"laquo", b"raquo", b"euro", b"pound", b"yen", b"cent",
    b"curren", b"sect", b"para", b"plusmn", b"micro", b"iexcl", b"iquest", b"ordf", b"ordm",
    b"sup1", b"sup2", b"sup3", b"frac12", b"frac14", b"frac34", b"ensp", b"emsp", b"thinsp",
    b"hairsp", b"zwj", b"zwnj", b"lrm", b"rlm", b"AElig", b"Aelig", b"OElig", b"Oelig", b"szlig",
    b"ETH", b"eth", b"THORN", b"thorn",
];

fn is_plain_named_ref(name: &[u8]) -> bool {
    if PLAIN_NAMED_REFS.contains(&name) {
        return true;
    }
    if name == b"xcirc" {
        return false;
    }
    let Some((&first, suffix)) = name.split_first() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && matches!(
            suffix,
            b"acute" | b"grave" | b"circ" | b"uml" | b"tilde" | b"ring" | b"cedil" | b"slash"
        )
}

/// Per-document state accumulated inside [`super::scan::ScanState`] during `DocScanner` runs.
#[derive(Default)]
pub(crate) struct SourceScanState {
    flags: u32,
    cjk_tc: bool,
    pub(crate) list_markers: bool,
    pub(crate) mono: bool,
    outline: bool,
    outline_non_latin: bool,
    event_handler_attributes: bool,
    named_refs: bool,
    svg_depth: usize,
    svg_has_text: bool,
    svg_non_latin: bool,
    style_mono: StyleMonoScanner,
}

impl SourceScanState {
    /// Canvas and `srcdoc` iframes need full font coverage.
    #[inline]
    pub(crate) fn on_full_outline(&mut self) {
        self.outline = true;
        self.outline_non_latin = true;
    }

    #[inline]
    pub(crate) fn on_list_marker(&mut self) {
        self.list_markers = true;
    }

    #[inline]
    pub(crate) fn on_svg_start(&mut self) {
        if self.svg_depth == 0 {
            self.svg_has_text = false;
            self.svg_non_latin = false;
        }
        self.svg_depth += 1;
    }

    #[inline]
    pub(crate) fn on_svg_text(&mut self) {
        self.svg_has_text = true;
    }

    #[inline]
    pub(crate) fn on_svg_end(&mut self) {
        if self.svg_depth == 0 {
            return;
        }
        self.svg_depth -= 1;
        if self.svg_depth == 0 && self.svg_has_text {
            self.outline = true;
            if self.svg_non_latin {
                self.outline_non_latin = true;
            }
        }
    }

    #[inline]
    pub(crate) fn reset_style_mono(&mut self) {
        self.style_mono.reset();
    }

    /// Scans decoded text from `Token::CharacterTokens`.
    #[inline]
    pub(crate) fn scan_text(&mut self, bytes: &[u8], in_style: bool) {
        self.scan_text_with_ascii(bytes, in_style, false);
    }

    #[inline]
    pub(crate) fn scan_text_with_ascii(&mut self, bytes: &[u8], in_style: bool, known_ascii: bool) {
        if in_style && !self.mono && self.style_mono.push(bytes) {
            self.mono = true;
        }
        if known_ascii {
            return;
        }
        let check_svg = self.svg_depth > 0 && !self.outline_non_latin && !self.svg_non_latin;
        if self.flags != ALL_CODEPOINT_FLAGS || check_svg {
            scan_utf8_codepoints(bytes, &mut self.flags, check_svg, &mut self.svg_non_latin);
        }
    }

    /// Scans numeric character references (`&#...;`) inside complete raw `<script>` bodies.
    #[inline]
    pub(crate) fn scan_script_numeric_refs(&mut self, body: &[u8]) {
        if self.flags != ALL_CODEPOINT_FLAGS && find_byte(body, b'&').is_some() {
            let mut ignored = false;
            scan_numeric_refs(body, &mut self.flags, false, &mut ignored);
        }
    }

    /// Scans complete inline `<script>` bodies for mono font hints.
    #[inline]
    pub(crate) fn scan_script_mono(&mut self, body: &[u8]) {
        if !self.mono && has_mono_face(body) {
            self.mono = true;
        }
    }

    /// Scans complete raw `<script>` bodies for named references outside the plain face set.
    pub(crate) fn scan_script_named_refs(&mut self, body: &[u8]) {
        if self.named_refs || find_byte(body, b'&').is_none() {
            return;
        }
        let mut i = 0;
        while i < body.len() {
            let Some(rel) = body[i..].iter().position(|&b| b == b'&') else {
                break;
            };
            i += rel + 1;
            let start = i;
            let Some(&first) = body.get(start) else {
                break;
            };
            if !first.is_ascii_alphabetic() {
                continue;
            }
            i = start + 1;
            while i < body.len() && body[i].is_ascii_alphanumeric() && i - start < 32 {
                i += 1;
            }
            if i < body.len() && body[i] == b';' && i - start >= 2 {
                if !is_plain_named_ref(&body[start..i]) {
                    self.named_refs = true;
                    return;
                }
                i += 1;
            }
        }
    }

    #[inline]
    pub(crate) fn needs_codepoint_scan(&self) -> bool {
        self.flags != ALL_CODEPOINT_FLAGS
    }

    #[inline]
    pub(crate) fn scan_attr_codepoints(&mut self, val: &[u8]) {
        if self.flags != ALL_CODEPOINT_FLAGS && !val.is_empty() {
            let mut ignored = false;
            scan_utf8_codepoints(val, &mut self.flags, false, &mut ignored);
        }
    }

    /// Scans a start-tag attribute's ASCII name for event handlers, language hints, and mono
    /// class/style tokens (without scanning `val` for Unicode codepoints).
    #[inline(always)]
    pub(crate) fn scan_attr_metadata(&mut self, name: &[u8], val: &[u8]) {
        let Some(&first) = name.first() else {
            return;
        };
        let b0 = first | ASCII_CASE_BIT;
        let maybe_match = match b0 {
            b'o' => !self.event_handler_attributes,
            b'l' | b'x' => (self.flags & FLAG_CJK_JP) == 0 || !self.cjk_tc,
            b'c' | b's' => !self.mono,
            _ => false,
        };
        if maybe_match {
            self.scan_attr_metadata_slow(b0, name, val);
        }
    }

    #[cold]
    #[inline(never)]
    fn scan_attr_metadata_slow(&mut self, b0: u8, name: &[u8], val: &[u8]) {
        match b0 {
            b'o' if is_event_handler_attr(name) => {
                self.event_handler_attributes = true;
            }
            b'l' if name.eq_ignore_ascii_case(b"lang") => {
                self.check_lang_bytes(val);
            }
            b'x' if name.eq_ignore_ascii_case(b"xml:lang") => {
                self.check_lang_bytes(val);
            }
            b'c' if name.eq_ignore_ascii_case(b"class") && has_mono_face(val) => {
                self.mono = true;
            }
            b's' if name.eq_ignore_ascii_case(b"style") && has_mono_face(val) => {
                self.mono = true;
            }
            _ => {}
        }
    }

    /// Scans a start-tag attribute's ASCII name and decoded UTF-8 value. Callers scanning many
    /// attributes hoist `scan_cp`.
    #[inline]
    pub(crate) fn scan_attr_bytes(&mut self, name: &[u8], val: &[u8], scan_cp: bool) {
        if scan_cp {
            self.scan_attr_codepoints(val);
        }
        self.scan_attr_metadata(name, val);
    }

    #[inline]
    fn check_lang_bytes(&mut self, val: &[u8]) {
        if let Ok(s) = std::str::from_utf8(val) {
            if (self.flags & FLAG_CJK_JP) == 0 && matches_ja_lang(s) {
                self.flags |= FLAG_CJK_JP;
            }
            if !self.cjk_tc && matches_tc_lang(s) {
                self.cjk_tc = true;
            }
        }
    }

    pub(crate) fn finish(mut self, serif: bool, doctype: Option<SourceDoctype>) -> SourceScan {
        while self.svg_depth > 0 {
            self.on_svg_end();
        }
        let symbols = (self.flags & FLAG_SYMBOLS) != 0 || self.list_markers;
        let symbols2 = symbols && ((self.flags & FLAG_SYMBOLS2) != 0 || self.list_markers);
        let math = symbols && (self.flags & FLAG_MATH) != 0;
        let mut cjk_regions = Vec::new();
        if (self.flags & FLAG_CJK_JP) != 0 {
            cjk_regions.push("JP");
        }
        if self.cjk_tc {
            cjk_regions.push("TC");
        }
        let mut scripts = Vec::new();
        for (idx, &tag) in SCRIPT_TAGS.iter().enumerate() {
            if (self.flags & (1u32 << idx)) != 0 {
                scripts.push(tag);
            }
        }
        SourceScan {
            fonts: SourceFontScan {
                outline: self.outline,
                outline_non_latin: self.outline_non_latin,
                symbols,
                symbols2,
                math,
                emoji: (self.flags & FLAG_EMOJI) != 0,
                cjk: (self.flags & FLAG_CJK) != 0,
                cjk_regions,
                mono: self.mono,
                serif,
                scripts,
                named_refs: self.named_refs,
            },
            event_handler_attributes: self.event_handler_attributes,
            doctype,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    fn scan_source(html: &str) -> Value {
        let mut scanner = crate::dom::scan::DocScanner::new();
        scanner.push(html.as_bytes());
        let scan: Value = serde_json::from_str(&scanner.finish()).expect("scan JSON parses");
        scan["source"].clone()
    }

    #[test]
    fn long_doctype_keeps_original_case_fields() {
        let html = format!("<!DOCTYPE HTML{}>", " ".repeat(4097));
        let source = scan_source(&html);
        let doctype = &source["doctype"];
        assert_eq!(doctype["markup"], "<!DOCTYPE html>");
        assert_eq!(doctype["name"], "HTML");
        assert_eq!(doctype["publicId"], "");
        assert_eq!(doctype["systemId"], "");
        assert_eq!(doctype["utf8End"], html.len());

        let public = format!("<!DOCTYPE HTML PUBLIC \"Pub\" \"Sys\"{}>", " ".repeat(4097));
        let source = scan_source(&public);
        let doctype = &source["doctype"];
        assert_eq!(doctype["markup"], r#"<!DOCTYPE html PUBLIC "Pub" "Sys">"#);
        assert_eq!(doctype["name"], "HTML");
        assert_eq!(doctype["publicId"], "Pub");
        assert_eq!(doctype["systemId"], "Sys");
        assert_eq!(doctype["utf8End"], public.len());
    }

    #[test]
    fn doctype_whitespace_matches_js_semantics() {
        let source = scan_source("\u{0085}<!doctype html>");
        assert!(source["doctype"].is_null(), "{source}");

        let source = scan_source("<!doctype html\u{0085}PUBLIC \"x\">");
        let doctype = &source["doctype"];
        assert_eq!(doctype["markup"], "<!doctype html\u{0085}PUBLIC \"x\">");
        assert_eq!(doctype["name"], "html\u{0085}PUBLIC");
        assert_eq!(doctype["publicId"], "");
        assert_eq!(doctype["systemId"], "");
    }

    #[test]
    fn doctype_leading_uses_html_ascii_whitespace() {
        let nbsp = scan_source("\u{00A0}<!doctype html>");
        assert!(nbsp["doctype"].is_null(), "{nbsp}");

        let whitespace = " \t\n\u{000C}\r<!doctype html>";
        let source = scan_source(whitespace);
        let doctype = &source["doctype"];
        assert_eq!(doctype["markup"], "<!DOCTYPE html>");
        assert_eq!(doctype["name"], "html");
        assert_eq!(doctype["utf8End"], whitespace.len());
    }

    #[test]
    fn doctype_keyword_quote_without_whitespace() {
        let public = r#"<!DOCTYPE html PUBLIC"example" "example.dtd">"#;
        let source = scan_source(public);
        let doctype = &source["doctype"];
        assert_eq!(
            doctype["markup"],
            r#"<!DOCTYPE html PUBLIC "example" "example.dtd">"#
        );
        assert_eq!(doctype["name"], "html");
        assert_eq!(doctype["publicId"], "example");
        assert_eq!(doctype["systemId"], "example.dtd");
        assert_eq!(doctype["utf8End"], public.len());

        let system = "<!DOCTYPE html SYSTEM'example.dtd'>";
        let source = scan_source(system);
        let doctype = &source["doctype"];
        assert_eq!(doctype["markup"], r#"<!DOCTYPE html SYSTEM "example.dtd">"#);
        assert_eq!(doctype["name"], "html");
        assert_eq!(doctype["publicId"], "");
        assert_eq!(doctype["systemId"], "example.dtd");
        assert_eq!(doctype["utf8End"], system.len());

        let public_fallback = r#"<!DOCTYPE html PUBLIC"example" "example.dtd" junk>"#;
        let source = scan_source(public_fallback);
        let doctype = &source["doctype"];
        assert_eq!(doctype["markup"], public_fallback);
        assert_eq!(doctype["publicId"], "example");
        assert_eq!(doctype["systemId"], "example.dtd");

        let system_fallback = "<!DOCTYPE html SYSTEM'example.dtd' junk>";
        let source = scan_source(system_fallback);
        let doctype = &source["doctype"];
        assert_eq!(doctype["markup"], system_fallback);
        assert_eq!(doctype["publicId"], "");
        assert_eq!(doctype["systemId"], "example.dtd");

        let long = format!(
            "<!DOCTYPE html PUBLIC\"example\" \"example.dtd\"{}>",
            " ".repeat(4097)
        );
        let source = scan_source(&long);
        let doctype = &source["doctype"];
        assert_eq!(
            doctype["markup"],
            r#"<!DOCTYPE html PUBLIC "example" "example.dtd">"#
        );
        assert_eq!(doctype["publicId"], "example");
        assert_eq!(doctype["systemId"], "example.dtd");
        assert_eq!(doctype["utf8End"], long.len());
    }

    #[test]
    fn doctype_after_processing_instruction_is_found() {
        let source = scan_source(r#"<?xml version="1.0"?><!DOCTYPE html>"#);
        let doctype = &source["doctype"];
        assert_eq!(doctype["markup"], "<!DOCTYPE html>");
        assert_eq!(doctype["name"], "html");
        assert_eq!(doctype["publicId"], "");
        assert_eq!(doctype["systemId"], "");
        assert_eq!(doctype["utf8End"], 36);

        let xhtml = scan_source(
            r#"<?xml version="1.0"?><!DOCTYPE HTML PUBLIC "-//W3C//DTD XHTML 1.0 Strict//EN" "x.dtd">"#,
        );
        let doctype = &xhtml["doctype"];
        assert_eq!(doctype["name"], "HTML");
        assert_eq!(doctype["publicId"], "-//W3C//DTD XHTML 1.0 Strict//EN");
        assert_eq!(doctype["systemId"], "x.dtd");

        let unterminated = scan_source(r#"<?xml version="1.0"<!DOCTYPE html>"#);
        assert!(unterminated["doctype"].is_null(), "{unterminated}");
    }
}
