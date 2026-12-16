// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Replays recorded paint scenes after resolving their image and font resources.
//! Each rasterizer instance owns its resource cache and retained-frame state.

use std::borrow::Cow;
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Cursor;
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
use std::panic::{self, RefUnwindSafe};
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
use std::sync::Arc;

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
use anyrender::{
    AntiAliasing, BoxShadowKind, Glyph as AnyGlyph, GlyphPixelSnap, ImageRenderer as _, MaskMode,
    NonUniformRoundedRect, NonUniformRoundedRectRadii, PaintScene,
};
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
use kurbo::{Affine, BezPath, Point, Shape, Vec2};
use peniko::{Blob, Color, FontData, ImageAlphaType, ImageData};
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
use peniko::{BlendMode, Fill, ImageBrush, ImageSampler};
#[cfg(feature = "scene-rasterizer-wasm")]
use wasm_bindgen::prelude::*;

use crate::paint::scene_decode::{self, DecodedResources, ResourceKind};
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
use crate::paint::scene_decode::{
    DecodedBoxShadow, DecodedBoxShadowKind, DecodedCap, DecodedFillRule, DecodedJoin,
    DecodedMaskMode, DecodedPaint, DecodedPathEl, DecodedTransform, SceneVisitor,
};
use crate::paint::scene_record::{
    font_data_key, FONT_DATA_REF_ASSET, FONT_DATA_REF_BLOB, IMAGE_REF_HINT_BYTES,
    RBI_RESOURCE_KIND_FONT_DATA, RBI_RESOURCE_KIND_IMAGE,
};
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
use crate::paint::scene_record::{fx_hash_u64, MAX_PATTERN_DEPTH};
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
use crate::paint::screenshot::{
    encode_jpeg, encode_jpeg_retained, encode_jpeg_rgba, encode_png, encode_webp, ImageFormat,
    JpegRowCache,
};

pub(crate) const RESOURCE_COUNT_BYTES: usize = 4;
const RESOURCE_BATCH_ENTRY_HEADER_BYTES: usize = 13;
const IMAGE_RESOURCE_HEADER_BYTES: usize = 9;
const FONT_DATA_REF_HEADER_BYTES: usize = 5;
pub(crate) const MISSING_RESOURCE_ENTRY_BYTES: usize = 9;
pub(crate) const PDF_ENVELOPE_U32_BYTES: usize = 4;
const MAX_BROKEN_RESOURCE_KEYS: usize = 1024;
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const MAX_CACHED_PATTERNS: usize = 64;
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const MAX_CACHED_PATTERN_BYTES: usize = 8 * 1024 * 1024;
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const MAX_PATTERN_RASTER_BYTES: u64 = 16 * 1024 * 1024;
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PatternCacheKey {
    tile_bits: [u32; 4],
    ops_hash: u64,
    ops_len: usize,
    resource_generation: u64,
    resource_fingerprint: u64,
    pattern_depth: u8,
}

#[derive(Default)]
pub(crate) struct ResourceStore {
    fonts: HashMap<u64, FontData>,
    images: HashMap<u64, ImageData>,
    solid_images: HashMap<u64, Color>,
    font_order: Vec<u64>,
    image_order: Vec<u64>,
    font_bytes_total: usize,
    image_bytes_total: usize,
    #[cfg_attr(
        not(any(feature = "scene-rasterizer-wasm", feature = "native-host", test)),
        allow(
            dead_code,
            reason = "only the cached renderer keys its pattern cache on it"
        )
    )]
    resource_generation: u64,
    // Trusted engine static font assets keyed by asset path; survives reset_resources().
    // Bounded by FONT_ASSET_HASHES static paths, so no eviction budget is needed.
    asset_fonts: HashMap<String, Blob<u8>>,
    pending_assets: HashMap<u64, String>,
    pending_images: HashMap<u64, (u32, u32, (u32, u32))>,
    broken_images: std::collections::HashSet<u64>,
    broken_fonts: std::collections::HashSet<u64>,
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    patterns: RefCell<HashMap<PatternCacheKey, PatternCacheValue>>,
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    pattern_order: RefCell<std::collections::VecDeque<PatternCacheKey>>,
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    pattern_cache_bytes: std::cell::Cell<usize>,
}

const FONT_BYTES_BUDGET: usize = 48 * 1024 * 1024;
const IMAGE_BYTES_BUDGET: usize = 48 * 1024 * 1024;

impl ResourceStore {
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    fn insert_asset_font(&mut self, path: &str, blob: Blob<u8>) {
        self.asset_fonts.insert(path.to_string(), blob);
    }
    fn bump_generation(&mut self) {
        self.resource_generation = self.resource_generation.wrapping_add(1);
    }
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    fn cached_pattern(
        &self,
        key: PatternCacheKey,
        ops: &Arc<[u8]>,
    ) -> Option<(anyrender::Pattern, usize)> {
        let mut cache = self.patterns.borrow_mut();
        let (cached_ops, cached_pat, _, retained) = cache.get_mut(&key)?;
        let same_ptr = Arc::ptr_eq(cached_ops, ops);
        if !same_ptr && cached_ops.as_ref() != ops.as_ref() {
            return None;
        }
        if !same_ptr {
            *cached_ops = Arc::clone(ops);
        }
        Some((cached_pat.clone(), *retained))
    }
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    fn cache_pattern(
        &self,
        key: PatternCacheKey,
        ops: &Arc<[u8]>,
        pattern: anyrender::Pattern,
        retained_bytes: usize,
    ) {
        let cost = ops.len().saturating_mul(8).saturating_add(retained_bytes);
        if cost > MAX_CACHED_PATTERN_BYTES {
            return;
        }
        let mut cache = self.patterns.borrow_mut();
        let mut order = self.pattern_order.borrow_mut();
        let mut bytes = self.pattern_cache_bytes.get();
        if let Some((_, _, old_cost, _)) = cache.remove(&key) {
            bytes = bytes.saturating_sub(old_cost);
            order.retain(|k| *k != key);
        }
        while cache.len() >= MAX_CACHED_PATTERNS
            || bytes.saturating_add(cost) > MAX_CACHED_PATTERN_BYTES
        {
            let Some(oldest) = order.pop_front() else {
                break;
            };
            if let Some((_, _, old_cost, _)) = cache.remove(&oldest) {
                bytes = bytes.saturating_sub(old_cost);
            }
        }
        cache.insert(key, (Arc::clone(ops), pattern, cost, retained_bytes));
        order.push_back(key);
        self.pattern_cache_bytes.set(bytes.saturating_add(cost));
    }
    fn insert_font(&mut self, key: u64, font: FontData) {
        let len = font.data.data().len();
        if let Some(old) = self.fonts.insert(key, font) {
            self.font_bytes_total = self.font_bytes_total.saturating_sub(old.data.data().len());
            self.font_order.retain(|k| *k != key);
        }
        self.font_bytes_total += len;
        self.font_order.push(key);
        self.bump_generation();
        self.evict_fonts_over(FONT_BYTES_BUDGET);
    }

    fn evict_fonts_over(&mut self, budget: usize) {
        while self.font_bytes_total > budget && self.font_order.len() > 1 {
            let evict = self.font_order.remove(0);
            if let Some(old) = self.fonts.remove(&evict) {
                self.font_bytes_total = self.font_bytes_total.saturating_sub(old.data.data().len());
                self.bump_generation();
            }
        }
    }

    pub(crate) fn images_iter(&self) -> impl Iterator<Item = (&u64, &ImageData)> {
        self.images.iter()
    }

    pub(crate) fn pending_image_keys(&self) -> Vec<u64> {
        self.pending_images.keys().copied().collect()
    }

    fn mark_broken_image(&mut self, key: u64) -> bool {
        let mut changed = false;
        if self.broken_images.len() >= MAX_BROKEN_RESOURCE_KEYS {
            self.broken_images.clear();
            changed = true;
        }
        let newly = self.broken_images.insert(key);
        if newly {
            changed = true;
        }
        if changed {
            self.bump_generation();
        }
        newly
    }

    fn mark_broken_font(&mut self, key: u64) -> bool {
        let mut changed = false;
        if self.broken_fonts.len() >= MAX_BROKEN_RESOURCE_KEYS {
            self.broken_fonts.clear();
            changed = true;
        }
        let newly = self.broken_fonts.insert(key);
        if newly {
            changed = true;
        }
        if changed {
            self.bump_generation();
        }
        newly
    }

    pub(crate) fn abandon_image_key(&mut self, key: u64) -> bool {
        let removed = self.pending_images.remove(&key).is_some();
        self.mark_broken_image(key);
        removed
    }

    fn insert_image(&mut self, key: u64, img: ImageData) {
        let len = img.data.data().len();
        match opaque_solid_color(&img) {
            Some(color) => self.solid_images.insert(key, color),
            None => self.solid_images.remove(&key),
        };
        if let Some(old) = self.images.insert(key, img) {
            self.image_bytes_total = self.image_bytes_total.saturating_sub(old.data.data().len());
            self.image_order.retain(|k| *k != key);
        }
        self.image_bytes_total += len;
        self.image_order.push(key);
        self.bump_generation();
        self.evict_images_over(IMAGE_BYTES_BUDGET);
    }

    fn evict_images_over(&mut self, budget: usize) {
        while self.image_bytes_total > budget && self.image_order.len() > 1 {
            let evict = self.image_order.remove(0);
            // A cached key is broken only after a failed upgrade; let a later engine ref retry it.
            self.broken_images.remove(&evict);
            self.solid_images.remove(&evict);
            if let Some(old) = self.images.remove(&evict) {
                self.image_bytes_total =
                    self.image_bytes_total.saturating_sub(old.data.data().len());
                self.bump_generation();
            }
        }
    }

    pub(crate) fn put_batch(&mut self, batch: &[u8]) -> u32 {
        let mut stored = 0u32;
        let mut i = 0usize;
        if batch.len() < RESOURCE_COUNT_BYTES {
            return 0;
        }
        let count = u32_le(&batch[0..RESOURCE_COUNT_BYTES]);
        i += RESOURCE_COUNT_BYTES;
        for _ in 0..count {
            if i + RESOURCE_BATCH_ENTRY_HEADER_BYTES > batch.len() {
                break;
            }
            let kind = batch[i];
            let hash = u64_le(&batch[i + 1..i + 9]);
            let len = u32_le(&batch[i + 9..i + RESOURCE_BATCH_ENTRY_HEADER_BYTES]) as usize;
            i += RESOURCE_BATCH_ENTRY_HEADER_BYTES;
            if i + len > batch.len() {
                break;
            }
            let payload = &batch[i..i + len];
            i += len;
            if kind == RBI_RESOURCE_KIND_IMAGE {
                if payload.len() < IMAGE_RESOURCE_HEADER_BYTES {
                    continue;
                }
                let w = u32_le(&payload[0..4]);
                let h = u32_le(&payload[4..8]);
                let format = payload[8];
                let (hint, body) = if matches!(
                    format,
                    2 | crate::paint::scene_record::IMAGE_FORMAT_ENGINE_REF
                ) && payload.len()
                    >= IMAGE_RESOURCE_HEADER_BYTES + IMAGE_REF_HINT_BYTES
                {
                    (
                        (u32_le(&payload[9..13]), u32_le(&payload[13..17])),
                        &payload[IMAGE_RESOURCE_HEADER_BYTES + IMAGE_REF_HINT_BYTES..],
                    )
                } else {
                    ((0, 0), &payload[IMAGE_RESOURCE_HEADER_BYTES..])
                };
                if format == crate::paint::scene_record::IMAGE_FORMAT_ENGINE_REF {
                    // Re-pend a cached decode that this hint outgrows; the cached copy keeps
                    // painting until put_image_bytes replaces it.
                    if !self.broken_images.contains(&hash)
                        && self
                            .images
                            .get(&hash)
                            .is_none_or(|img| !decode_covers(img, w, h, hint))
                    {
                        self.pending_images.insert(hash, (w, h, hint));
                    }
                    continue;
                }
                if let Some(img) = decode_image_payload(w, h, format, hint, body.into()) {
                    self.insert_image(hash, img);
                    self.broken_images.remove(&hash);
                    self.pending_images.remove(&hash);
                    stored += 1;
                } else {
                    if self.mark_broken_image(hash) {
                        let magic: Vec<u8> = body.iter().take(8).copied().collect();
                        crate::console_warn_str(&format!(
                            "[ks-replay] image decode failed (marked broken): hash={hash} w={w} h={h} format={format} len={} magic={magic:02x?}",
                            body.len()
                        ));
                    }
                }
            } else if kind == RBI_RESOURCE_KIND_FONT_DATA {
                if payload.len() < FONT_DATA_REF_HEADER_BYTES {
                    continue;
                }
                let ref_type = payload[0];
                let idx = u32_le(&payload[1..FONT_DATA_REF_HEADER_BYTES]);
                let body = &payload[FONT_DATA_REF_HEADER_BYTES..];
                stored += self.put_font_entry(hash, ref_type, idx, body);
            }
        }
        stored
    }

    fn put_font_entry(&mut self, hash: u64, ref_type: u8, idx: u32, body: &[u8]) -> u32 {
        match ref_type {
            FONT_DATA_REF_BLOB => {
                let processed = normalize_font_container(body);
                if is_shapeable_face(&processed, idx) {
                    self.insert_font(hash, FontData::new(Blob::from(processed), idx));
                    self.pending_assets.remove(&hash);
                    self.broken_fonts.remove(&hash);
                    1
                } else {
                    if self.mark_broken_font(hash) {
                        let magic: Vec<u8> = processed.iter().take(4).copied().collect();
                        crate::console_warn_str(&format!(
                            "[ks-replay] font blob is not a parseable face (marked broken): hash={hash} len={} magic={magic:02x?}",
                            processed.len()
                        ));
                    }
                    self.pending_assets.remove(&hash);
                    0
                }
            }
            FONT_DATA_REF_ASSET if !self.fonts.contains_key(&hash) => {
                if let Ok(name) = std::str::from_utf8(body) {
                    if let Some(blob) = self.asset_fonts.get(name).cloned() {
                        if is_shapeable_face(blob.data(), idx) {
                            self.insert_font(hash, FontData::new(blob, idx));
                            self.pending_assets.remove(&hash);
                            self.broken_fonts.remove(&hash);
                            return 1;
                        }
                    }
                    self.pending_assets.insert(hash, name.to_string());
                }
                0
            }
            _ => 0,
        }
    }

    pub(crate) fn put_image_bytes(&mut self, key: u64, bytes: &[u8]) -> u32 {
        let Some((w, h, hint)) = self.pending_images.remove(&key) else {
            return 0;
        };
        match decode_image_payload(w, h, 2, hint, bytes.into()) {
            Some(img) => {
                self.insert_image(key, img);
                self.broken_images.remove(&key);
                1
            }
            None => {
                if self.mark_broken_image(key) {
                    crate::console_warn_str(&format!(
                        "[ks-replay] engine image decode failed (marked broken): key={key} w={w} h={h} len={}",
                        bytes.len()
                    ));
                }
                0
            }
        }
    }

    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    fn put_font_asset(&mut self, path: &str, bytes: &[u8]) -> u32 {
        let processed = normalize_font_container(bytes);
        let keys: Vec<u64> = self
            .pending_assets
            .iter()
            .filter(|(_, p)| p.as_str() == path)
            .map(|(k, _)| *k)
            .collect();
        if !is_shapeable_face(&processed, 0) {
            for key in &keys {
                self.mark_broken_font(*key);
                self.pending_assets.remove(key);
            }
            if processed.is_empty() {
                crate::console_warn_str(&format!(
                    "[ks-replay] font asset delivered no bytes (marked broken): path={path}"
                ));
                return 0;
            }
            let magic: Vec<u8> = processed.iter().take(4).copied().collect();
            crate::console_warn_str(&format!(
                "[ks-replay] font asset is not a parseable face (marked broken): path={path} len={} magic={magic:02x?}",
                processed.len()
            ));
            return 0;
        }
        let content_key = font_data_key(fx_hash_u64(&processed), 0);
        let blob = Blob::from(processed);
        // Only cache trusted engine static font assets across reset_resources().
        // Page-controlled font URLs stay scoped to the current document's fonts map.
        if path.starts_with("/fonts/") && !path.contains("..") {
            self.insert_asset_font(path, blob.clone());
        }
        let mut stored = 0u32;
        for key in keys {
            self.insert_font(key, FontData::new(blob.clone(), 0));
            self.pending_assets.remove(&key);
            stored += 1;
        }
        if !self.fonts.contains_key(&content_key) {
            self.insert_font(content_key, FontData::new(blob, 0));
            self.pending_assets.remove(&content_key);
            stored += 1;
        }
        stored.max(1)
    }
}

/// A refused container stays compressed, so `is_shapeable_face` marks it broken.
fn normalize_font_container(bytes: &[u8]) -> Vec<u8> {
    match super::font_container::inflate_font_container(bytes) {
        super::font_container::FontContainer::Inflated(sfnt) => sfnt,
        _ => bytes.to_vec(),
    }
}

fn is_shapeable_face(bytes: &[u8], index: u32) -> bool {
    use skrifa::raw::TableProvider;
    skrifa::FontRef::from_index(bytes, index).is_ok_and(|f| f.head().is_ok())
}

pub(crate) fn missing_resources(store: &ResourceStore, scene_bytes: &[u8]) -> Vec<u8> {
    let mut missing: Vec<(u8, u64)> = Vec::new();
    let Ok(header) = scene_decode::parse_header(scene_bytes) else {
        return encode_missing(&missing);
    };
    let Ok(resources) = scene_decode::parse_resource_refs(scene_bytes, &header) else {
        return encode_missing(&missing);
    };
    let mut seen_fonts = std::collections::HashSet::new();
    for meta in resources.font_meta.values() {
        if meta.blob_hash == 0 {
            continue;
        }
        let key = font_data_key(meta.blob_hash, meta.face_index);
        if store.fonts.contains_key(&key) || store.broken_fonts.contains(&key) {
            continue;
        }
        if seen_fonts.insert(key) {
            missing.push((RBI_RESOURCE_KIND_FONT_DATA, key));
        }
    }
    for (hash, res) in &resources.by_hash {
        if res.format == 0 {
            continue;
        }
        match store.images.get(hash) {
            None if store.broken_images.contains(hash) => {}
            None => missing.push((RBI_RESOURCE_KIND_IMAGE, *hash)),
            // A broken key with a cached copy is a failed upgrade: paint the smaller decode
            // instead of reporting it missing every frame.
            Some(img) if res.format == 2 => {
                let (hw, hh) = decode_hint(res);
                if !decode_covers(img, res.width, res.height, (hw, hh))
                    && !store.broken_images.contains(hash)
                {
                    let (tw, th) = decode_target(res.width, res.height, (hw, hh));
                    crate::console_warn_str(&format!(
                        "[ks-replay] undersized decode: hash={hash} cached={}x{} target={tw}x{th} header={}x{} hint={hw}x{hh}",
                        img.width, img.height, res.width, res.height
                    ));
                    missing.push((RBI_RESOURCE_KIND_IMAGE, *hash));
                }
            }
            Some(_) => {}
        }
    }
    encode_missing(&missing)
}

fn decode_hint(res: &crate::paint::scene_decode::DecodedResource) -> (u32, u32) {
    if res.data.len() >= IMAGE_REF_HINT_BYTES {
        let mut w = [0u8; 4];
        let mut h = [0u8; 4];
        w.copy_from_slice(&res.data[0..4]);
        h.copy_from_slice(&res.data[4..8]);
        (u32::from_le_bytes(w), u32::from_le_bytes(h))
    } else {
        (0, 0)
    }
}

fn encode_missing(missing: &[(u8, u64)]) -> Vec<u8> {
    let mut out =
        Vec::with_capacity(RESOURCE_COUNT_BYTES + missing.len() * MISSING_RESOURCE_ENTRY_BYTES);
    out.extend_from_slice(&(missing.len() as u32).to_le_bytes());
    for (kind, hash) in missing {
        out.push(*kind);
        out.extend_from_slice(&hash.to_le_bytes());
    }
    out
}

const REPLAY_DECODE_CEILING: u32 = 4096;

fn decode_target(w: u32, h: u32, hint: (u32, u32)) -> (u32, u32) {
    mip_dims(w, h, hint.0, hint.1, REPLAY_DECODE_CEILING)
}

// `w` and `h` are the image's header dims, which the scene entry and the engine ref both carry.
fn decode_covers(img: &ImageData, w: u32, h: u32, hint: (u32, u32)) -> bool {
    let (tw, th) = decode_target(w, h, hint);
    img.width >= tw && img.height >= th
}

fn mip_dims(header_w: u32, header_h: u32, hint_w: u32, hint_h: u32, ceiling: u32) -> (u32, u32) {
    let (mut w, mut h) = (header_w.max(1), header_h.max(1));
    if hint_w > 0 && hint_h > 0 {
        while w / 2 >= hint_w && h / 2 >= hint_h && w / 2 >= 1 && h / 2 >= 1 {
            w /= 2;
            h /= 2;
        }
    }
    while w > ceiling || h > ceiling {
        w = (w / 2).max(1);
        h = (h / 2).max(1);
    }
    (w, h)
}

const DECODE_SRC_RGBA_BUDGET: u64 = 128 * 1024 * 1024;

fn decoded_size_ok(w: u32, h: u32) -> bool {
    (w as u128) * (h as u128) * 4 <= DECODE_SRC_RGBA_BUDGET as u128
}

pub(crate) fn decode_image_payload(
    w: u32,
    h: u32,
    format: u8,
    hint: (u32, u32),
    bytes: Cow<'_, [u8]>,
) -> Option<ImageData> {
    let (rgba, out_w, out_h): (Vec<u8>, u32, u32) = match format {
        0 => {
            if bytes.len() != (w as usize) * (h as usize) * 4 {
                return None;
            }
            (bytes.into_owned(), w, h)
        }
        1 => {
            if !decoded_size_ok(w, h) {
                return None;
            }
            let decoded =
                image::load_from_memory_with_format(&bytes, image::ImageFormat::WebP).ok()?;
            let rgba = decoded.to_rgba8();
            if rgba.width() != w || rgba.height() != h {
                return None;
            }
            (rgba.into_raw(), w, h)
        }
        2 => {
            {
                let mut reader = image::ImageReader::new(Cursor::new(bytes.as_ref()));
                match reader.with_guessed_format() {
                    Ok(r) => reader = r,
                    Err(e) => {
                        crate::console_warn_str(&format!(
                            "[ks-replay] format sniff failed ({} bytes): {e}",
                            bytes.len()
                        ));
                        return None;
                    }
                }
                match reader.into_dimensions() {
                    Ok((sw, sh)) => {
                        if !decoded_size_ok(sw, sh) {
                            crate::console_warn_str(&format!(
                                "[ks-replay] decode-bomb reject {sw}x{sh}"
                            ));
                            return None;
                        }
                    }
                    Err(e) => {
                        crate::console_warn_str(&format!(
                            "[ks-replay] dims sniff failed ({} bytes): {e}",
                            bytes.len()
                        ));
                        return None;
                    }
                }
            }
            let decoded = image::load_from_memory(&bytes).ok()?;
            let (tw, th) = mip_dims(
                decoded.width(),
                decoded.height(),
                hint.0,
                hint.1,
                REPLAY_DECODE_CEILING,
            );
            let scaled = if decoded.width() > tw || decoded.height() > th {
                use image::imageops::FilterType;
                decoded.resize_exact(tw, th, FilterType::Triangle)
            } else {
                decoded
            };
            let (dw, dh) = (scaled.width(), scaled.height());
            (scaled.into_rgba8().into_raw(), dw, dh)
        }
        _ => return None,
    };
    Some(ImageData {
        data: Blob::from(rgba),
        format: peniko::ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::Alpha,
        width: out_w,
        height: out_h,
    })
}

/// Retained RGBA bytes an inline image will need, without decoding its pixels.
fn inline_rgba_len(w: u32, h: u32, format: u8, bytes: &[u8]) -> Option<usize> {
    if !matches!(format, 0 | 1) {
        return None;
    }
    if format == 1 {
        let dims = image::ImageReader::with_format(Cursor::new(bytes), image::ImageFormat::WebP)
            .into_dimensions()
            .ok()?;
        if dims != (w, h) {
            return None;
        }
    }
    let len = usize::try_from(w)
        .ok()?
        .checked_mul(usize::try_from(h).ok()?)?
        .checked_mul(4)?;
    if format == 0 && len != bytes.len() {
        return None;
    }
    Some(len)
}

const INLINE_IMAGE_CACHE_MAX_BYTES: usize = RENDERER_IMAGE_CACHE_BYTES;
const INLINE_IMAGE_CACHE_MAX_ENTRY_BYTES: usize = 8 * 1024 * 1024;
const INLINE_IMAGE_CACHE_MAX_ENTRIES: usize = 64;

/// Cache key identifying one decoded inline image payload.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct InlineImageKey {
    hash: u64,
    width: u32,
    height: u32,
    format: u8,
    payload_len: usize,
}

struct InlineImageEntry {
    image: ImageData,
    solid: Option<Color>,
    source: Option<Box<[u8]>>,
    bytes: usize,
}

#[inline]
fn same_bytes(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use core::arch::wasm32::*;
        use crate::paint::png_fast::load_v128;
        let (left, tail_left) = left.as_chunks::<64>();
        let (right, tail_right) = right.as_chunks::<64>();
        for (a, b) in left.iter().zip(right) {
            let (a_lanes, _) = a.as_chunks::<16>();
            let (b_lanes, _) = b.as_chunks::<16>();
            let d0 = v128_xor(load_v128(&a_lanes[0]), load_v128(&b_lanes[0]));
            let d1 = v128_xor(load_v128(&a_lanes[1]), load_v128(&b_lanes[1]));
            let d2 = v128_xor(load_v128(&a_lanes[2]), load_v128(&b_lanes[2]));
            let d3 = v128_xor(load_v128(&a_lanes[3]), load_v128(&b_lanes[3]));
            let diff = v128_or(v128_or(d0, d1), v128_or(d2, d3));
            if v128_any_true(diff) {
                return false;
            }
        }
        tail_left == tail_right
    }
    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    {
        left == right
    }
}

impl InlineImageEntry {
    fn matches_payload(&self, format: u8, payload: &[u8]) -> bool {
        match format {
            0 => same_bytes(self.image.data.data(), payload),
            1 => self
                .source
                .as_deref()
                .is_some_and(|src| same_bytes(src, payload)),
            _ => false,
        }
    }
}

/// Bounded cache of decoded inline images, reused across frames by the cached renderer.
#[derive(Default)]
pub(crate) struct InlineImageCache {
    entries: HashMap<InlineImageKey, InlineImageEntry>,
    order: std::collections::VecDeque<InlineImageKey>,
    total_bytes: usize,
}

impl InlineImageCache {
    fn get(&mut self, key: InlineImageKey, payload: &[u8]) -> Option<(&ImageData, Option<Color>)> {
        let matched = self
            .entries
            .get(&key)
            .is_some_and(|entry| entry.matches_payload(key.format, payload));
        if !matched {
            return None;
        }
        if let Some(pos) = self.order.iter().position(|k| *k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key);
        self.entries
            .get(&key)
            .map(|entry| (&entry.image, entry.solid))
    }

    fn insert(
        &mut self,
        key: InlineImageKey,
        image: ImageData,
        solid: Option<Color>,
        source: Option<Box<[u8]>>,
        bytes: usize,
    ) {
        if bytes > INLINE_IMAGE_CACHE_MAX_ENTRY_BYTES || bytes > INLINE_IMAGE_CACHE_MAX_BYTES {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            if let Some(pos) = self.order.iter().position(|k| *k == key) {
                self.order.remove(pos);
            }
        }
        while !self.order.is_empty()
            && (self.entries.len() >= INLINE_IMAGE_CACHE_MAX_ENTRIES
                || self.total_bytes + bytes > INLINE_IMAGE_CACHE_MAX_BYTES)
        {
            let oldest = self.order.pop_front().expect("order is non-empty");
            if let Some(entry) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            }
        }
        self.total_bytes += bytes;
        self.order.push_back(key);
        self.entries.insert(
            key,
            InlineImageEntry {
                image,
                solid,
                source,
                bytes,
            },
        );
    }

    #[cfg_attr(
        not(any(feature = "scene-rasterizer-wasm", feature = "native-host", test)),
        allow(dead_code, reason = "only the cached renderer resets the inline cache")
    )]
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }
}

/// Decodes the scene's inline images within one shared retained-byte budget.
/// Images over the remaining budget are skipped and render as missing.
pub(crate) fn decode_inline_images(resources: &mut DecodedResources) -> HashMap<u64, ImageData> {
    let mut keys: Vec<u64> = resources.by_hash.keys().copied().collect();
    keys.sort_unstable();
    let entries = keys.into_iter().filter_map(|key| {
        let res = resources.by_hash.get_mut(&key)?;
        if res.kind != ResourceKind::Image || res.data.is_empty() {
            return None;
        }
        let data = std::mem::take(&mut res.data);
        Some((key, res.width, res.height, res.format, Cow::Owned(data)))
    });
    decode_inline_image_entries(entries, None).0
}

fn decode_inline_image_entries<'a>(
    entries: impl Iterator<Item = (u64, u32, u32, u8, Cow<'a, [u8]>)>,
    mut cache: Option<&mut InlineImageCache>,
) -> (HashMap<u64, ImageData>, HashMap<u64, Color>) {
    let mut inline_images = HashMap::new();
    let mut inline_solid = HashMap::new();
    let mut remaining = IMAGE_BYTES_BUDGET;
    for (hash, width, height, format, payload) in entries {
        let key = InlineImageKey {
            hash,
            width,
            height,
            format,
            payload_len: payload.len(),
        };
        if let Some((img, solid)) = cache
            .as_deref_mut()
            .and_then(|c| c.get(key, payload.as_ref()))
        {
            let len = img.data.data().len();
            if len > remaining {
                continue;
            }
            remaining -= len;
            inline_images.insert(hash, img.clone());
            if let Some(color) = solid {
                inline_solid.insert(hash, color);
            }
            continue;
        }
        let Some(len) = inline_rgba_len(width, height, format, &payload) else {
            continue;
        };
        if len > remaining {
            continue;
        }
        remaining -= len;
        let (decoded, source_payload) = match format {
            1 => (
                decode_image_payload(
                    width,
                    height,
                    format,
                    (0, 0),
                    Cow::Borrowed(payload.as_ref()),
                ),
                Some(payload),
            ),
            _ => (
                decode_image_payload(width, height, format, (0, 0), payload),
                None,
            ),
        };
        match decoded {
            Some(img) if img.data.data().len() == len => {
                let solid = opaque_solid_color(&img);
                if let Some(c) = cache.as_deref_mut() {
                    let source = source_payload.map(|p| p.into_owned().into_boxed_slice());
                    let bytes = len + source.as_ref().map_or(0, |s| s.len());
                    c.insert(key, img.clone(), solid, source, bytes);
                }
                inline_images.insert(hash, img);
                if let Some(color) = solid {
                    inline_solid.insert(hash, color);
                }
            }
            _ => remaining += len,
        }
    }
    (inline_images, inline_solid)
}

/// Decodes the scene's inline images from borrowed payloads, reusing cached decodes.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn decode_inline_images_borrowed(
    resources: &scene_decode::BorrowedResources<'_>,
    cache: Option<&mut InlineImageCache>,
) -> (HashMap<u64, ImageData>, HashMap<u64, Color>) {
    let mut keys: Vec<u64> = resources.by_hash.keys().copied().collect();
    keys.sort_unstable();
    let entries = keys.into_iter().filter_map(|hash| {
        let res = resources.by_hash.get(&hash)?;
        if res.kind != ResourceKind::Image || res.data.is_empty() {
            return None;
        }
        Some((
            hash,
            res.width,
            res.height,
            res.format,
            Cow::Borrowed(res.data),
        ))
    });
    decode_inline_image_entries(entries, cache)
}

fn opaque_solid_color(img: &ImageData) -> Option<Color> {
    if img.format != peniko::ImageFormat::Rgba8 {
        return None;
    }
    let mut px = img.data.data().as_chunks::<4>().0.iter();
    let first = px.next()?;
    if first[3] != 255 || !px.all(|p| p == first) {
        return None;
    }
    Some(solid(first[0], first[1], first[2], 255))
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
struct ReplayContext<'a> {
    store: &'a ResourceStore,
    inline_images: HashMap<u64, ImageData>,
    inline_solid: HashMap<u64, Color>,
    fonts_by_id: HashMap<u32, Option<FontData>>,
    image_scale: HashMap<u64, Affine>,
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn pattern_resource_fingerprint(
    fonts_by_id: &HashMap<u32, Option<FontData>>,
    inline_images: &HashMap<u64, ImageData>,
    image_scale: &HashMap<u64, Affine>,
) -> u64 {
    let mut bytes = Vec::new();
    let mut font_ids: Vec<u32> = fonts_by_id.keys().copied().collect();
    font_ids.sort_unstable();
    bytes.extend_from_slice(&(font_ids.len() as u32).to_le_bytes());
    for id in font_ids {
        bytes.extend_from_slice(&id.to_le_bytes());
        match fonts_by_id[&id].as_ref() {
            Some(font) => {
                bytes.push(1);
                bytes.extend_from_slice(&font.data.id().to_le_bytes());
                bytes.extend_from_slice(&font.index.to_le_bytes());
            }
            None => bytes.push(0),
        }
    }
    let mut image_hashes: Vec<u64> = inline_images.keys().copied().collect();
    image_hashes.sort_unstable();
    bytes.extend_from_slice(&(image_hashes.len() as u32).to_le_bytes());
    for hash in image_hashes {
        let image = &inline_images[&hash];
        bytes.extend_from_slice(&hash.to_le_bytes());
        bytes.extend_from_slice(&image.data.id().to_le_bytes());
        bytes.extend_from_slice(&image.width.to_le_bytes());
        bytes.extend_from_slice(&image.height.to_le_bytes());
    }
    let mut scale_hashes: Vec<u64> = image_scale.keys().copied().collect();
    scale_hashes.sort_unstable();
    bytes.extend_from_slice(&(scale_hashes.len() as u32).to_le_bytes());
    for hash in scale_hashes {
        bytes.extend_from_slice(&hash.to_le_bytes());
        for coeff in image_scale[&hash].as_coeffs() {
            bytes.extend_from_slice(&coeff.to_bits().to_le_bytes());
        }
    }
    fx_hash_u64(&bytes)
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl<'a> ReplayContext<'a> {
    fn new(
        store: &'a ResourceStore,
        resources: &scene_decode::BorrowedResources<'_>,
        inline_cache: Option<&mut InlineImageCache>,
    ) -> Self {
        let (inline_images, inline_solid) = decode_inline_images_borrowed(resources, inline_cache);
        let mut fonts_by_id = HashMap::new();
        for (font_id, meta) in &resources.font_meta {
            fonts_by_id.insert(
                *font_id,
                store
                    .fonts
                    .get(&font_data_key(meta.blob_hash, meta.face_index))
                    .cloned(),
            );
        }
        let mut ctx = Self {
            store,
            inline_images,
            inline_solid,
            fonts_by_id,
            image_scale: HashMap::new(),
        };
        for (hash, res) in &resources.by_hash {
            let dims = ctx.image(*hash).map(|img| (img.width, img.height));
            if let Some((w, h)) = dims {
                if (w != res.width || h != res.height) && w > 0 && h > 0 {
                    ctx.image_scale.insert(
                        *hash,
                        Affine::scale_non_uniform(
                            res.width as f64 / w as f64,
                            res.height as f64 / h as f64,
                        ),
                    );
                }
            }
        }
        ctx
    }

    fn image(&self, hash: u64) -> Option<&ImageData> {
        self.inline_images
            .get(&hash)
            .or_else(|| self.store.images.get(&hash))
    }

    fn solid_image(&self, hash: u64) -> Option<Color> {
        if self.inline_images.contains_key(&hash) {
            self.inline_solid.get(&hash).copied()
        } else {
            self.store.solid_images.get(&hash).copied()
        }
    }

    fn image_brush_transform(&self, hash: u64) -> Option<Affine> {
        self.image_scale.get(&hash).copied()
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
struct GradientCacheEntry {
    stops: Arc<[scene_decode::DecodedGradientStop]>,
    kind: scene_decode::DecodedGradientKind,
    extend: u8,
    interpolation_cs: u8,
    hue_direction: u8,
    interpolation_alpha_space: u8,
    gradient: peniko::Gradient,
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
struct PatternCacheEntry {
    tile_bits: [u32; 4],
    ops: Arc<[u8]>,
    pattern: Option<anyrender::Pattern>,
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
struct ReplayVisitor<'a, 'b, S: PaintScene> {
    scene: &'a mut S,
    ctx: &'a ReplayContext<'b>,
    missing_fonts: u32,
    missing_images: u32,
    text_runs: u32,
    /// Per clip layer in push order, whether it must stay a layer (see `CompositionScan`).
    clip_needs_layer: Vec<bool>,
    /// Fallback for `clip_needs_layer` when the pre-scan was skipped via `TAG_SCENE_META`.
    default_clip_needs_layer: bool,
    next_clip: usize,
    open_clip_paths: Vec<bool>,
    /// The scene holds text from `on_glyph_text` that the next glyph run must consume.
    glyph_text_pending: bool,
    /// `on_aliased` turned off anti-aliasing for the next fill or stroke.
    aliased: bool,
    /// `on_rect_clip` marked the next clip or mask layer's clip as a rectangle.
    rect_clip: bool,
    /// The scene carries a CSS filter; rect clips stay layers so filter outputs stay clipped.
    has_filter: bool,
    /// CSS filter chain from `on_layer_filter` for the next `on_push_layer`.
    pending_filter: Option<Vec<scene_decode::DecodedFilterEffect>>,
    /// CSS backdrop-filter chain from `on_backdrop_filter` for the next `on_push_layer`.
    pending_backdrop_filter: Option<Vec<scene_decode::DecodedFilterEffect>>,
    /// Reusable `BezPath` scratch buffer so draw ops avoid per-call `Vec<PathEl>` allocations.
    path_buf: BezPath,
    /// Current `PAINT_PATTERN` sub-scene nesting depth (capped at `MAX_PATTERN_DEPTH`).
    pattern_depth: u8,
    /// One-entry cache for the last gradient brush rebuilt for a paint.
    gradient_cache: Option<GradientCacheEntry>,
    /// One-entry cache for the last pattern rebuilt for a paint.
    pattern_cache: Option<PatternCacheEntry>,
    /// Image/font bytes retained by brushes recorded in this visitor's scene.
    retained_bytes: usize,
    /// Lazily computed resource fingerprint for pattern cache keys.
    pattern_resource_fingerprint: Option<u64>,
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn pattern_raster_fits(tile: [f32; 4], transform: Affine) -> bool {
    let rect = kurbo::Rect::new(
        tile[0] as f64,
        tile[1] as f64,
        tile[2] as f64,
        tile[3] as f64,
    );
    let Some((w, h)) = anyrender::pattern_raster_size(rect, transform) else {
        return false;
    };
    u64::from(w)
        .saturating_mul(u64::from(h))
        .saturating_mul(4)
        <= MAX_PATTERN_RASTER_BYTES
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const PIXEL_EDGE_EPSILON: f64 = 1e-3;

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn is_whole_pixel_rect_coords(transform: DecodedTransform, rect: [f32; 4]) -> bool {
    let t = affine(transform);
    let c = t.as_coeffs();
    if c[1] != 0.0 || c[2] != 0.0 {
        return false;
    }
    let on_edge = |v: f64| (v - v.round()).abs() <= PIXEL_EDGE_EPSILON;
    let p0 = t * Point::new(rect[0] as f64, rect[1] as f64);
    let p1 = t * Point::new(rect[2] as f64, rect[3] as f64);
    on_edge(p0.x) && on_edge(p0.y) && on_edge(p1.x) && on_edge(p1.y)
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn is_whole_pixel_rect(transform: DecodedTransform, clip_path: &[DecodedPathEl]) -> bool {
    let t = affine(transform);
    let c = t.as_coeffs();
    if c[1] != 0.0 || c[2] != 0.0 {
        return false;
    }
    let mut corners = [Point::ZERO; 4];
    let mut n = 0;
    for (i, el) in clip_path.iter().enumerate() {
        match *el {
            DecodedPathEl::Move { .. } if i != 0 => return false,
            DecodedPathEl::Line { .. } if i == 0 => return false,
            DecodedPathEl::Move { x, y } | DecodedPathEl::Line { x, y } => {
                let p = t * Point::new(x as f64, y as f64);
                if n == 4 && p == corners[0] {
                    continue;
                }
                if n == 4 {
                    return false;
                }
                corners[n] = p;
                n += 1;
            }
            DecodedPathEl::Close if i + 1 == clip_path.len() => {}
            _ => return false,
        }
    }
    if n != 4 {
        return false;
    }
    let on_edge = |v: f64| (v - v.round()).abs() <= PIXEL_EDGE_EPSILON;
    (0..4).all(|i| {
        let (a, b) = (corners[i], corners[(i + 1) % 4]);
        let axis_aligned = (a.x == b.x) != (a.y == b.y);
        axis_aligned && on_edge(a.x) && on_edge(a.y)
    })
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn scan_layer_composition(
    scene_bytes: &[u8],
    dimensions: (u32, u32),
) -> scene_decode::CompositionScan {
    let ident = DecodedTransform([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    let (mut scan, res) = scene_decode::scan_composition_ops(
        scene_bytes,
        |path| {
            if is_whole_pixel_rect(ident, path) {
                let bounds = bez_path(path).bounding_box();
                bounds.x0 <= 0.0
                    && bounds.y0 <= 0.0
                    && bounds.x1 >= dimensions.0 as f64
                    && bounds.y1 >= dimensions.1 as f64
            } else {
                false
            }
        },
        |compose| compose_from_u8(compose) != peniko::Compose::SrcOver,
    );
    if res.is_err() {
        scan.non_source_over = true;
        scan.clip_needs_layer.fill(true);
    }
    // A filtered scene composites the filter output, so clipping each draw would bypass the
    // clip; every clip layer must stay a layer.
    if scan.has_filter {
        scan.clip_needs_layer.fill(true);
    }
    scan
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn affine(t: DecodedTransform) -> Affine {
    let c = t.0;
    Affine::new([
        c[0] as f64,
        c[1] as f64,
        c[2] as f64,
        c[3] as f64,
        c[4] as f64,
        c[5] as f64,
    ])
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn fill_bez_path(p: &mut BezPath, els: &[DecodedPathEl]) {
    p.truncate(0);
    for el in els {
        match *el {
            DecodedPathEl::Move { x, y } => p.move_to(Point::new(x as f64, y as f64)),
            DecodedPathEl::Line { x, y } => p.line_to(Point::new(x as f64, y as f64)),
            DecodedPathEl::Quad { cx, cy, x, y } => p.quad_to(
                Point::new(cx as f64, cy as f64),
                Point::new(x as f64, y as f64),
            ),
            DecodedPathEl::Curve {
                c1x,
                c1y,
                c2x,
                c2y,
                x,
                y,
            } => p.curve_to(
                Point::new(c1x as f64, c1y as f64),
                Point::new(c2x as f64, c2y as f64),
                Point::new(x as f64, y as f64),
            ),
            DecodedPathEl::Close => p.close_path(),
        }
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn bez_path(els: &[DecodedPathEl]) -> BezPath {
    let mut p = BezPath::with_capacity(els.len());
    fill_bez_path(&mut p, els);
    p
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn mix_from_u8(v: u8) -> peniko::Mix {
    use peniko::Mix::*;
    match v {
        1 => Multiply,
        2 => Screen,
        3 => Overlay,
        4 => Darken,
        5 => Lighten,
        6 => ColorDodge,
        7 => ColorBurn,
        8 => HardLight,
        9 => SoftLight,
        10 => Difference,
        11 => Exclusion,
        12 => Hue,
        13 => Saturation,
        14 => Color,
        15 => Luminosity,
        _ => Normal,
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn compose_from_u8(v: u8) -> peniko::Compose {
    use peniko::Compose::*;
    match v {
        0 => Clear,
        1 => Copy,
        2 => Dest,
        4 => DestOver,
        5 => SrcIn,
        6 => DestIn,
        7 => SrcOut,
        8 => DestOut,
        9 => SrcAtop,
        10 => DestAtop,
        11 => Xor,
        12 => Plus,
        13 => PlusLighter,
        _ => SrcOver,
    }
}

fn solid(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color::from_rgba8(r, g, b, a)
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn image_sampler() -> ImageSampler {
    ImageSampler {
        x_extend: peniko::Extend::Repeat,
        y_extend: peniko::Extend::Repeat,
        quality: peniko::ImageQuality::Medium,
        alpha: 1.0,
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl<'a, 'b, S: PaintScene> ReplayVisitor<'a, 'b, S> {
    fn take_anti_aliasing(&mut self) -> AntiAliasing {
        if std::mem::take(&mut self.aliased) {
            AntiAliasing::Disabled
        } else {
            AntiAliasing::Enabled
        }
    }

    fn ensure_gradient(&mut self, g: &scene_decode::DecodedGradient) {
        let matches = self.gradient_cache.as_ref().is_some_and(|entry| {
            Arc::ptr_eq(&entry.stops, &g.stops)
                && entry.kind == g.kind
                && entry.extend == g.extend
                && entry.interpolation_cs == g.interpolation_cs
                && entry.hue_direction == g.hue_direction
                && entry.interpolation_alpha_space == g.interpolation_alpha_space
        });
        if !matches {
            self.gradient_cache = Some(GradientCacheEntry {
                stops: Arc::clone(&g.stops),
                kind: g.kind,
                extend: g.extend,
                interpolation_cs: g.interpolation_cs,
                hue_direction: g.hue_direction,
                interpolation_alpha_space: g.interpolation_alpha_space,
                gradient: g.to_peniko_gradient(),
            });
        }
    }

    fn rebuild_pattern(
        &mut self,
        tile: [f32; 4],
        ops: &Arc<[u8]>,
        ops_hash: u64,
    ) -> Option<anyrender::Pattern> {
        if self.pattern_depth >= MAX_PATTERN_DEPTH {
            return None;
        }
        if !tile.iter().all(|v| v.is_finite()) {
            return None;
        }
        let width = tile[2] as f64 - tile[0] as f64;
        let height = tile[3] as f64 - tile[1] as f64;
        if !(width > 0.0 && height > 0.0) {
            return None;
        }
        let tile_bits = [
            tile[0].to_bits(),
            tile[1].to_bits(),
            tile[2].to_bits(),
            tile[3].to_bits(),
        ];
        if let Some(cached) = &self.pattern_cache {
            if cached.tile_bits == tile_bits && Arc::ptr_eq(&cached.ops, ops) {
                return cached.pattern.clone();
            }
        }
        let resource_fingerprint = match self.pattern_resource_fingerprint {
            Some(value) => value,
            None => {
                let value = pattern_resource_fingerprint(
                    &self.ctx.fonts_by_id,
                    &self.ctx.inline_images,
                    &self.ctx.image_scale,
                );
                self.pattern_resource_fingerprint = Some(value);
                value
            }
        };
        let cache_key = PatternCacheKey {
            tile_bits,
            ops_hash,
            ops_len: ops.len(),
            resource_generation: self.ctx.store.resource_generation,
            resource_fingerprint,
            pattern_depth: self.pattern_depth,
        };
        if let Some((pat, retained)) = self.ctx.store.cached_pattern(cache_key, ops) {
            self.retained_bytes = self.retained_bytes.saturating_add(retained);
            self.pattern_cache = Some(PatternCacheEntry {
                tile_bits,
                ops: Arc::clone(ops),
                pattern: Some(pat.clone()),
            });
            return Some(pat);
        }
        let mut sub_scene = anyrender::Scene::new();
        let mut sub_vis = ReplayVisitor {
            scene: &mut sub_scene,
            ctx: self.ctx,
            missing_fonts: 0,
            missing_images: 0,
            text_runs: 0,
            clip_needs_layer: Vec::new(),
            default_clip_needs_layer: true,
            next_clip: 0,
            open_clip_paths: Vec::new(),
            glyph_text_pending: false,
            aliased: false,
            rect_clip: false,
            has_filter: false,
            pending_filter: None,
            pending_backdrop_filter: None,
            path_buf: BezPath::new(),
            pattern_depth: self.pattern_depth + 1,
            gradient_cache: None,
            pattern_cache: None,
            retained_bytes: 0,
            pattern_resource_fingerprint: None,
        };
        if scene_decode::decode_sub_ops(ops.as_ref(), &mut sub_vis).is_err() {
            self.pattern_cache = Some(PatternCacheEntry {
                tile_bits,
                ops: Arc::clone(ops),
                pattern: None,
            });
            return None;
        }
        let cacheable = sub_vis.missing_fonts == 0 && sub_vis.missing_images == 0;
        let retained_bytes = sub_vis.retained_bytes;
        self.missing_fonts += sub_vis.missing_fonts;
        self.missing_images += sub_vis.missing_images;
        self.retained_bytes = self.retained_bytes.saturating_add(retained_bytes);
        let rect = kurbo::Rect::new(
            tile[0] as f64,
            tile[1] as f64,
            tile[2] as f64,
            tile[3] as f64,
        );
        let pattern = anyrender::Pattern::new(sub_scene, rect);
        self.pattern_cache = Some(PatternCacheEntry {
            tile_bits,
            ops: Arc::clone(ops),
            pattern: Some(pattern.clone()),
        });
        if cacheable {
            self.ctx.store.cache_pattern(
                cache_key,
                ops,
                pattern.clone(),
                retained_bytes,
            );
        }
        Some(pattern)
    }

    fn fill_with_paint<Sh: kurbo::Shape>(
        &mut self,
        rule: Fill,
        t: Affine,
        brush_transform: Option<Affine>,
        paint: &DecodedPaint,
        path: &Sh,
        aa: AntiAliasing,
    ) {
        match paint {
            DecodedPaint::Solid { r, g, b, a } => {
                self.scene
                    .fill(rule, t, solid(*r, *g, *b, *a), None, path, aa);
            }
            DecodedPaint::Gradient(g) => {
                self.ensure_gradient(g);
                let pg = &self
                    .gradient_cache
                    .as_ref()
                    .expect("gradient cached")
                    .gradient;
                self.scene.fill(rule, t, pg, brush_transform, path, aa);
            }
            DecodedPaint::Image { content_hash } => {
                if let Some(color) = self.ctx.solid_image(*content_hash) {
                    self.scene.fill(rule, t, color, None, path, aa);
                } else if let Some(img) = self.ctx.image(*content_hash) {
                    self.retained_bytes = self
                        .retained_bytes
                        .saturating_add(img.data.data().len());
                    let bt = self.ctx.image_brush_transform(*content_hash);
                    let brush = ImageBrush {
                        image: img.clone(),
                        sampler: image_sampler(),
                    };
                    self.scene.fill(rule, t, brush.as_ref(), bt, path, aa);
                } else {
                    self.missing_images += 1;
                }
            }
            DecodedPaint::Pattern {
                tile,
                ops,
                ops_hash,
            } => {
                if !pattern_raster_fits(
                    *tile,
                    t * brush_transform.unwrap_or(Affine::IDENTITY),
                ) {
                    return;
                }
                if let Some(pat) = self.rebuild_pattern(*tile, ops, *ops_hash) {
                    self.scene.fill(
                        rule,
                        t,
                        anyrender::PaintRef::Pattern(&pat),
                        brush_transform,
                        path,
                        aa,
                    );
                }
            }
        }
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn rebuild_filter(
    effects: &[scene_decode::DecodedFilterEffect],
    bounds: kurbo::Rect,
) -> Option<anyrender::Filter> {
    use anyrender::filters::{EdgeMode, FilterEffect};
    if effects.is_empty() {
        return None;
    }
    let decode_edge = |mode: u8| -> EdgeMode {
        match mode {
            1 => EdgeMode::Wrap,
            2 => EdgeMode::Mirror,
            3 => EdgeMode::None,
            _ => EdgeMode::Duplicate,
        }
    };
    Some(anyrender::Filter::linear_list(
        effects.iter().map(|effect| match *effect {
            scene_decode::DecodedFilterEffect::GaussianBlur {
                std_deviation,
                edge_mode,
            } => {
                let mut e = FilterEffect::blur(std_deviation);
                if let FilterEffect::GaussianBlur(ref mut b) = e {
                    b.edge_mode = decode_edge(edge_mode);
                }
                e
            }
            scene_decode::DecodedFilterEffect::ColorMatrix { matrix } => {
                let mut e = FilterEffect::opacity(1.0);
                if let FilterEffect::ColorMatrix(ref mut cm) = e {
                    cm.0 = matrix;
                }
                e
            }
            scene_decode::DecodedFilterEffect::DropShadow {
                dx,
                dy,
                std_deviation,
                rgba,
                edge_mode,
            } => {
                let color = peniko::Color::from_rgba8(
                    (rgba[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                    (rgba[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                    (rgba[2].clamp(0.0, 1.0) * 255.0).round() as u8,
                    (rgba[3].clamp(0.0, 1.0) * 255.0).round() as u8,
                );
                let mut e = FilterEffect::drop_shadow(dx, dy, std_deviation, color);
                if let FilterEffect::DropShadow(ref mut s) = e {
                    s.edge_mode = decode_edge(edge_mode);
                }
                e
            }
        }),
        bounds,
    ))
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl<'a, 'b, S: PaintScene> SceneVisitor for ReplayVisitor<'a, 'b, S> {
    fn on_layer_filter(&mut self, effects: &[scene_decode::DecodedFilterEffect]) {
        self.pending_filter = Some(effects.to_vec());
    }

    fn on_backdrop_filter(&mut self, effects: &[scene_decode::DecodedFilterEffect]) {
        self.pending_backdrop_filter = Some(effects.to_vec());
    }

    fn on_push_layer(
        &mut self,
        blend_mix: u8,
        blend_compose: u8,
        alpha: f32,
        transform: DecodedTransform,
        clip_path: &[DecodedPathEl],
    ) {
        let blend = BlendMode::new(mix_from_u8(blend_mix), compose_from_u8(blend_compose));
        fill_bez_path(&mut self.path_buf, clip_path);
        // anyrender's filter graph needs the painted content's bounds to size
        // its filter region; the layer's clip is the content the filter sees.
        let filter_bounds = self.path_buf.bounding_box();
        let filter = self
            .pending_filter
            .take()
            .and_then(|effects| rebuild_filter(&effects, filter_bounds))
            .map(Arc::new);
        let backdrop_filter = self
            .pending_backdrop_filter
            .take()
            .and_then(|effects| rebuild_filter(&effects, filter_bounds))
            .map(Arc::new);
        // The wire carries no clip fill rule (see RecordingScene::push_layer).
        self.scene.push_layer(
            Fill::NonZero,
            blend,
            alpha,
            affine(transform),
            &self.path_buf,
            filter,
            backdrop_filter,
        );
        self.open_clip_paths.push(false);
    }

    fn on_push_clip_layer(&mut self, transform: DecodedTransform, clip_path: &[DecodedPathEl]) {
        self.next_clip += 1;
        // Axis-aligned rects arrive via `on_push_clip_rect`; a stray rect marker must not leak.
        self.rect_clip = false;
        fill_bez_path(&mut self.path_buf, clip_path);
        self.scene
            .push_clip_layer(Fill::NonZero, affine(transform), &self.path_buf);
        self.open_clip_paths.push(false);
    }

    fn on_push_clip_rect(&mut self, transform: DecodedTransform, rect: [f32; 4]) {
        let clip = self.next_clip;
        self.next_clip += 1;
        let needs_layer = self
            .clip_needs_layer
            .get(clip)
            .copied()
            .unwrap_or(self.default_clip_needs_layer);
        let r = kurbo::Rect::new(
            rect[0] as f64,
            rect[1] as f64,
            rect[2] as f64,
            rect[3] as f64,
        );
        if std::mem::take(&mut self.rect_clip) && !self.has_filter {
            self.scene
                .push_clip_layer(Fill::NonZero, affine(transform), &r);
            self.open_clip_paths.push(false);
            return;
        }
        let as_path = !needs_layer && is_whole_pixel_rect_coords(transform, rect);
        if as_path {
            self.scene
                .push_clip_path(Fill::NonZero, affine(transform), &r);
        } else {
            // Pass a BezPath so anyrender_vello_cpu isolates a real layer for filtered or
            // non-SourceOver clips instead of collapsing to `push_clip_rect`.
            self.path_buf.truncate(0);
            self.path_buf.move_to(Point::new(r.x0, r.y0));
            self.path_buf.line_to(Point::new(r.x1, r.y0));
            self.path_buf.line_to(Point::new(r.x1, r.y1));
            self.path_buf.line_to(Point::new(r.x0, r.y1));
            self.path_buf.close_path();
            self.scene
                .push_clip_layer(Fill::NonZero, affine(transform), &self.path_buf);
        }
        self.open_clip_paths.push(as_path);
    }

    fn on_push_mask_layer(
        &mut self,
        mode: DecodedMaskMode,
        transform: DecodedTransform,
        clip_path: &[DecodedPathEl],
    ) {
        let mode = match mode {
            DecodedMaskMode::Alpha => MaskMode::Alpha,
            DecodedMaskMode::Luminance => MaskMode::Luminance,
        };
        fill_bez_path(&mut self.path_buf, clip_path);
        if std::mem::take(&mut self.rect_clip) {
            let rect = self.path_buf.bounding_box();
            self.scene
                .push_mask_layer(Fill::NonZero, mode, affine(transform), &rect);
        } else {
            self.scene
                .push_mask_layer(Fill::NonZero, mode, affine(transform), &self.path_buf);
        }
        self.open_clip_paths.push(false);
    }

    fn on_aliased(&mut self) {
        self.aliased = true;
    }

    fn on_rect_clip(&mut self) {
        self.rect_clip = true;
    }

    fn on_pop_layer(&mut self) {
        if self.open_clip_paths.pop() == Some(true) {
            self.scene.pop_clip_path();
        } else {
            self.scene.pop_layer();
        }
    }

    fn on_fill_rect(
        &mut self,
        fill_rule: DecodedFillRule,
        transform: DecodedTransform,
        brush_transform: Option<DecodedTransform>,
        paint: DecodedPaint,
        rect: [f32; 4],
    ) {
        let rule = match fill_rule {
            DecodedFillRule::NonZero => Fill::NonZero,
            DecodedFillRule::EvenOdd => Fill::EvenOdd,
        };
        let bt = brush_transform.map(affine);
        let aa = self.take_anti_aliasing();
        let r = kurbo::Rect::new(
            rect[0] as f64,
            rect[1] as f64,
            rect[2] as f64,
            rect[3] as f64,
        );
        self.fill_with_paint(rule, affine(transform), bt, &paint, &r, aa);
    }

    fn on_fill(
        &mut self,
        fill_rule: DecodedFillRule,
        transform: DecodedTransform,
        brush_transform: Option<DecodedTransform>,
        paint: DecodedPaint,
        path: &[DecodedPathEl],
    ) {
        let rule = match fill_rule {
            DecodedFillRule::NonZero => Fill::NonZero,
            DecodedFillRule::EvenOdd => Fill::EvenOdd,
        };
        let bt = brush_transform.map(affine);
        let aa = self.take_anti_aliasing();
        let mut p = std::mem::take(&mut self.path_buf);
        fill_bez_path(&mut p, path);
        self.fill_with_paint(rule, affine(transform), bt, &paint, &p, aa);
        self.path_buf = p;
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "ReplayVisitor consumes the ordered KSC0 stroke callback fields."
    )]
    fn on_stroke(
        &mut self,
        width: f32,
        miter_limit: f32,
        cap: DecodedCap,
        join: DecodedJoin,
        dash_offset: f32,
        dashes: &[f32],
        transform: DecodedTransform,
        brush_transform: Option<DecodedTransform>,
        paint: DecodedPaint,
        path: &[DecodedPathEl],
    ) {
        let kcap = match cap {
            DecodedCap::Butt => kurbo::Cap::Butt,
            DecodedCap::Round => kurbo::Cap::Round,
            DecodedCap::Square => kurbo::Cap::Square,
        };
        let kjoin = match join {
            DecodedJoin::Miter => kurbo::Join::Miter,
            DecodedJoin::Round => kurbo::Join::Round,
            DecodedJoin::Bevel => kurbo::Join::Bevel,
        };
        let mut style = kurbo::Stroke::new(width as f64)
            .with_caps(kcap)
            .with_join(kjoin)
            .with_miter_limit(miter_limit as f64);
        if !dashes.is_empty() {
            style = style.with_dashes(dash_offset as f64, dashes.iter().map(|d| *d as f64));
        }
        let t = affine(transform);
        let bt_wire = brush_transform.map(affine);
        fill_bez_path(&mut self.path_buf, path);
        let aa = self.take_anti_aliasing();
        match &paint {
            DecodedPaint::Solid { r, g, b, a } => {
                self.scene
                    .stroke(&style, t, solid(*r, *g, *b, *a), None, &self.path_buf, aa);
            }
            DecodedPaint::Gradient(g) => {
                self.ensure_gradient(g);
                let pg = &self
                    .gradient_cache
                    .as_ref()
                    .expect("gradient cached")
                    .gradient;
                self.scene
                    .stroke(&style, t, pg, bt_wire, &self.path_buf, aa);
            }
            DecodedPaint::Image { content_hash } => {
                if let Some(img) = self.ctx.image(*content_hash) {
                    self.retained_bytes = self
                        .retained_bytes
                        .saturating_add(img.data.data().len());
                    let bt = self.ctx.image_brush_transform(*content_hash);
                    let brush = ImageBrush {
                        image: img.clone(),
                        sampler: image_sampler(),
                    };
                    self.scene
                        .stroke(&style, t, brush.as_ref(), bt, &self.path_buf, aa);
                } else {
                    self.missing_images += 1;
                }
            }
            DecodedPaint::Pattern {
                tile,
                ops,
                ops_hash,
            } => {
                if !pattern_raster_fits(*tile, t * bt_wire.unwrap_or(Affine::IDENTITY)) {
                    return;
                }
                if let Some(pat) = self.rebuild_pattern(*tile, ops, *ops_hash) {
                    let p = std::mem::take(&mut self.path_buf);
                    self.scene.stroke(
                        &style,
                        t,
                        anyrender::PaintRef::Pattern(&pat),
                        bt_wire,
                        &p,
                        aa,
                    );
                    self.path_buf = p;
                }
            }
        }
    }

    fn on_glyph_run(
        &mut self,
        font_id: u32,
        font_size: f32,
        normalized_coords: &[i16],
        transform: DecodedTransform,
        paint: DecodedPaint,
        glyphs: &[(u32, f32, f32)],
    ) {
        let glyph_text_pending = std::mem::take(&mut self.glyph_text_pending);
        let drawable = match &paint {
            DecodedPaint::Image { content_hash } => self.ctx.image(*content_hash).is_some(),
            _ => true,
        };
        let font = self.ctx.fonts_by_id.get(&font_id);
        if glyph_text_pending && !(drawable && matches!(font, Some(Some(_)))) {
            // Nothing is drawn, so drop the text rather than let a later run take it.
            self.scene.glyph_text("", &[]);
        }
        let Some(Some(font)) = font else {
            self.missing_fonts += 1;
            return;
        };
        self.retained_bytes = self
            .retained_bytes
            .saturating_add(font.data.data().len());
        let glyph_iter = glyphs.iter().map(|(id, x, y)| AnyGlyph {
            id: *id,
            x: *x,
            y: *y,
        });
        let t = affine(transform);
        match &paint {
            DecodedPaint::Solid { r, g, b, a } => {
                self.scene.draw_glyphs(
                    font,
                    font_size,
                    GlyphPixelSnap::Hinted,
                    normalized_coords,
                    Vec2::ZERO,
                    Fill::NonZero,
                    solid(*r, *g, *b, *a),
                    1.0,
                    t,
                    None,
                    glyph_iter,
                    AntiAliasing::Enabled,
                );
            }
            DecodedPaint::Gradient(g) => {
                self.ensure_gradient(g);
                let pg = &self
                    .gradient_cache
                    .as_ref()
                    .expect("gradient cached")
                    .gradient;
                self.scene.draw_glyphs(
                    font,
                    font_size,
                    GlyphPixelSnap::Hinted,
                    normalized_coords,
                    Vec2::ZERO,
                    Fill::NonZero,
                    pg,
                    1.0,
                    t,
                    None,
                    glyph_iter,
                    AntiAliasing::Enabled,
                );
            }
            DecodedPaint::Image { content_hash } => {
                if let Some(img) = self.ctx.image(*content_hash) {
                    self.retained_bytes = self
                        .retained_bytes
                        .saturating_add(img.data.data().len());
                    let brush = ImageBrush {
                        image: img.clone(),
                        sampler: image_sampler(),
                    };
                    self.scene.draw_glyphs(
                        font,
                        font_size,
                        GlyphPixelSnap::Hinted,
                        normalized_coords,
                        Vec2::ZERO,
                        Fill::NonZero,
                        brush.as_ref(),
                        1.0,
                        t,
                        None,
                        glyph_iter,
                        AntiAliasing::Enabled,
                    );
                } else {
                    self.missing_images += 1;
                }
            }
            DecodedPaint::Pattern {
                tile,
                ops,
                ops_hash,
            } => {
                if !pattern_raster_fits(*tile, t) {
                    if glyph_text_pending {
                        self.scene.glyph_text("", &[]);
                    }
                    return;
                }
                if let Some(pat) = self.rebuild_pattern(*tile, ops, *ops_hash) {
                    self.scene.draw_glyphs(
                        font,
                        font_size,
                        GlyphPixelSnap::Hinted,
                        normalized_coords,
                        Vec2::ZERO,
                        Fill::NonZero,
                        anyrender::PaintRef::Pattern(&pat),
                        1.0,
                        t,
                        None,
                        glyph_iter,
                        AntiAliasing::Enabled,
                    );
                } else if glyph_text_pending {
                    self.scene.glyph_text("", &[]);
                }
            }
        }
    }

    fn on_glyph_text(&mut self, text: &str, glyph_ranges: &[std::ops::Range<usize>]) {
        self.scene.glyph_text(text, glyph_ranges);
        self.glyph_text_pending = true;
    }

    fn on_box_shadow(&mut self, transform: DecodedTransform, shadow: &DecodedBoxShadow) {
        let [x0, y0, x1, y1] = shadow.rect.map(f64::from);
        let r = shadow.radii.map(f64::from);
        let box_shape = NonUniformRoundedRect::new(
            kurbo::Rect::new(x0, y0, x1, y1),
            NonUniformRoundedRectRadii {
                top_left: Vec2::new(r[0], r[1]),
                top_right: Vec2::new(r[2], r[3]),
                bottom_right: Vec2::new(r[4], r[5]),
                bottom_left: Vec2::new(r[6], r[7]),
            },
        );
        let (cr, cg, cb, ca) = shadow.rgba;
        self.scene.draw_box_shadow(
            affine(transform),
            &box_shape,
            Vec2::new(f64::from(shadow.offset.0), f64::from(shadow.offset.1)),
            f64::from(shadow.spread),
            f64::from(shadow.std_dev),
            solid(cr, cg, cb, ca),
            match shadow.kind {
                DecodedBoxShadowKind::Outset => BoxShadowKind::Outset,
                DecodedBoxShadowKind::OutsetUnclipped => BoxShadowKind::OutsetUnclipped,
                DecodedBoxShadowKind::Inset => BoxShadowKind::Inset,
            },
        );
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "ReplayVisitor consumes the ordered KSC0 text-run callback fields."
    )]
    fn on_text_run(
        &mut self,
        _font_id: u32,
        _font_size: f32,
        _normalized_coords: &[i16],
        _transform: DecodedTransform,
        _rgba: (u8, u8, u8, u8),
        _start_x_q3: i16,
        _start_y_q3: i16,
        _text_utf8: &[u8],
        _kerns: &[(u16, i8)],
        _flags: u8,
    ) {
        self.text_runs += 1;
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
#[derive(Default, Clone, Copy)]
pub(crate) struct ReplayStats {
    pub missing_fonts: u32,
    pub missing_images: u32,
    pub text_runs: u32,
    pub opaque: bool,
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
pub(crate) fn replay_into<S: PaintScene>(
    scene_bytes: &[u8],
    store: &ResourceStore,
    target: &mut S,
) -> Result<ReplayStats, String> {
    replay_into_with_cache(scene_bytes, store, target, None)
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
pub(crate) fn replay_into_with_cache<S: PaintScene>(
    scene_bytes: &[u8],
    store: &ResourceStore,
    target: &mut S,
    inline_cache: Option<&mut InlineImageCache>,
) -> Result<ReplayStats, String> {
    let header = scene_decode::parse_header(scene_bytes).map_err(|e| e.to_string())?;
    let resources =
        scene_decode::parse_resources_borrowed(scene_bytes, &header).map_err(|e| e.to_string())?;
    let ctx = ReplayContext::new(store, &resources, inline_cache);
    let (mut composition, default_clip_needs_layer) =
        if let Some(flags) = scene_decode::peek_scene_meta(scene_bytes, &header) {
            use crate::paint::scene_record::{
                SCENE_FLAG_HAS_FILTER, SCENE_FLAG_HAS_NON_SOURCE_OVER, SCENE_FLAG_OPAQUE_BG,
                SCENE_FLAG_UNBALANCED,
            };
            let has_filter = flags & SCENE_FLAG_HAS_FILTER != 0;
            let non_source_over = flags & SCENE_FLAG_HAS_NON_SOURCE_OVER != 0;
            if non_source_over && !has_filter {
                (
                    scan_layer_composition(scene_bytes, raster_dimensions(&header)),
                    true,
                )
            } else {
                (
                    scene_decode::CompositionScan {
                        non_source_over,
                        clip_needs_layer: Vec::new(),
                        has_filter,
                        depth: 0,
                        unbalanced: flags & SCENE_FLAG_UNBALANCED != 0,
                        opaque_background: flags & SCENE_FLAG_OPAQUE_BG != 0,
                    },
                    has_filter,
                )
            }
        } else {
            (
                scan_layer_composition(scene_bytes, raster_dimensions(&header)),
                true,
            )
        };
    let mut vis = ReplayVisitor {
        scene: target,
        ctx: &ctx,
        missing_fonts: 0,
        missing_images: 0,
        text_runs: 0,
        clip_needs_layer: std::mem::take(&mut composition.clip_needs_layer),
        default_clip_needs_layer,
        next_clip: 0,
        open_clip_paths: Vec::new(),
        glyph_text_pending: false,
        aliased: false,
        rect_clip: false,
        has_filter: composition.has_filter,
        pending_filter: None,
        pending_backdrop_filter: None,
        path_buf: BezPath::with_capacity(64),
        pattern_depth: 0,
        gradient_cache: None,
        pattern_cache: None,
        retained_bytes: 0,
        pattern_resource_fingerprint: None,
    };
    scene_decode::decode(scene_bytes, &mut vis).map_err(|e| e.to_string())?;
    Ok(ReplayStats {
        missing_fonts: vis.missing_fonts,
        missing_images: vis.missing_images,
        text_runs: vis.text_runs,
        opaque: composition.opaque_background
            && !composition.non_source_over
            && !composition.unbalanced
            && composition.depth == 0,
    })
}

#[cfg(test)]
pub(crate) fn replay_to_rgba(
    scene_bytes: &[u8],
    store: &ResourceStore,
) -> Result<(Vec<u8>, u32, u32, ReplayStats), String> {
    replay_to_rgba_with(scene_bytes, store, &mut None, Vec::new())
}

const RENDERER_IMAGE_CACHE_BYTES: usize = 16 * 1024 * 1024;
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const RENDERER_IMAGE_CACHE_PRUNE_FRAMES: u64 = 1;
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const RASTER_BAND_ROWS: u16 = 128;
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const MAX_BANDED_SCENE_DIMENSION: u32 = u16::MAX as u32;

/// A recorded scene whose pixels are produced a bounded band at a time.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
struct SceneRasterBands {
    render: vello_cpu::PreparedRender,
    width: u16,
    height: u16,
    next_row: u16,
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl SceneRasterBands {
    /// Render the next band, or return an empty buffer after the final band.
    fn next_band(&mut self) -> Vec<u8> {
        if self.next_row == self.height {
            return Vec::new();
        }
        let rows = (self.height - self.next_row).min(RASTER_BAND_ROWS);
        let mut pixels = vec![0; usize::from(self.width) * usize::from(rows) * 4];
        let target = vello_cpu::PixmapMut::new(self.width, rows, &mut pixels)
            .expect("band buffer matches its dimensions");
        // Every band re-traverses the whole scene, so the row count bounds peak pixels, not work.
        self.render.render_with(
            target,
            vello_cpu::RasterizerSettings {
                offset: (0, -i32::from(self.next_row)),
                ..Default::default()
            },
        );
        self.next_row += rows;
        pixels
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const PNG_IDAT_LENGTH_OFFSET: usize = 33;
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const PNG_FIXED_BYTES: usize = 57;

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn patch_png_idat_length(bytes: &mut [u8]) -> Result<usize, String> {
    let data_len = bytes
        .len()
        .checked_sub(PNG_FIXED_BYTES)
        .ok_or("invalid encoded PNG length")?;
    if data_len > (u32::MAX >> 1) as usize {
        return Err("PNG IDAT exceeds transport limits".to_string());
    }
    bytes[PNG_IDAT_LENGTH_OFFSET..PNG_IDAT_LENGTH_OFFSET + 4]
        .copy_from_slice(&(data_len as u32).to_be_bytes());
    Ok(data_len)
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
struct StoredPng {
    remaining: usize,
    block_remaining: usize,
    adler_a: u32,
    adler_b: u32,
}

/// Longest run between adler32 reductions (zlib's NMAX), so the running sums stay in `u32`.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const ADLER_CHUNK: usize = 5552;

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl StoredPng {
    fn write(&mut self, mut data: &[u8], out: &mut Vec<u8>) {
        while !data.is_empty() {
            if self.block_remaining == 0 {
                let size = self.remaining.min(u16::MAX as usize) as u16;
                out.push(u8::from(usize::from(size) == self.remaining));
                out.extend_from_slice(&size.to_le_bytes());
                out.extend_from_slice(&(!size).to_le_bytes());
                self.block_remaining = usize::from(size);
            }
            let n = data.len().min(self.block_remaining).min(ADLER_CHUNK);
            let chunk = &data[..n];
            for byte in chunk {
                self.adler_a += u32::from(*byte);
                self.adler_b += self.adler_a;
            }
            self.adler_a %= 65521;
            self.adler_b %= 65521;
            out.extend_from_slice(chunk);
            self.block_remaining -= n;
            self.remaining -= n;
            data = &data[n..];
        }
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
type PatternCacheValue = (Arc<[u8]>, anyrender::Pattern, usize, usize);

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
enum PngCompressor {
    Fast(Option<Box<crate::paint::png_fast::FastZlibCompressor>>),
    Stored(StoredPng),
}

/// PNG encoder that emits the same IDAT stream as the full-frame encoder.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
struct ScenePngStream {
    bands: SceneRasterBands,
    compressor: PngCompressor,
    output: Vec<u8>,
    previous: Vec<u8>,
    filtered: Vec<u8>,
    crc: crc32fast::Hasher,
    prefix: Vec<u8>,
    done: bool,
    poisoned: bool,
}

// Each mutable operation marks the stream poisoned until it completes successfully.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl std::panic::RefUnwindSafe for ScenePngStream {}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl ScenePngStream {
    /// Encode the next band, returning empty bytes after the final chunk.
    fn next_chunk(&mut self) -> Result<Vec<u8>, String> {
        if self.poisoned {
            return Err("PNG stream failed and cannot be reused".to_string());
        }
        self.poisoned = true;
        let result = self.next_chunk_inner();
        if result.is_ok() {
            self.poisoned = false;
        }
        result
    }

    fn next_chunk_inner(&mut self) -> Result<Vec<u8>, String> {
        if self.done {
            return Ok(Vec::new());
        }
        self.compress_band()?;
        if self.bands.next_row == self.bands.height {
            self.finish_compressor()?;
            self.done = true;
        }
        Ok(self.take_output())
    }

    /// Filter and compress the rows of the next band into the IDAT stream.
    fn compress_band(&mut self) -> Result<(), String> {
        let pixels = self.bands.next_band();
        let stride = usize::from(self.bands.width) * 4;
        match &mut self.compressor {
            PngCompressor::Fast(Some(compressor)) => {
                let mut prev: &[u8] = &self.previous;
                for row in pixels.chunks_exact(stride) {
                    compressor.write_paeth_row(prev, row, &mut self.filtered, &mut self.output);
                    prev = row;
                }
                if let Some(last) = pixels.chunks_exact(stride).next_back() {
                    self.previous.copy_from_slice(last);
                }
            }
            PngCompressor::Fast(None) => {
                return Err("PNG compressor already finished".to_string());
            }
            PngCompressor::Stored(stored) => {
                for row in pixels.chunks_exact(stride) {
                    stored.write(&[0], &mut self.output);
                    stored.write(row, &mut self.output);
                }
            }
        }
        Ok(())
    }

    /// End the deflate stream once the last band has been compressed.
    fn finish_compressor(&mut self) -> Result<(), String> {
        match &mut self.compressor {
            PngCompressor::Fast(compressor) => {
                compressor
                    .take()
                    .ok_or("PNG compressor already finished")?
                    .finish(&mut self.output);
            }
            PngCompressor::Stored(stored) => {
                let adler = (stored.adler_b << 16) | stored.adler_a;
                self.output.extend_from_slice(&adler.to_be_bytes());
            }
        }
        Ok(())
    }

    /// The bytes written since the last call, framed by the header and, once, the trailer.
    fn take_output(&mut self) -> Vec<u8> {
        let mut output = std::mem::take(&mut self.output);
        self.crc.update(&output);
        if !self.prefix.is_empty() {
            let mut prefix = std::mem::take(&mut self.prefix);
            prefix.append(&mut output);
            output = prefix;
        }
        if self.done {
            output.extend_from_slice(&self.crc.clone().finalize().to_be_bytes());
            crate::paint::png_fast::append_chunk(&mut output, b"IEND", &[]);
        }
        output
    }
}

/// JPEG encoder that consumes the recorded scene in MCU-aligned bands.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
#[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen)]
pub struct SceneJpegStream {
    bands: SceneRasterBands,
    quality: u8,
    row_count: usize,
    done: bool,
    poisoned: bool,
}

// A failed or unwound operation leaves the stream poisoned, so it cannot be reused.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl std::panic::RefUnwindSafe for SceneJpegStream {}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
#[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen)]
impl SceneJpegStream {
    /// Encode the next band, returning empty bytes only after the final chunk.
    #[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen(js_name = "nextChunk"))]
    pub fn next_chunk(&mut self) -> Result<Vec<u8>, String> {
        if self.poisoned {
            return Err("JPEG stream failed and cannot be reused".to_string());
        }
        self.poisoned = true;
        let result = self.next_chunk_inner();
        if result.is_ok() {
            self.poisoned = false;
        }
        result
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl SceneJpegStream {
    fn next_chunk_inner(&mut self) -> Result<Vec<u8>, String> {
        if self.done {
            return Ok(Vec::new());
        }
        let start = self.bands.next_row;
        let mut pixels = self.bands.next_band();
        let height = self.bands.next_row - start;
        let jpeg = crate::paint::screenshot::encode_jpeg(
            &mut pixels,
            self.bands.width.into(),
            height.into(),
            self.quality,
        )?;
        let (header_end, rows) = crate::paint::screenshot::split_jpeg_rows(&jpeg)?;
        let mut output = Vec::new();
        if self.row_count == 0 {
            output.extend_from_slice(&jpeg[..header_end]);
            set_jpeg_height(&mut output, self.bands.height)?;
        }
        for row in rows {
            if self.row_count > 0 {
                output.extend_from_slice(&jpeg_restart_marker(self.row_count));
            }
            output.extend_from_slice(&jpeg[row]);
            self.row_count += 1;
        }
        if self.bands.next_row == self.bands.height {
            output.extend_from_slice(&[0xff, 0xd9]);
            self.done = true;
        }
        Ok(output)
    }
}

/// JPEG restart markers cycle FF D0 to FF D7 between the rows of a streamed image.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn jpeg_restart_marker(row_count: usize) -> [u8; 2] {
    [0xff, 0xd0 + ((row_count - 1) % 8) as u8]
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn set_jpeg_height(header: &mut [u8], height: u16) -> Result<(), String> {
    let mut pos = 2;
    while let Some(segment) = header.get(pos..pos + 4) {
        if segment[0] != 0xff {
            break;
        }
        let marker = segment[1];
        let len = usize::from(u16::from_be_bytes([segment[2], segment[3]]));
        if marker == 0xc0 {
            let field = header
                .get_mut(pos + 5..pos + 7)
                .ok_or("invalid JPEG frame header")?;
            field.copy_from_slice(&height.to_be_bytes());
            return Ok(());
        }
        if len < 2 {
            break;
        }
        pos += 2 + len;
    }
    Err("missing JPEG frame header".to_string())
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
pub(crate) struct CachedRenderer {
    w: u32,
    h: u32,
    renderer: anyrender_vello_cpu::VelloCpuImageRenderer,
    inline_cache: InlineImageCache,
}

/// The single-pass rasterizer's per-side cap. A frame above it must take the banded path, or the
/// replay silently clamps it.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const MAX_SINGLE_PASS_DIMENSION: u32 = 4096;

/// A framed scene's rendered size in pixels.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn frame_dimensions(scene: &[u8]) -> Result<(u32, u32), String> {
    let header = scene_decode::parse_header(scene).map_err(|e| e.to_string())?;
    let height = if header.render_h > 0 {
        header.render_h
    } else {
        header.viewport_h
    };
    Ok((header.viewport_w, height))
}

/// Whether a frame must be rasterized in bands: one side above the single-pass cap, or an area
/// too large to retain whole.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn needs_banded_raster(width: u32, height: u32) -> bool {
    width > MAX_SINGLE_PASS_DIMENSION
        || height > MAX_SINGLE_PASS_DIMENSION
        || (width as usize) * (height as usize) > MAX_RETAINED_PIXELS
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn raster_dimensions(header: &scene_decode::SceneHeader) -> (u32, u32) {
    const MAX_DIM: u32 = MAX_SINGLE_PASS_DIMENSION;
    let h = if header.render_h > 0 {
        header.render_h
    } else {
        header.viewport_h
    };
    (header.viewport_w.clamp(1, MAX_DIM), h.clamp(1, MAX_DIM))
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
pub(crate) fn replay_to_rgba_with(
    scene_bytes: &[u8],
    store: &ResourceStore,
    slot: &mut Option<CachedRenderer>,
    mut buffer: Vec<u8>,
) -> Result<(Vec<u8>, u32, u32, ReplayStats), String> {
    use anyrender_vello_cpu::{ImageCacheConfig, VelloCpuImageRenderer};

    let header = scene_decode::parse_header(scene_bytes).map_err(|e| e.to_string())?;
    let (w, h) = raster_dimensions(&header);

    // VelloCpuImageRenderer renders with TargetInit::Clear over the full (w, h)
    // pixmap, so pack() overwrites every pixel; skip clear() to reuse scratch.
    buffer.resize((w as usize) * (h as usize) * 4, 0);
    match slot {
        Some(c) if c.w == w && c.h == h => c.renderer.reset(),
        _ => {
            let config = ImageCacheConfig {
                max_bytes: RENDERER_IMAGE_CACHE_BYTES,
                prune_interval: RENDERER_IMAGE_CACHE_PRUNE_FRAMES,
                ..Default::default()
            };
            *slot = Some(CachedRenderer {
                w,
                h,
                renderer: VelloCpuImageRenderer::with_image_cache_config(w, h, config),
                inline_cache: InlineImageCache::default(),
            });
        }
    }
    let cached = slot.as_mut().expect("slot filled above");
    let renderer = &mut cached.renderer;
    let inline_cache = &mut cached.inline_cache;
    let mut result: Result<ReplayStats, String> = Ok(ReplayStats::default());
    renderer.render(
        |scene| {
            result = replay_into_with_cache(scene_bytes, store, scene, Some(inline_cache));
        },
        &mut buffer,
    );
    let stats = result?;
    Ok((buffer, w, h, stats))
}

#[cfg(all(
    feature = "pdf",
    any(feature = "scene-rasterizer-wasm", feature = "native-host", test)
))]
fn split_pdf_envelope(envelope: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    if envelope.len() < PDF_ENVELOPE_U32_BYTES {
        return out;
    }
    let count = u32_le(&envelope[0..PDF_ENVELOPE_U32_BYTES]) as usize;
    let mut off = PDF_ENVELOPE_U32_BYTES;
    for _ in 0..count {
        if off + PDF_ENVELOPE_U32_BYTES > envelope.len() {
            break;
        }
        let len = u32_le(&envelope[off..off + PDF_ENVELOPE_U32_BYTES]) as usize;
        off += PDF_ENVELOPE_U32_BYTES;
        if off + len > envelope.len() {
            break;
        }
        out.push(&envelope[off..off + len]);
        off += len;
    }
    out
}

#[cfg(all(
    feature = "pdf",
    any(feature = "scene-rasterizer-wasm", feature = "native-host", test)
))]
#[derive(Clone, Copy)]
struct PdfRenderOptions {
    paper_width: u32,
    paper_height: u32,
    omit_background: bool,
    margin_top: u32,
    margin_right: u32,
    margin_bottom: u32,
    margin_left: u32,
}

#[cfg(all(
    feature = "pdf",
    any(feature = "scene-rasterizer-wasm", feature = "native-host", test)
))]
#[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen)]
pub struct StreamingPdf {
    document: Option<krilla::Document>,
    options: PdfRenderOptions,
    pages: usize,
}

// Replay takes the document out before catching a panic, so it cannot be reused after unwinding.
#[cfg(all(
    feature = "pdf",
    any(feature = "scene-rasterizer-wasm", feature = "native-host", test)
))]
impl std::panic::RefUnwindSafe for StreamingPdf {}

/// Printable content rectangle `(left, top, width, height)` in CSS pixels.
pub(crate) fn content_box(
    paper_width: u32,
    paper_height: u32,
    margin_top: u32,
    margin_right: u32,
    margin_bottom: u32,
    margin_left: u32,
) -> (u32, u32, u32, u32) {
    let ml = margin_left.min(paper_width.saturating_sub(1));
    let mr = margin_right.min(paper_width.saturating_sub(ml).saturating_sub(1));
    let mt = margin_top.min(paper_height.saturating_sub(1));
    let mb = margin_bottom.min(paper_height.saturating_sub(mt).saturating_sub(1));
    let width = paper_width.saturating_sub(ml).saturating_sub(mr).max(1);
    let height = paper_height.saturating_sub(mt).saturating_sub(mb).max(1);
    (ml, mt, width, height)
}

#[cfg(all(
    feature = "pdf",
    any(feature = "scene-rasterizer-wasm", feature = "native-host", test)
))]
fn render_pdf_impl(
    store: &ResourceStore,
    envelope: &[u8],
    options: PdfRenderOptions,
) -> Result<Vec<u8>, String> {
    let scenes = split_pdf_envelope(envelope);
    if scenes.is_empty() {
        return Err("empty pdf scene envelope".to_string());
    }
    let mut pdf_doc = krilla::Document::new();
    for scene_bytes in scenes {
        replay_pdf_page(&mut pdf_doc, store, scene_bytes, options)?;
    }
    pdf_doc
        .finish()
        .map_err(|e| format!("krilla finish: {:?}", e))
}

#[cfg(all(
    feature = "pdf",
    any(feature = "scene-rasterizer-wasm", feature = "native-host", test)
))]
fn replay_pdf_page(
    pdf_doc: &mut krilla::Document,
    store: &ResourceStore,
    scene_bytes: &[u8],
    options: PdfRenderOptions,
) -> Result<(), String> {
    use crate::paint::pdf_paint::{
        paint_white_background, push_page_clip, push_px_to_pt_scale, KrillaPaintScene,
    };
    use krilla::page::PageSettings;
    let PdfRenderOptions {
        paper_width,
        paper_height,
        omit_background,
        margin_top,
        margin_right,
        margin_bottom,
        margin_left,
    } = options;
    let (offset_x, offset_y, content_w, _content_h) = content_box(
        paper_width,
        paper_height,
        margin_top,
        margin_right,
        margin_bottom,
        margin_left,
    );
    const PX_TO_PT: f32 = 72.0 / 96.0;
    let page_w_pt = (paper_width as f32) * PX_TO_PT;
    let page_h_pt = (paper_height as f32) * PX_TO_PT;
    let header = scene_decode::parse_header(scene_bytes).map_err(|e| e.to_string())?;
    let stripe_h = if header.render_h > 0 {
        header.render_h
    } else {
        header.viewport_h
    };
    let settings = PageSettings::from_wh(page_w_pt, page_h_pt)
        .ok_or_else(|| format!("invalid page size {}x{}pt", page_w_pt, page_h_pt))?;
    let mut page = pdf_doc.start_page_with(settings);
    let mut surface = page.surface();
    push_px_to_pt_scale(&mut surface);
    if !omit_background {
        paint_white_background(&mut surface, paper_width, paper_height)?;
    }
    let has_offsets = offset_x > 0 || offset_y > 0;
    if has_offsets {
        let t =
            krilla::geom::Transform::from_row(1.0, 0.0, 0.0, 1.0, offset_x as f32, offset_y as f32);
        surface.push_transform(&t);
    }
    push_page_clip(&mut surface, content_w as f32, stripe_h as f32);
    {
        let stripe = kurbo::Rect::new(0.0, 0.0, content_w.into(), stripe_h.into());
        let mut kps = KrillaPaintScene::new(&mut surface, Some(stripe));
        replay_into(scene_bytes, store, &mut kps)?;
    }
    surface.pop();
    if has_offsets {
        surface.pop();
    }
    surface.pop();
    Ok(())
}

fn u32_le(b: &[u8]) -> u32 {
    let mut buf = [0u8; 4];
    buf.copy_from_slice(&b[0..4]);
    u32::from_le_bytes(buf)
}

fn u64_le(b: &[u8]) -> u64 {
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&b[0..8]);
    u64::from_le_bytes(buf)
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const MAX_RETAINED_PIXELS: usize = 2560 * 1440;

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
struct RetainedFrame {
    key: String,
    buf: Vec<u8>,
    w: u32,
    h: u32,
    opaque: bool,
    jpeg: Option<JpegRowCache>,
    dirty: (u32, u32),
    history: Vec<JpegRowCache>,
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
const JPEG_ROW_HISTORY: usize = 4;

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl RetainedFrame {
    fn encode(
        &mut self,
        fmt: ImageFormat,
        quality: u8,
        dirty: Option<(u32, u32)>,
        scratch: &mut Vec<u8>,
    ) -> Result<Vec<u8>, String> {
        let cache = self.jpeg.take();
        self.dirty = (0, 0);
        if !matches!(fmt, ImageFormat::Jpeg) {
            return encode_rgba_frame(fmt, &mut self.buf, self.w, self.h, quality, scratch);
        }
        let reusable = match (cache, dirty) {
            (Some(cache), Some(rows)) if cache.matches(self.w, self.h, quality) => {
                Some((cache, rows))
            }
            _ => None,
        };
        let (bytes, cache) = match reusable {
            Some((mut cache, (y0, y1))) => (
                cache.encode_rows(&mut self.buf, y0, y1, self.opaque, scratch)?,
                cache,
            ),
            None => {
                let (w, h) = (self.w, self.h);
                let reused = if self.history.is_empty() {
                    None
                } else {
                    JpegRowCache::encode_reusing(
                        &mut self.buf,
                        w,
                        h,
                        quality,
                        &self.history,
                        self.opaque,
                        scratch,
                    )?
                };
                match reused {
                    Some(done) => done,
                    None => {
                        self.history.retain(|s| s.matches(w, h, quality));
                        JpegRowCache::encode(&mut self.buf, w, h, quality, self.opaque, scratch)?
                    }
                }
            }
        };
        self.jpeg = Some(cache);
        Ok(bytes)
    }

    fn mark_dirty(&mut self, y0: u32, y1: u32) {
        let (d0, d1) = self.dirty;
        self.dirty = if y0 >= y1 {
            (d0, d1)
        } else if d0 >= d1 {
            (y0, y1)
        } else {
            (d0.min(y0), d1.max(y1))
        };
    }

    fn shift(&mut self, dx: i32, dy: i32) -> Result<(), String> {
        let (w, h) = (self.w as usize, self.h as usize);
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        if dx.unsigned_abs() as usize >= w || dy.unsigned_abs() as usize >= h {
            return Err("shift exceeds the frame".to_string());
        }
        if let Some(mut cache) = self.jpeg.take().filter(|_| self.dirty.0 >= self.dirty.1) {
            cache.hash_rows(&self.buf);
            if self.history.len() == JPEG_ROW_HISTORY {
                self.history.remove(0);
            }
            self.history.push(cache);
        }
        let stride = w * 4;
        let rows = h - dy.unsigned_abs() as usize;
        let (from, to) = if dy < 0 {
            (-dy as usize, 0)
        } else {
            (0, dy as usize)
        };
        self.buf
            .copy_within(from * stride..(from + rows) * stride, to * stride);
        if dx != 0 {
            let cols = (w - dx.unsigned_abs() as usize) * 4;
            let (from, to) = if dx < 0 {
                (-dx as usize * 4, 0)
            } else {
                (0, dx as usize * 4)
            };
            for row in self.buf.chunks_exact_mut(stride) {
                row.copy_within(from..from + cols, to);
            }
        }
        self.mark_dirty(0, self.h);
        Ok(())
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
#[inline]
fn same_rgba_row(left: &[u8], right: &[u8]) -> bool {
    same_bytes(left, right)
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn changed_rows(old: &[u8], new: &[u8], w: u32) -> (u32, u32) {
    let stride = w as usize * 4;
    let rows = || old.chunks_exact(stride).zip(new.chunks_exact(stride));
    let Some(top) = rows().position(|(a, b)| !same_rgba_row(a, b)) else {
        return (0, 0);
    };
    let bottom = rows()
        .rposition(|(a, b)| !same_rgba_row(a, b))
        .unwrap_or(top);
    (top as u32, bottom as u32 + 1)
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn blit_rgba(
    dst: &mut [u8],
    dst_size: (u32, u32),
    src: &[u8],
    src_size: (u32, u32),
    at: (i32, i32),
) {
    let (dw, dh) = dst_size;
    let (sw, sh) = src_size;
    let (at_x, at_y) = at;
    let sx0 = (-at_x).max(0) as u32;
    let sy0 = (-at_y).max(0) as u32;
    let dx0 = at_x.max(0) as u32;
    let dy0 = at_y.max(0) as u32;
    if sx0 >= sw || sy0 >= sh || dx0 >= dw || dy0 >= dh {
        return;
    }
    let w = (sw - sx0).min(dw - dx0) as usize;
    let h = (sh - sy0).min(dh - dy0) as usize;
    for row in 0..h {
        let s_off = ((sy0 as usize + row) * sw as usize + sx0 as usize) * 4;
        let d_off = ((dy0 as usize + row) * dw as usize + dx0 as usize) * 4;
        dst[d_off..d_off + w * 4].copy_from_slice(&src[s_off..s_off + w * 4]);
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn encode_rgba_frame_owned(
    fmt: ImageFormat,
    buffer: &mut [u8],
    w: u32,
    h: u32,
    quality: u8,
    opaque: bool,
) -> Result<Vec<u8>, String> {
    match fmt {
        ImageFormat::Jpeg if opaque => encode_jpeg_rgba(buffer, w, h, quality),
        ImageFormat::Jpeg => encode_jpeg(buffer, w, h, quality),
        _ => encode_rgba_frame(fmt, buffer, w, h, quality, &mut Vec::new()),
    }
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn encode_rgba_frame(
    fmt: ImageFormat,
    buffer: &mut [u8],
    w: u32,
    h: u32,
    quality: u8,
    scratch: &mut Vec<u8>,
) -> Result<Vec<u8>, String> {
    match fmt {
        ImageFormat::Png => encode_png(buffer, w, h),
        ImageFormat::Jpeg => encode_jpeg_retained(buffer, w, h, quality, false, scratch),
        ImageFormat::Webp => encode_webp(buffer, w, h),
        ImageFormat::Rgba => {
            let mut out = Vec::with_capacity(8 + buffer.len());
            out.extend_from_slice(&w.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());
            out.extend_from_slice(buffer);
            Ok(out)
        }
    }
}

/// Wasm replay interface with one session resource cache per instance.
/// Raster and PDF failures return empty bytes; diagnostics are available via `lastRasterizeInfo`.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
#[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen)]
#[derive(Default)]
pub struct SceneRasterizer {
    store: RefCell<ResourceStore>,
    last_error: RefCell<String>,
    last_stats: RefCell<ReplayStats>,
    retained: RefCell<Option<RetainedFrame>>,
    scratch: RefCell<Vec<u8>>,
    renderer: RefCell<Option<CachedRenderer>>,
}

// Manual RefUnwindSafe is valid in single-threaded Wasm: unwinding drops
// RefCell guards. A raster panic discards renderer state but keeps resources.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl RefUnwindSafe for SceneRasterizer {}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
impl SceneRasterizer {
    /// Record a scene once and retain its resources until its bands are dropped.
    fn start_bands(&self, scene: &[u8]) -> Result<SceneRasterBands, String> {
        let (width, height) = frame_dimensions(scene)?;
        if width == 0 || height == 0 {
            return Err("scene dimensions must be nonzero".to_string());
        }
        if width > MAX_BANDED_SCENE_DIMENSION || height > MAX_BANDED_SCENE_DIMENSION {
            return Err(format!(
                "scene dimensions {}x{} exceed band rasterizer limit of {} pixels per axis",
                width, height, MAX_BANDED_SCENE_DIMENSION
            ));
        }
        let width = u16::try_from(width)
            .map_err(|_| "scene width exceeds band rasterizer limit".to_string())?;
        let height = u16::try_from(height)
            .map_err(|_| "scene height exceeds band rasterizer limit".to_string())?;
        let mut replay = Ok(ReplayStats::default());
        let store = self.store.borrow();
        let render = anyrender_vello_cpu::VelloCpuImageRenderer::new(width.into(), height.into())
            .prepare(|painter| replay = replay_into(scene, &store, painter));
        *self.last_stats.borrow_mut() = replay?;
        drop(store);
        Ok(SceneRasterBands {
            render,
            width,
            height,
            next_row: 0,
        })
    }

    fn encode_banded(
        &self,
        scene: &[u8],
        format: ImageFormat,
        quality: u8,
        encoded_limit: Option<usize>,
    ) -> Result<Vec<u8>, String> {
        let mut bytes = Vec::new();
        match format {
            ImageFormat::Png => return self.encode_banded_png(scene, encoded_limit),
            ImageFormat::Jpeg => {
                let mut stream = self.start_jpeg(scene, quality)?;
                while !stream.done {
                    append_encoded_chunk(
                        &mut bytes,
                        stream.next_chunk()?,
                        encoded_limit,
                        &stream.bands,
                    )?;
                }
            }
            ImageFormat::Webp | ImageFormat::Rgba => unreachable!("not a banded format"),
        }
        Ok(bytes)
    }

    fn encode_banded_png(
        &self,
        scene: &[u8],
        encoded_limit: Option<usize>,
    ) -> Result<Vec<u8>, String> {
        let fast_stream = self.start_png(scene)?;
        let width = fast_stream.bands.width;
        let height = fast_stream.bands.height;
        let (stored_png_len, stored_threshold) = stored_png_sizes(width, height)?;

        let fast = collect_png_stream(fast_stream, encoded_limit);
        // A frame that compressed worse than its stored form, or that hit the encoded limit, is
        // re-encoded uncompressed.
        let use_stored = match &fast {
            Ok((_, compressed_len)) => *compressed_len > stored_threshold,
            Err(error) if error.starts_with("encoded-limit:") => true,
            Err(error) => return Err(error.clone()),
        };
        if !use_stored {
            return fast.map(|(bytes, _)| bytes);
        }
        if let Some(limit) = encoded_limit {
            if stored_png_len > limit {
                return Err(encoded_limit_error(width, height, stored_png_len, limit));
            }
        }
        let stored_stream = self.start_png_with_storage(scene, true)?;
        collect_png_stream(stored_stream, encoded_limit).map(|(bytes, _)| bytes)
    }
}

/// The stored (uncompressed) PNG's encoded length, and the compressed length it must beat.
#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn stored_png_sizes(width: u16, height: u16) -> Result<(usize, usize), String> {
    let raw_len = (usize::from(width) * 4 + 1)
        .checked_mul(usize::from(height))
        .ok_or("PNG scanlines exceed addressable memory")?;
    let threshold =
        fdeflate::StoredOnlyCompressor::<std::io::Cursor<Vec<u8>>>::compressed_size(raw_len);
    let block_overhead = raw_len
        .div_ceil(u16::MAX as usize)
        .checked_mul(5)
        .ok_or("PNG compressed data exceeds addressable memory")?;
    let data_len = raw_len
        .checked_add(block_overhead)
        .and_then(|size| size.checked_add(6))
        .ok_or("PNG compressed data exceeds addressable memory")?;
    let png_len = PNG_FIXED_BYTES
        .checked_add(data_len)
        .ok_or("PNG compressed data exceeds addressable memory")?;
    Ok((png_len, threshold))
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn collect_png_stream(
    mut stream: ScenePngStream,
    encoded_limit: Option<usize>,
) -> Result<(Vec<u8>, usize), String> {
    let mut bytes = Vec::new();
    while !stream.done {
        append_encoded_chunk(
            &mut bytes,
            stream.next_chunk()?,
            encoded_limit,
            &stream.bands,
        )?;
    }
    let data_len = patch_png_idat_length(&mut bytes)?;
    Ok((bytes, data_len))
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn encoded_limit_error(width: u16, height: u16, size: usize, limit: usize) -> String {
    format!(
        "encoded-limit: screenshot {width}x{height} encoded {size} bytes, exceeding limit {limit} bytes; use a clip, JPEG, or lower quality"
    )
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
fn append_encoded_chunk(
    bytes: &mut Vec<u8>,
    chunk: Vec<u8>,
    limit: Option<usize>,
    bands: &SceneRasterBands,
) -> Result<(), String> {
    let size = bytes.len().saturating_add(chunk.len());
    if let Some(limit) = limit {
        if size > limit {
            return Err(encoded_limit_error(bands.width, bands.height, size, limit));
        }
        if bytes.capacity() < size {
            let capacity = size.max(bytes.capacity().saturating_mul(2)).min(limit);
            bytes.reserve_exact(capacity - bytes.len());
        }
    }
    bytes.extend(chunk);
    Ok(())
}

#[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
#[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen)]
impl SceneRasterizer {
    /// Create a rasterizer with an empty resource store and no retained frame.
    #[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen(constructor))]
    pub fn new() -> SceneRasterizer {
        SceneRasterizer::default()
    }

    /// Start a JPEG capture without retaining a full-frame pixel buffer.
    #[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen(js_name = "startJpeg"))]
    pub fn start_jpeg(&self, scene: &[u8], quality: u8) -> Result<SceneJpegStream, String> {
        Ok(SceneJpegStream {
            bands: self.start_bands(scene)?,
            quality,
            row_count: 0,
            done: false,
            poisoned: false,
        })
    }

    fn start_png(&self, scene: &[u8]) -> Result<ScenePngStream, String> {
        self.start_png_with_storage(scene, false)
    }

    fn start_png_with_storage(&self, scene: &[u8], stored: bool) -> Result<ScenePngStream, String> {
        let bands = self.start_bands(scene)?;
        let stride = usize::from(bands.width) * 4;
        let raw_len = (stride + 1)
            .checked_mul(usize::from(bands.height))
            .ok_or("PNG scanlines exceed addressable memory")?;
        let mut output = Vec::new();
        let compressor = if stored {
            output.extend_from_slice(&[0x78, 0x01]);
            PngCompressor::Stored(StoredPng {
                remaining: raw_len,
                block_remaining: 0,
                adler_a: 1,
                adler_b: 0,
            })
        } else {
            PngCompressor::Fast(Some(Box::new(
                crate::paint::png_fast::FastZlibCompressor::new(&mut output),
            )))
        };
        let mut prefix = Vec::with_capacity(41);
        crate::paint::png_fast::write_png_header(
            &mut prefix,
            u32::from(bands.width),
            u32::from(bands.height),
        );
        prefix.extend_from_slice(&0u32.to_be_bytes());
        prefix.extend_from_slice(b"IDAT");
        let mut crc = crc32fast::Hasher::new();
        crc.update(b"IDAT");
        Ok(ScenePngStream {
            bands,
            compressor,
            output,
            previous: vec![0; stride],
            filtered: vec![0; stride + 1],
            crc,
            prefix,
            done: false,
            poisoned: false,
        })
    }

    /// Scan a framed scene for resources the store can't satisfy.
    /// Returns [count u32] + count × { kind u8, hash u64 (LE) }.
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host"))]
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "missingResources")
    )]
    pub fn missing_resources(&self, scene: &[u8]) -> Vec<u8> {
        let _ks_span =
            tracing::info_span!("wasm.missing_resources", scene_bytes = scene.len()).entered();
        let store = self.store.borrow();
        missing_resources(&store, scene)
    }

    /// Ingest a PageScript render_rbi_resources reply. Returns the
    /// number of entries stored; asset-refs land in the pending
    /// list instead (see pendingFontAssets).
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "putResources")
    )]
    pub fn put_resources(&self, batch: &[u8]) -> u32 {
        self.store.borrow_mut().put_batch(batch)
    }

    /// Drop every cached font and image. Batch entries are stored under the hash the page
    /// reports, so the host calls this when the document that supplies them changes.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "resetResources")
    )]
    pub fn reset_resources(&self) {
        let mut store = self.store.borrow_mut();
        let asset_fonts = std::mem::take(&mut store.asset_fonts);
        *store = ResourceStore {
            asset_fonts,
            ..ResourceStore::default()
        };
        drop(store);
        let mut renderer = self.renderer.borrow_mut();
        if let Some(cached) = renderer.as_mut() {
            cached.inline_cache.clear();
            cached.renderer.clear_image_cache();
        }
    }

    /// Engine-store image keys awaiting putImageBytes, as decimal
    /// strings (a u64 doesn't survive a JS number). Format-3 refs
    /// land here instead of being stored — see IMAGE_FORMAT_ENGINE_REF.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "pendingImages")
    )]
    pub fn pending_images(&self) -> Vec<String> {
        self.store
            .borrow()
            .pending_images
            .keys()
            .map(|k| k.to_string())
            .collect()
    }

    /// Retire an engine-store image key whose payload is no longer available.
    /// Later missing-resource scans skip it; absent images paint as a no-op.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "abandonImage")
    )]
    pub fn abandon_image(&self, key: &str) -> u32 {
        let Ok(parsed) = key.parse::<u64>() else {
            return 0;
        };
        let mut store = self.store.borrow_mut();
        let removed = store.abandon_image_key(parsed);
        drop(store);
        u32::from(removed)
    }

    /// Supply the payload for one engine-store image ref. Returns 1 on
    /// a successful decode, 0 for an unknown key or undecodable bytes.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "putImageBytes")
    )]
    pub fn put_image_bytes(&self, key: &str, bytes: &[u8]) -> u32 {
        let Ok(parsed) = key.parse::<u64>() else {
            return 0;
        };
        self.store.borrow_mut().put_image_bytes(parsed, bytes)
    }

    /// JSON array of { hash: "<u64 as decimal string>", path }
    /// entries for font asset-refs awaiting putFontAsset.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "pendingFontAssets")
    )]
    pub fn pending_font_assets(&self) -> String {
        let store = self.store.borrow();
        let mut out = String::from("[");
        for (i, (hash, path)) in store.pending_assets.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            // Serializing a Rust string to an in-memory JSON string is infallible.
            let json_path =
                serde_json::to_string(path).expect("serializing a font asset path cannot fail");
            out.push_str(&format!("{{\"hash\":\"{}\",\"path\":{}}}", hash, json_path));
        }
        out.push(']');
        out
    }

    /// Register a fetched font asset file (post-fetch bytes; woff2
    /// is decompressed here). `path` matches pending asset-refs —
    /// see ResourceStore::put_font_asset for why path, not hash.
    #[cfg(any(feature = "scene-rasterizer-wasm", feature = "native-host", test))]
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "putFontAsset")
    )]
    pub fn put_font_asset(&self, path: &str, bytes: &[u8]) -> u32 {
        self.store.borrow_mut().put_font_asset(path, bytes)
    }

    /// Rasterize a framed scene to an encoded image. Empty Vec on
    /// failure — read lastError for the reason. Format string and
    /// quality clamp semantics match screenshot.rs encoders.
    #[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen(js_name = "rasterize"))]
    pub fn rasterize(
        &self,
        scene: &[u8],
        format: &str,
        quality: u8,
        omit_background: bool,
    ) -> Vec<u8> {
        self.rasterize_inner(scene, format, quality, omit_background, None, None)
    }

    /// Rasterize PNG or JPEG with a limit on encoded output bytes.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "rasterizeLimited")
    )]
    pub fn rasterize_limited(
        &self,
        scene: &[u8],
        format: &str,
        quality: u8,
        omit_background: bool,
        limit: u32,
    ) -> Vec<u8> {
        self.rasterize_inner(
            scene,
            format,
            quality,
            omit_background,
            None,
            Some(limit as usize),
        )
    }

    /// Rasterize a full frame and retain its RGBA under `key` for later partial updates.
    /// Only one base is kept per instance; oversized frames are returned but not retained.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "rasterizeAndRetain")
    )]
    pub fn rasterize_and_retain(
        &self,
        scene: &[u8],
        format: &str,
        quality: u8,
        omit_background: bool,
        key: &str,
        encoded_limit: u32,
    ) -> Vec<u8> {
        self.rasterize_inner(
            scene,
            format,
            quality,
            omit_background,
            Some(key),
            Some(encoded_limit as usize),
        )
    }

    fn rasterize_inner(
        &self,
        scene: &[u8],
        format: &str,
        quality: u8,
        omit_background: bool,
        retain_key: Option<&str>,
        encoded_limit: Option<usize>,
    ) -> Vec<u8> {
        let _ks_span =
            tracing::info_span!("wasm.rasterize", scene_bytes = scene.len(), format).entered();
        let fmt = ImageFormat::from_str(format);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if retain_key.is_none() && matches!(fmt, ImageFormat::Png | ImageFormat::Jpeg) {
                // Banding re-walks the scene once per band, so it only pays off for a frame that
                // cannot be retained whole. Smaller frames keep one replay and the retained slot.
                let (width, height) = frame_dimensions(scene)?;
                if needs_banded_raster(width, height) {
                    return self.encode_banded(scene, fmt, quality, encoded_limit);
                }
            }
            if retain_key.is_none()
                && encoded_limit.is_some()
                && !matches!(
                    fmt,
                    ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Webp
                )
            {
                return Err("encoded size limit requires PNG or JPEG".to_string());
            }
            let store = self.store.borrow();
            let (mut buffer, w, h, stats) = {
                let _sp = tracing::info_span!("wasm.rasterize.replay").entered();
                let buffer = std::mem::take(&mut *self.scratch.borrow_mut());
                replay_to_rgba_with(scene, &store, &mut self.renderer.borrow_mut(), buffer)?
            };
            drop(store);
            *self.last_stats.borrow_mut() = stats;
            let _ = omit_background;
            match retain_key {
                Some(key) if (w as usize) * (h as usize) <= MAX_RETAINED_PIXELS => {
                    let mut slot = self.retained.borrow_mut();
                    let mut dirty = None;
                    let frame = match slot.as_mut() {
                        Some(f) => {
                            f.key.clear();
                            if matches!(fmt, ImageFormat::Jpeg)
                                && f.jpeg.as_ref().is_some_and(|c| c.matches(w, h, quality))
                            {
                                dirty = Some(changed_rows(&f.buf, &buffer, w));
                            }
                            let prev = std::mem::replace(&mut f.buf, buffer);
                            *self.scratch.borrow_mut() = prev;
                            f.w = w;
                            f.h = h;
                            f.opaque = stats.opaque;
                            f
                        }
                        None => slot.insert(RetainedFrame {
                            key: String::new(),
                            buf: buffer,
                            w,
                            h,
                            opaque: stats.opaque,
                            jpeg: None,
                            dirty: (0, 0),
                            history: Vec::new(),
                        }),
                    };
                    let bytes = {
                        let _sp = tracing::info_span!("wasm.rasterize.encode", format).entered();
                        frame.encode(fmt, quality, dirty, &mut self.scratch.borrow_mut())?
                    };
                    if let Some(limit) = encoded_limit {
                        if bytes.len() > limit {
                            return Err(encoded_limit_error(
                                w as u16,
                                h as u16,
                                bytes.len(),
                                limit,
                            ));
                        }
                    }
                    frame.key.push_str(key);
                    Ok(bytes)
                }
                over_cap => {
                    if over_cap.is_some() {
                        if let Some(f) = self.retained.borrow_mut().as_mut() {
                            f.key.clear();
                        }
                    }
                    let _sp = tracing::info_span!("wasm.rasterize.encode", format).entered();
                    let bytes =
                        encode_rgba_frame_owned(fmt, &mut buffer, w, h, quality, stats.opaque)?;
                    if (w as usize) * (h as usize) <= MAX_RETAINED_PIXELS {
                        *self.scratch.borrow_mut() = buffer;
                    }
                    match encoded_limit {
                        Some(limit) if bytes.len() > limit => {
                            Err(encoded_limit_error(w as u16, h as u16, bytes.len(), limit))
                        }
                        _ => Ok(bytes),
                    }
                }
            }
        }));
        match result {
            Ok(Ok(bytes)) => {
                self.last_error.borrow_mut().clear();
                bytes
            }
            Ok(Err(e)) => {
                *self.last_error.borrow_mut() = e;
                Vec::new()
            }
            Err(_) => {
                *self.last_error.borrow_mut() = "rasterize panicked".to_string();
                *self.renderer.borrow_mut() = None;
                Vec::new()
            }
        }
    }

    /// Composite a damage-rect scene at viewport-space `(dst_x, dst_y)` and encode the full frame.
    /// Requires a retained frame with the same `key`.
    /// Failures return empty bytes and set `lastRasterizeInfo`.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "rasterizePartial")
    )]
    pub fn rasterize_partial(
        &self,
        scene: &[u8],
        dst_x: i32,
        dst_y: i32,
        format: &str,
        quality: u8,
        key: &str,
    ) -> Vec<u8> {
        let _ks_span =
            tracing::info_span!("wasm.rasterize_partial", scene_bytes = scene.len(), format)
                .entered();
        let fmt = ImageFormat::from_str(format);
        self.with_retained(key, "rasterizePartial", |frame| {
            self.blit_patch(frame, scene, dst_x, dst_y)?;
            let dirty = frame.dirty;
            frame.encode(fmt, quality, Some(dirty), &mut self.scratch.borrow_mut())
        })
        .unwrap_or_default()
    }

    /// Move the retained frame's pixels by (dx, dy) for a page scroll,
    /// without encoding. The caller patches the exposed band with
    /// `blitPartial`, then ships the frame with `encodeRetained`.
    /// Returns `false` when `key` does not identify the retained frame.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "shiftRetained")
    )]
    pub fn shift_retained(&self, key: &str, dx: i32, dy: i32) -> bool {
        self.with_retained(key, "shiftRetained", |frame| frame.shift(dx, dy))
            .is_some()
    }

    /// Apply `scene` at viewport-space `(dst_x, dst_y)` without encoding.
    /// Returns `false` if `key` does not match the base or the scene cannot be replayed.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "blitPartial")
    )]
    pub fn blit_partial(&self, scene: &[u8], dst_x: i32, dst_y: i32, key: &str) -> bool {
        self.with_retained(key, "blitPartial", |frame| {
            self.blit_patch(frame, scene, dst_x, dst_y)
        })
        .is_some()
    }

    /// Encode the retained frame, re-encoding only rows changed since its
    /// last encode.
    /// Returns empty bytes when `key` is not the retained base or encoding fails.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "encodeRetained")
    )]
    pub fn encode_retained(&self, format: &str, quality: u8, key: &str) -> Vec<u8> {
        let fmt = ImageFormat::from_str(format);
        self.with_retained(key, "encodeRetained", |frame| {
            let dirty = frame.dirty;
            frame.encode(fmt, quality, Some(dirty), &mut self.scratch.borrow_mut())
        })
        .unwrap_or_default()
    }

    fn with_retained<T>(
        &self,
        key: &str,
        what: &str,
        f: impl FnOnce(&mut RetainedFrame) -> Result<T, String>,
    ) -> Option<T> {
        let mut retained = self.retained.borrow_mut();
        let result = match retained.as_mut() {
            Some(frame) if frame.key == key => {
                panic::catch_unwind(panic::AssertUnwindSafe(|| f(frame)))
            }
            _ => Ok(Err("no retained base frame for key".to_string())),
        };
        // A failed operation on a matching base clears its key so a later partial
        // cannot reuse pixels that may have been partly changed.
        if !matches!(result, Ok(Ok(_))) {
            if let Some(frame) = retained.as_mut().filter(|f| f.key == key) {
                frame.key.clear();
            }
        }
        match result {
            Ok(Ok(value)) => {
                self.last_error.borrow_mut().clear();
                Some(value)
            }
            Ok(Err(e)) => {
                *self.last_error.borrow_mut() = e;
                None
            }
            Err(_) => {
                *self.last_error.borrow_mut() = format!("{what} panicked");
                *self.renderer.borrow_mut() = None;
                None
            }
        }
    }

    fn blit_patch(
        &self,
        frame: &mut RetainedFrame,
        scene: &[u8],
        dst_x: i32,
        dst_y: i32,
    ) -> Result<(), String> {
        let (patch, pw, ph, stats) = replay_to_rgba_with(
            scene,
            &self.store.borrow(),
            &mut self.renderer.borrow_mut(),
            Vec::new(),
        )?;
        *self.last_stats.borrow_mut() = stats;
        blit_rgba(
            &mut frame.buf,
            (frame.w, frame.h),
            &patch,
            (pw, ph),
            (dst_x, dst_y),
        );
        frame.opaque &= stats.opaque;
        let h = frame.h as i32;
        frame.mark_dirty(
            dst_y.clamp(0, h) as u32,
            dst_y.saturating_add(ph as i32).clamp(0, h) as u32,
        );
        Ok(())
    }

    /// Reserve scratch-buffer capacity for a `w`-by-`h` frame before rasterizing.
    /// This does not create or replace a retained frame.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "reserveFrame")
    )]
    pub fn reserve_frame(&self, w: u32, h: u32) {
        let px = (w as usize) * (h as usize);
        if px == 0 || px > MAX_RETAINED_PIXELS {
            return;
        }
        let mut scratch = self.scratch.borrow_mut();
        scratch.clear();
        scratch.reserve(px * 4);
    }

    /// Key of the currently retained base frame ("" = none). The JS
    /// side gates its baseSeq handshake on this before opting in.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "retainedFrameKey")
    )]
    pub fn retained_frame_key(&self) -> String {
        self.retained
            .borrow()
            .as_ref()
            .map(|f| f.key.clone())
            .unwrap_or_default()
    }

    /// Union missingResources over every scene in a PDF envelope
    /// ([count u32] then per scene [len u32][framed bytes] — see
    /// DomHandle::recordPdfScenes). Same wire encoding as
    /// missingResources so the manager's split/fetch loop is shared.
    #[cfg(feature = "pdf")]
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "missingResourcesPdf")
    )]
    pub fn missing_resources_pdf(&self, envelope: &[u8]) -> Vec<u8> {
        let store = self.store.borrow();
        let mut union: Vec<(u8, u64)> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for scene in split_pdf_envelope(envelope) {
            let missing = missing_resources(&store, scene);
            if missing.len() < RESOURCE_COUNT_BYTES {
                continue;
            }
            let count = u32_le(&missing[0..RESOURCE_COUNT_BYTES]) as usize;
            let mut off = RESOURCE_COUNT_BYTES;
            for _ in 0..count {
                if off + MISSING_RESOURCE_ENTRY_BYTES > missing.len() {
                    break;
                }
                let kind = missing[off];
                let hash = u64_le(&missing[off + 1..off + MISSING_RESOURCE_ENTRY_BYTES]);
                if seen.insert((kind, hash)) {
                    union.push((kind, hash));
                }
                off += MISSING_RESOURCE_ENTRY_BYTES;
            }
        }
        encode_missing(&union)
    }

    #[cfg(feature = "pdf")]
    #[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen(js_name = "beginPdf"))]
    #[allow(clippy::too_many_arguments)]
    pub fn begin_pdf(
        &self,
        paper_width: u32,
        paper_height: u32,
        omit_background: bool,
        margin_top: u32,
        margin_right: u32,
        margin_bottom: u32,
        margin_left: u32,
    ) -> StreamingPdf {
        StreamingPdf {
            document: Some(krilla::Document::new()),
            options: PdfRenderOptions {
                paper_width,
                paper_height,
                omit_background,
                margin_top,
                margin_right,
                margin_bottom,
                margin_left,
            },
            pages: 0,
        }
    }

    #[cfg(feature = "pdf")]
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "appendPdfPage")
    )]
    pub fn append_pdf_page(&self, pdf: &mut StreamingPdf, scene: &[u8]) -> bool {
        let Some(mut document) = pdf.document.take() else {
            *self.last_error.borrow_mut() = "PDF session already closed".to_string();
            return false;
        };
        let store = self.store.borrow();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            replay_pdf_page(&mut document, &store, scene, pdf.options)
        }));
        drop(store);
        match result {
            Ok(Ok(())) => {
                pdf.document = Some(document);
                pdf.pages += 1;
                self.last_error.borrow_mut().clear();
                true
            }
            failure => {
                *self.last_error.borrow_mut() = match failure {
                    Ok(Err(error)) => error,
                    _ => "appendPdfPage panicked".to_string(),
                };
                false
            }
        }
    }

    #[cfg(feature = "pdf")]
    #[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen(js_name = "finishPdf"))]
    pub fn finish_pdf(&self, pdf: &mut StreamingPdf) -> Vec<u8> {
        let Some(document) = pdf.document.take().filter(|_| pdf.pages > 0) else {
            *self.last_error.borrow_mut() = "empty or closed PDF session".to_string();
            return Vec::new();
        };
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| document.finish())) {
            Ok(Ok(bytes)) => {
                self.last_error.borrow_mut().clear();
                bytes
            }
            Ok(Err(error)) => {
                *self.last_error.borrow_mut() = format!("krilla finish: {:?}", error);
                Vec::new()
            }
            Err(_) => {
                *self.last_error.borrow_mut() = "finishPdf panicked".to_string();
                Vec::new()
            }
        }
    }

    /// Replay a `recordPdfScenes` envelope into a Krilla document, one scene per page.
    /// Pages use a point-sized MediaBox, px-to-pt scale, and optional white fill.
    /// Margins and `render_h` set paint bounds. Failures return empty bytes; read
    /// `lastRasterizeInfo` for diagnostics.
    #[cfg(feature = "pdf")]
    #[cfg_attr(feature = "scene-rasterizer-wasm", wasm_bindgen(js_name = "renderPdf"))]
    #[allow(
        clippy::too_many_arguments,
        reason = "This wasm-bindgen export preserves the existing PageRenderer PDF ABI."
    )]
    pub fn render_pdf(
        &self,
        envelope: &[u8],
        paper_width: u32,
        paper_height: u32,
        omit_background: bool,
        margin_top: u32,
        margin_right: u32,
        margin_bottom: u32,
        margin_left: u32,
    ) -> Vec<u8> {
        let store = self.store.borrow();
        let result = panic::catch_unwind(panic::AssertUnwindSafe(|| {
            render_pdf_impl(
                &store,
                envelope,
                PdfRenderOptions {
                    paper_width,
                    paper_height,
                    omit_background,
                    margin_top,
                    margin_right,
                    margin_bottom,
                    margin_left,
                },
            )
        }));
        match result {
            Ok(Ok(bytes)) => {
                self.last_error.borrow_mut().clear();
                bytes
            }
            Ok(Err(e)) => {
                *self.last_error.borrow_mut() = e;
                Vec::new()
            }
            Err(_) => {
                *self.last_error.borrow_mut() = "renderPdf panicked".to_string();
                Vec::new()
            }
        }
    }

    /// Diagnostics for the last rasterize call: JSON with the
    /// error string (empty = ok) + degraded-frame counters.
    #[cfg_attr(
        feature = "scene-rasterizer-wasm",
        wasm_bindgen(js_name = "lastRasterizeInfo")
    )]
    pub fn last_rasterize_info(&self) -> String {
        let stats = *self.last_stats.borrow();
        format!(
            "{{\"error\":\"{}\",\"missingFonts\":{},\"missingImages\":{},\"textRuns\":{}}}",
            self.last_error.borrow().replace('"', "'"),
            stats.missing_fonts,
            stats.missing_images,
            stats.text_runs,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paint::scene_record::RecordingScene;
    use anyrender_vello_cpu::VelloCpuImageRenderer;
    use peniko::kurbo::Rect;

    const W: u32 = 160;
    const H: u32 = 120;

    fn script_ops<S: PaintScene>(scene: &mut S, font: Option<&FontData>, img: Option<&ImageData>) {
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, W as f64, H as f64),
            AntiAliasing::Enabled,
        );
        scene.fill(
            Fill::NonZero,
            Affine::translate((10.0, 10.0)),
            Color::from_rgba8(200, 30, 30, 255),
            None,
            &Rect::new(0.0, 0.0, 60.0, 40.0),
            AntiAliasing::Enabled,
        );
        let grad = peniko::Gradient::new_linear((80.0, 10.0), (140.0, 50.0)).with_stops([
            Color::from_rgba8(0, 0, 255, 255),
            Color::from_rgba8(0, 255, 0, 255),
        ]);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            &grad,
            None,
            &Rect::new(80.0, 10.0, 140.0, 50.0),
            AntiAliasing::Enabled,
        );
        scene.stroke(
            &kurbo::Stroke::new(3.0).with_caps(kurbo::Cap::Round),
            Affine::IDENTITY,
            Color::from_rgba8(10, 10, 10, 255),
            None,
            &kurbo::Line::new((10.0, 60.0), (150.0, 70.0)),
            AntiAliasing::Enabled,
        );
        scene.push_clip_layer(
            Fill::NonZero,
            Affine::IDENTITY,
            &Rect::new(20.0, 75.0, 90.0, 110.0),
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(255, 160, 0, 255),
            None,
            &kurbo::Circle::new((55.0, 92.0), 30.0),
            AntiAliasing::Enabled,
        );
        scene.pop_layer();
        scene.draw_box_shadow(
            Affine::IDENTITY,
            &kurbo::RoundedRect::from_rect(Rect::new(100.0, 80.0, 140.0, 105.0), 4.0).into(),
            Vec2::ZERO,
            0.0,
            3.0,
            Color::from_rgba8(0, 0, 0, 128),
            BoxShadowKind::OutsetUnclipped,
        );
        if let Some(font) = font {
            let glyphs = [
                AnyGlyph {
                    id: 40,
                    x: 12.0,
                    y: 55.0,
                },
                AnyGlyph {
                    id: 41,
                    x: 24.0,
                    y: 55.0,
                },
                AnyGlyph {
                    id: 42,
                    x: 36.0,
                    y: 55.0,
                },
            ];
            scene.draw_glyphs(
                font,
                16.0,
                GlyphPixelSnap::Hinted,
                &[],
                Vec2::ZERO,
                Fill::NonZero,
                Color::from_rgba8(20, 20, 120, 255),
                1.0,
                Affine::IDENTITY,
                None,
                glyphs.iter().copied(),
                AntiAliasing::Enabled,
            );
        }
        if let Some(img) = img {
            let brush = ImageBrush {
                image: img.clone(),
                sampler: image_sampler(),
            };
            scene.fill(
                Fill::NonZero,
                Affine::translate((110.0, 10.0)),
                brush.as_ref(),
                None,
                &Rect::new(0.0, 0.0, img.width as f64, img.height as f64),
                AntiAliasing::Enabled,
            );
        }
    }

    fn test_font() -> FontData {
        let bytes: &[u8] = include_bytes!("../../../engine/public/fonts/NotoSans.ttf");
        FontData::new(Blob::from(bytes.to_vec()), 0)
    }

    #[test]
    fn magic_valid_but_unparseable_face_is_refused() {
        assert!(
            !is_shapeable_face(&[0x00, 0x01, 0x00, 0x00], 0),
            "bare sfnt version, no offset table"
        );
        let mut truncated = vec![0x00, 0x01, 0x00, 0x00, 0x00, 0x10];
        truncated.extend_from_slice(&[0u8; 6]);
        assert!(
            !is_shapeable_face(&truncated, 0),
            "16 tables declared, directory absent"
        );
        let font = test_font();
        assert!(is_shapeable_face(font.data.data(), 0), "a real face passes");
    }

    fn test_image(side: u32) -> ImageData {
        let mut rgba = Vec::with_capacity((side * side * 4) as usize);
        for y in 0..side {
            for x in 0..side {
                rgba.push((x * 7 % 256) as u8);
                rgba.push((y * 11 % 256) as u8);
                rgba.push(((x + y) * 5 % 256) as u8);
                rgba.push(255);
            }
        }
        ImageData {
            data: Blob::from(rgba),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: side,
            height: side,
        }
    }

    fn direct_render(font: Option<&FontData>, img: Option<&ImageData>) -> Vec<u8> {
        let mut buffer = vec![0u8; (W as usize) * (H as usize) * 4];
        let mut renderer = VelloCpuImageRenderer::new(W, H);
        renderer.render(|scene| script_ops(scene, font, img), &mut buffer);
        buffer
    }

    fn record_scene(
        font: Option<&FontData>,
        img: Option<&ImageData>,
    ) -> (Vec<u8>, RecordingSceneDrains) {
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(W, H, 0, 0);
        script_ops(&mut rec, font, img);
        let images = rec.drain_rbi_images();
        let fonts = rec.drain_font_bytes();
        (rec.finish_framed(), RecordingSceneDrains { images, fonts })
    }

    struct RecordingSceneDrains {
        images: Vec<(u64, crate::paint::scene_record::ImageInfo)>,
        fonts: Vec<(u64, Blob<u8>, u32)>,
    }

    fn whole_frame_encoded(
        raster: &SceneRasterizer,
        scene: &[u8],
        format: &str,
        quality: u8,
    ) -> Vec<u8> {
        let store = raster.store.borrow();
        let (mut buffer, width, height, stats) =
            replay_to_rgba_with(scene, &store, &mut None, Vec::new()).unwrap();
        drop(store);
        encode_rgba_frame_owned(
            crate::paint::screenshot::ImageFormat::from_str(format),
            &mut buffer,
            width,
            height,
            quality,
            stats.opaque,
        )
        .unwrap()
    }

    /// Joins a JPEG stream's bands and checks the stream is drained.
    fn collect_jpeg_stream(raster: &SceneRasterizer, scene: &[u8], quality: u8) -> Vec<u8> {
        let mut stream = raster.start_jpeg(scene, quality).unwrap();
        let mut chunks = Vec::new();
        // The fixtures are 257px tall, so they stream three bands.
        for _ in 0..3 {
            chunks.extend(stream.next_chunk().unwrap());
        }
        assert!(stream.next_chunk().unwrap().is_empty());
        chunks
    }

    #[test]
    fn limited_band_encoding_rejects_excess_and_recovers() {
        let (scene, _) = record_scene(None, None);
        let raster = SceneRasterizer::new();
        for format in ["png", "jpeg"] {
            let expected = raster.rasterize(&scene, format, 80, false);
            let limit = u32::try_from(expected.len()).unwrap();
            assert!(!expected.is_empty());
            assert!(raster
                .rasterize_limited(&scene, format, 80, false, limit - 1)
                .is_empty());
            let info = raster.last_rasterize_info();
            assert!(info.contains(&format!("screenshot {W}x{H}")), "{info}");
            assert!(
                info.contains(&format!("limit {} bytes", limit - 1)),
                "{info}"
            );
            assert!(info.contains("clip, JPEG, or lower quality"), "{info}");
            assert_eq!(
                raster.rasterize_limited(&scene, format, 80, false, limit),
                expected
            );
        }
    }

    #[test]
    fn non_retained_bands_match_whole_frame_at_seams() {
        let (width, height) = (1280, 4000);
        let font = test_font();
        let mut scene = RecordingScene::for_replay();
        scene.set_viewport(width, height, 0, 0);
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, width as f64, height as f64),
            AntiAliasing::Enabled,
        );
        for y in [128.0, 2048.0, 3840.0] {
            scene.fill(
                peniko::Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(40, 150, 240, 180),
                None,
                &Rect::new(4.3, y - 11.2, 1200.7, y + 19.8),
                AntiAliasing::Enabled,
            );
            scene.draw_glyphs(
                &font,
                30.0,
                GlyphPixelSnap::Hinted,
                &[],
                kurbo::Vec2::ZERO,
                peniko::Fill::NonZero,
                Color::BLACK,
                1.0,
                Affine::IDENTITY,
                None,
                [AnyGlyph {
                    id: 40,
                    x: 18.0,
                    y: y as f32 + 5.0,
                }]
                .into_iter(),
                AntiAliasing::Enabled,
            );
        }
        let fonts = scene.drain_font_bytes();
        let scene = scene.finish_framed();
        let raster = SceneRasterizer::new();
        raster.store.borrow_mut().insert_font(fonts[0].0, font);
        for (format, quality) in [("png", 80), ("jpeg", 80), ("jpeg", 95)] {
            let expected = whole_frame_encoded(&raster, &scene, format, quality);
            assert_eq!(
                raster.rasterize(&scene, format, quality, false),
                expected,
                "{format} {quality}"
            );
        }
    }

    #[test]
    fn non_retained_png_decodes_full_tall_scene() {
        let (width, height) = (1280, 15_000);
        let mut scene = RecordingScene::for_replay();
        scene.set_viewport(width, height, 0, 0);
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(40, 150, 240, 255),
            None,
            &Rect::new(0.0, 0.0, width as f64, height as f64),
            AntiAliasing::Enabled,
        );
        let raster = SceneRasterizer::new();
        let bytes = raster.rasterize(&scene.finish_framed(), "png", 80, false);
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((frame.width, frame.height), (width, height));
        assert_eq!(&pixels[pixels.len() - 4..], &[40, 150, 240, 255]);
    }

    #[test]
    fn non_retained_bands_report_coordinate_limit() {
        let raster = SceneRasterizer::new();
        // Above the retained-frame cap, so the banded path is the one under test.
        for (width, height) in [(65_536, 200), (200, 65_536)] {
            let mut scene = RecordingScene::for_replay();
            scene.set_viewport(width, height, 0, 0);
            let scene = scene.finish_framed();
            for format in ["png", "jpeg"] {
                assert!(raster.rasterize(&scene, format, 80, false).is_empty());
                assert!(raster
                    .last_rasterize_info()
                    .contains("limit of 65535 pixels per axis"));
            }
        }
    }

    #[test]
    fn banded_scene_matches_full_frame_with_resources_and_seams() {
        let font = test_font();
        let image = test_image(64);
        let mut scene = RecordingScene::for_replay();
        scene.set_viewport(W, 257, 0, 0);
        script_ops(&mut scene, Some(&font), Some(&image));
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(40, 150, 240, 180),
            None,
            &Rect::new(4.3, 119.2, 135.7, 251.8),
            AntiAliasing::Enabled,
        );
        scene.draw_glyphs(
            &font,
            30.0,
            GlyphPixelSnap::Hinted,
            &[],
            kurbo::Vec2::ZERO,
            peniko::Fill::NonZero,
            Color::BLACK,
            1.0,
            Affine::IDENTITY,
            None,
            [AnyGlyph {
                id: 40,
                x: 18.0,
                y: 135.0,
            }]
            .into_iter(),
            AntiAliasing::Enabled,
        );
        let images = scene.drain_rbi_images();
        let fonts = scene.drain_font_bytes();
        let scene = scene.finish_framed();
        let raster = SceneRasterizer::new();
        {
            let mut store = raster.store.borrow_mut();
            store.insert_font(fonts[0].0, font);
            store.insert_image(images[0].0, image);
        }
        let full = raster.rasterize(&scene, "rgba", 80, false);
        assert_eq!(&full[..8], &[160, 0, 0, 0, 1, 1, 0, 0]);
        let mut bands = raster.start_bands(&scene).unwrap();
        let mut joined = Vec::new();
        for _ in 0..3 {
            joined.extend(bands.next_band());
        }
        assert!(bands.next_band().is_empty());
        assert_eq!(joined, full[8..]);
        let stride = W as usize * 4;
        assert_ne!(&joined[..stride], &joined[128 * stride..129 * stride]);
        for quality in [80, 95] {
            let expected = whole_frame_encoded(&raster, &scene, "jpeg", quality);
            assert_eq!(
                collect_jpeg_stream(&raster, &scene, quality),
                expected,
                "quality {quality}"
            );
        }
        let expected = whole_frame_encoded(&raster, &scene, "png", 80);
        let stream = raster.start_png(&scene).unwrap();
        assert!(matches!(stream.compressor, PngCompressor::Fast(_)));
        let (actual, _) = collect_png_stream(stream, None).unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn banded_png_matches_stored_fallback() {
        let (width, height) = (160u32, 257u32);
        let mut random = 0x1234_5678u32;
        let mut pixels = Vec::new();
        for _ in 0..width * height {
            for _ in 0..3 {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                pixels.push(random as u8);
            }
            pixels.push(255);
        }
        let image = ImageData {
            data: Blob::from(pixels),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: peniko::ImageAlphaType::Alpha,
            width,
            height,
        };
        let mut scene = RecordingScene::for_replay();
        scene.set_viewport(width, height, 0, 0);
        let brush = ImageBrush {
            image: image.clone(),
            sampler: image_sampler(),
        };
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            brush.as_ref(),
            None,
            &Rect::new(0.0, 0.0, width as f64, height as f64),
            AntiAliasing::Enabled,
        );
        let images = scene.drain_rbi_images();
        let scene = scene.finish_framed();
        let raster = SceneRasterizer::new();
        raster.store.borrow_mut().insert_image(images[0].0, image);
        let expected = whole_frame_encoded(&raster, &scene, "png", 80);
        let actual = raster.rasterize(&scene, "png", 80, false);
        assert_eq!(actual, expected);
    }

    #[test]
    fn banded_encoding_matches_transparent_frame() {
        let mut scene = RecordingScene::for_replay();
        scene.set_viewport(19, 257, 0, 0);
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(30, 160, 220, 127),
            None,
            &Rect::new(2.3, 119.2, 17.8, 252.8),
            AntiAliasing::Enabled,
        );
        let scene = scene.finish_framed();
        let raster = SceneRasterizer::new();
        let expected = whole_frame_encoded(&raster, &scene, "png", 80);
        let stream = raster.start_png(&scene).unwrap();
        let (actual, _) = collect_png_stream(stream, None).unwrap();
        assert_eq!(actual, expected);
        for quality in [80, 95] {
            let expected = whole_frame_encoded(&raster, &scene, "jpeg", quality);
            assert_eq!(
                collect_jpeg_stream(&raster, &scene, quality),
                expected,
                "quality {quality}"
            );
        }
    }

    #[test]
    fn banded_png_matches_stored_block_boundary() {
        let mut scene = RecordingScene::for_replay();
        scene.set_viewport(4, 3855, 0, 0);
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, 4.0, 3855.0),
            AntiAliasing::Enabled,
        );
        let scene = scene.finish_framed();
        let raster = SceneRasterizer::new();
        let expected = whole_frame_encoded(&raster, &scene, "png", 80);
        assert_eq!(raster.rasterize(&scene, "png", 80, false), expected);
    }

    #[test]
    fn failed_png_stream_cannot_be_reused() {
        let mut scene = RecordingScene::for_replay();
        scene.set_viewport(4, 10, 0, 0);
        let raster = SceneRasterizer::new();
        let mut stream = raster.start_png(&scene.finish_framed()).unwrap();
        stream.compressor = PngCompressor::Fast(None);
        assert_eq!(
            stream.next_chunk().unwrap_err(),
            "PNG compressor already finished"
        );
        assert_eq!(
            stream.next_chunk().unwrap_err(),
            "PNG stream failed and cannot be reused"
        );
    }

    #[test]
    fn panicked_png_stream_cannot_be_reused() {
        let mut scene = RecordingScene::for_replay();
        scene.set_viewport(4, 10, 0, 0);
        let raster = SceneRasterizer::new();
        let mut stream = raster.start_png(&scene.finish_framed()).unwrap();
        stream.previous.clear();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| stream.next_chunk()));
        assert!(panic.is_err());
        assert_eq!(
            stream.next_chunk().unwrap_err(),
            "PNG stream failed and cannot be reused"
        );
    }

    #[test]
    fn banded_tall_scene_matches_direct_raster() {
        let (width, height) = (8, 40_000);
        let draw = |scene: &mut anyrender_vello_cpu::VelloCpuScenePainter| {
            scene.fill(
                peniko::Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(40, 120, 210, 180),
                None,
                &Rect::new(1.0, 39_900.0, 7.0, 40_000.0),
                AntiAliasing::Enabled,
            );
        };
        let mut direct = vec![0; width as usize * height as usize * 4];
        VelloCpuImageRenderer::new(width, height).render(draw, &mut direct);
        let mut scene = RecordingScene::for_replay();
        scene.set_viewport(width, height, 0, 0);
        scene.fill(
            peniko::Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(40, 120, 210, 180),
            None,
            &Rect::new(1.0, 39_900.0, 7.0, 40_000.0),
            AntiAliasing::Enabled,
        );
        let raster = SceneRasterizer::new();
        let mut bands = raster.start_bands(&scene.finish_framed()).unwrap();
        let mut actual = Vec::new();
        loop {
            let band = bands.next_band();
            if band.is_empty() {
                break;
            }
            actual.extend(band);
        }
        assert!(direct.iter().any(|&byte| byte != 0));
        assert_eq!(actual, direct);
    }

    #[test]
    fn render_pdf_replays_envelope_into_valid_pdf() {
        let img = test_image(64);
        let (page1, drains) = record_scene(None, Some(&img));
        let (page2, _) = record_scene(None, None);
        let mut envelope = Vec::new();
        envelope.extend_from_slice(&2u32.to_le_bytes());
        for s in [&page1, &page2] {
            envelope.extend_from_slice(&(s.len() as u32).to_le_bytes());
            envelope.extend_from_slice(s);
        }
        let raster = SceneRasterizer::new();
        let missing = raster.missing_resources_pdf(&envelope);
        assert_eq!(u32_le(&missing[0..4]), 1, "webp image is missing cold");
        let (hash, info) = &drains.images[0];
        let mut store = raster.store.borrow_mut();
        put_image_batch(&mut store, *hash, info);
        drop(store);
        assert_eq!(u32_le(&raster.missing_resources_pdf(&envelope)[0..4]), 0);
        let pdf = raster.render_pdf(&envelope, 816, 1056, false, 10, 10, 10, 10);
        let mut streamed = raster.begin_pdf(816, 1056, false, 10, 10, 10, 10);
        assert!(raster.append_pdf_page(&mut streamed, &page1));
        assert!(raster.append_pdf_page(&mut streamed, &page2));
        assert_eq!(raster.finish_pdf(&mut streamed), pdf);
        assert!(pdf.len() > 500, "got {} bytes", pdf.len());
        assert_eq!(&pdf[0..5], b"%PDF-");
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("/Count 2"), "expected 2-page PDF");
    }

    /// Every stream of `pdf`, inflated where it is Flate-compressed, joined as Latin-1.
    fn inflated_pdf_streams(pdf: &[u8]) -> String {
        use std::io::Read;
        let mut out = String::new();
        let mut rest = pdf;
        while let Some(start) = rest.windows(7).position(|w| w == b"stream\n") {
            let body = &rest[start + 7..];
            let Some(end) = body.windows(9).position(|w| w == b"endstream") else {
                break;
            };
            let mut inflated = Vec::new();
            let raw = &body[..end];
            if flate2::read::ZlibDecoder::new(raw)
                .read_to_end(&mut inflated)
                .is_err()
            {
                inflated = raw.to_vec();
            }
            out.extend(inflated.iter().map(|&b| b as char));
            out.push('\n');
            rest = &body[end + 9..];
        }
        out
    }

    #[test]
    #[allow(
        clippy::single_range_in_vec_init,
        reason = "Each slice holds one range per glyph, and some runs have one glyph."
    )]
    fn pdf_text_layer_comes_from_glyph_text_not_the_reverse_cmap() {
        use skrifa::MetadataProvider;
        let font = test_font();
        let charmap = skrifa::FontRef::new(font.data.data()).unwrap().charmap();
        let gid = |c: char| charmap.map(c).unwrap().to_u32();
        let draw = |rec: &mut RecordingScene, glyphs: &[(char, f32)]| {
            rec.draw_glyphs(
                &font,
                16.0,
                GlyphPixelSnap::Hinted,
                &[],
                Vec2::ZERO,
                Fill::NonZero,
                Color::BLACK,
                1.0,
                Affine::IDENTITY,
                None,
                glyphs.iter().map(|&(c, x)| AnyGlyph {
                    id: gid(c),
                    x,
                    y: 30.0,
                }),
                AntiAliasing::Enabled,
            );
        };
        let mut rec = RecordingScene::for_pdf();
        rec.set_viewport(W, H, 0, 0);
        // One glyph shows two characters, like a ligature; the text outside its range is dropped.
        rec.glyph_text("[fi]", &[1..3]);
        draw(&mut rec, &[('Q', 10.0)]);
        // Right-to-left: drawn left to right, so the text ranges decrease.
        rec.glyph_text("XY", &[1..2, 0..1]);
        draw(&mut rec, &[('Y', 10.0), ('X', 20.0)]);
        // An RTL cluster of two glyphs, a narrow mark (drawn as I) then its base (T), maps
        // through the wider base alone.
        rec.glyph_text("STU", &[2..3, 1..2, 1..2, 0..1]);
        draw(
            &mut rec,
            &[('U', 10.0), ('I', 20.0), ('T', 20.0), ('S', 30.0)],
        );
        // Three glyphs with the base in the middle: the marks get distinct empty ranges.
        rec.glyph_text("def", &[2..3, 1..2, 1..2, 1..2, 0..1]);
        draw(
            &mut rec,
            &[
                ('f', 10.0),
                ('j', 20.0),
                ('w', 20.0),
                ('r', 20.0),
                ('d', 30.0),
            ],
        );
        // Three glyphs with the base first: both marks would get the same empty range, which
        // Krilla spans, so the cluster stays whole and its span carries the text.
        rec.glyph_text("abc", &[2..3, 1..2, 1..2, 1..2, 0..1]);
        draw(
            &mut rec,
            &[
                ('c', 10.0),
                ('m', 20.0),
                ('l', 20.0),
                ('i', 20.0),
                ('a', 30.0),
            ],
        );
        // Two clusters whose marks would meet with the same empty range: the first splits and
        // the second stays whole.
        rec.glyph_text("gh", &[1..2, 1..2, 0..1, 0..1]);
        draw(
            &mut rec,
            &[('o', 10.0), ('.', 10.0), (',', 20.0), ('p', 20.0)],
        );
        // Text for a different glyph count is ignored; the reverse cmap maps this one.
        rec.glyph_text("ZZ", &[0..1]);
        draw(&mut rec, &[('W', 10.0), ('V', 20.0)]);
        let scene = rec.finish_framed();

        let mut replay_only = RecordingScene::for_replay();
        assert!(!replay_only.wants_glyph_text());
        replay_only.set_viewport(W, H, 0, 0);
        replay_only.glyph_text("[fi]", &[1..3]);
        draw(&mut replay_only, &[('Q', 10.0)]);
        assert!(!replay_only.finish_framed().windows(2).any(|w| w == b"fi"));

        let mut store = ResourceStore::default();
        let key = font_data_key(crate::paint::scene_record::fx_hash_u64(font.data.data()), 0);
        store.insert_font(key, font.clone());
        let mut envelope = 1u32.to_le_bytes().to_vec();
        envelope.extend_from_slice(&(scene.len() as u32).to_le_bytes());
        envelope.extend_from_slice(&scene);
        let options = PdfRenderOptions {
            paper_width: W,
            paper_height: H,
            omit_background: true,
            margin_top: 0,
            margin_right: 0,
            margin_bottom: 0,
            margin_left: 0,
        };
        let streams = inflated_pdf_streams(&render_pdf_impl(&store, &envelope, options).unwrap());
        assert!(
            streams.contains("<00660069>"),
            "the Q glyph maps to \"fi\":\n{streams}"
        );
        assert!(
            streams.contains("/ReversedChars"),
            "RTL runs are marked:\n{streams}"
        );
        for (c, hex) in [('X', "0058"), ('Y', "0059"), ('W', "0057"), ('V', "0056")] {
            assert!(
                streams.contains(&format!("<{hex}>")),
                "{c} maps to itself:\n{streams}"
            );
        }
        assert!(
            !streams.contains("<005A>"),
            "mismatched text is unused:\n{streams}"
        );
        for hex in ["0053", "0054", "0055"] {
            assert!(
                streams.contains(&format!("<{hex}>")),
                "{hex} is mapped:\n{streams}"
            );
        }
        for (mark, hex) in [('I', "0049"), ('j', "006A"), ('r', "0072"), ('.', "002E")] {
            assert!(
                !streams.contains(&format!("<{hex}>")),
                "the mark {mark} maps to nothing:\n{streams}"
            );
        }
        for (base, hex) in [('w', "0065"), ('o', "0068")] {
            assert!(
                streams.contains(&format!("<{hex}>")),
                "{base} carries its cluster's text:\n{streams}"
            );
        }
        assert_eq!(
            streams.matches("/ReversedChars").count(),
            3,
            "the RTL runs with split clusters stay marked reversed:\n{streams}"
        );
        assert_eq!(
            streams.matches("/ActualText").count(),
            2,
            "only the clusters kept whole are spanned:\n{streams}"
        );
        for text in ["(b)", "(g)"] {
            assert!(
                streams.contains(&format!("/ActualText{text}")),
                "a whole cluster's span carries its text {text}:\n{streams}"
            );
        }
    }

    fn solid_scene(w: u32, h: u32, color: Color) -> Vec<u8> {
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(w, h, 0, 0);
        rec.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            color,
            None,
            &Rect::new(0.0, 0.0, w as f64, h as f64),
            AntiAliasing::Enabled,
        );
        rec.finish_framed()
    }

    #[test]
    fn kept_renderer_matches_a_fresh_one_across_frames_and_sizes() {
        let raster = SceneRasterizer::new();
        let retained = SceneRasterizer::new();
        let fresh = |scene: &[u8]| SceneRasterizer::new().rasterize(scene, "rgba", 0, false);
        let red = solid_scene(W, H, Color::from_rgba8(255, 0, 0, 128));
        let blue = solid_scene(W, H, Color::from_rgba8(0, 0, 255, 128));
        let small = solid_scene(20, 10, Color::from_rgba8(0, 255, 0, 128));
        let (image, _) = record_scene(None, Some(&test_image(2)));
        for scene in [&red, &blue, &small, &blue, &image, &image] {
            assert_eq!(raster.rasterize(scene, "rgba", 0, false), fresh(scene));
            let jpeg = retained.rasterize_and_retain(scene, "jpeg", 80, false, "warm", 0xffff_ffff);
            assert!(!jpeg.is_empty());
            let expected = SceneRasterizer::new().rasterize(scene, "jpeg", 80, false);
            assert_eq!(
                jpeg, expected,
                "retained buffer reuse changed resized/translucent pixels",
            );
        }
    }

    #[test]
    fn rasterize_partial_composites_into_retained_frame() {
        let raster = SceneRasterizer::new();
        let base = solid_scene(W, H, Color::from_rgba8(0, 0, 255, 255));
        let full = raster.rasterize_and_retain(&base, "rgba", 80, false, "k1", 0xffff_ffff);
        assert_eq!(raster.retained_frame_key(), "k1");
        assert_eq!(u32_le(&full[0..4]), W);
        let patch = solid_scene(20, 10, Color::from_rgba8(255, 0, 0, 255));
        let out = raster.rasterize_partial(&patch, 30, 40, "rgba", 80, "k1");
        assert_eq!(u32_le(&out[0..4]), W, "partial re-encodes the FULL frame");
        assert_eq!(u32_le(&out[4..8]), H);
        let px = |x: u32, y: u32| {
            let off = 8 + ((y * W + x) * 4) as usize;
            (out[off], out[off + 1], out[off + 2])
        };
        assert_eq!(px(35, 45), (255, 0, 0), "inside the patch");
        assert_eq!(px(5, 5), (0, 0, 255), "far outside untouched");
        assert_eq!(px(29, 40), (0, 0, 255), "left of the patch untouched");
        assert_eq!(px(30, 50), (0, 0, 255), "below the patch untouched");
    }

    #[test]
    fn retained_base_is_format_independent() {
        let base = solid_scene(W, H, Color::from_rgba8(0, 0, 255, 128));
        let offframe = solid_scene(8, 8, Color::from_rgba8(255, 0, 0, 255));

        let pristine = SceneRasterizer::new();
        let expected = pristine.rasterize_and_retain(&base, "rgba", 80, false, "k", 0xffff_ffff);
        assert!(
            expected[8..]
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] != 255),
            "negative control: the fixture must contain non-opaque pixels",
        );

        let raster = SceneRasterizer::new();
        let jpeg = raster.rasterize_and_retain(&base, "jpeg", 80, false, "k", 0xffff_ffff);
        assert!(!jpeg.is_empty(), "jpeg retain produced bytes");
        let after_jpeg = raster.rasterize_partial(&offframe, 10_000, 10_000, "rgba", 80, "k");
        assert_eq!(
            after_jpeg, expected,
            "a jpeg encode must leave the retained base byte-identical",
        );

        for _ in 0..3 {
            let out = raster.rasterize_partial(&offframe, 10_000, 10_000, "jpeg", 80, "k");
            assert!(!out.is_empty(), "jpeg partial produced bytes");
        }
        let after_loop = raster.rasterize_partial(&offframe, 10_000, 10_000, "rgba", 80, "k");
        assert_eq!(
            after_loop, expected,
            "repeated jpeg partials must not drift the retained base",
        );
    }

    #[test]
    fn retain_returns_the_same_bytes_as_rasterize() {
        let scene = solid_scene(W, H, Color::from_rgba8(0, 0, 255, 128));
        for fmt in ["png", "jpeg", "rgba"] {
            let plain = SceneRasterizer::new().rasterize(&scene, fmt, 80, false);
            let retained = SceneRasterizer::new().rasterize_and_retain(
                &scene,
                fmt,
                80,
                false,
                "k",
                0xffff_ffff,
            );
            assert!(!plain.is_empty(), "{fmt}: rasterize produced bytes");
            assert_eq!(retained, plain, "{fmt}: retaining changed the output");
        }
    }

    #[test]
    fn asset_font_cache_isolates_page_urls_across_reset() {
        let font = test_font();
        let make_ref_batch = |hash: u64, path: &str| {
            let name = path.as_bytes();
            let mut batch = Vec::new();
            batch.extend_from_slice(&1u32.to_le_bytes());
            batch.push(RBI_RESOURCE_KIND_FONT_DATA);
            batch.extend_from_slice(&hash.to_le_bytes());
            batch.extend_from_slice(&((name.len() + 5) as u32).to_le_bytes());
            batch.push(FONT_DATA_REF_ASSET);
            batch.extend_from_slice(&0u32.to_le_bytes());
            batch.extend_from_slice(name);
            batch
        };

        let raster = SceneRasterizer::new();
        let static_path = "/fonts/NotoSans-Regular.ttf";
        let page_url = "https://cdn.example/shared.woff2";
        assert_eq!(raster.put_font_asset(static_path, font.data.data()), 1);
        assert_eq!(raster.put_font_asset(page_url, font.data.data()), 1);
        raster.reset_resources();

        // Static engine font asset survives reset_resources and resolves immediately.
        let static_hash = font_data_key(0x1111_2222_3333_4444, 0);
        assert_eq!(
            raster.put_resources(&make_ref_batch(static_hash, static_path)),
            1
        );
        assert_eq!(raster.pending_font_assets(), "[]");

        // Page-controlled URL does not survive reset_resources and remains pending.
        let page_hash = font_data_key(0x5555_6666_7777_8888, 0);
        assert_eq!(
            raster.put_resources(&make_ref_batch(page_hash, page_url)),
            0
        );
        assert!(raster.pending_font_assets().contains(page_url));
    }

    fn block_scene(x: f64, y: f64) -> Vec<u8> {
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(W, H, 0, 0);
        let fill = |rec: &mut RecordingScene, color, rect: Rect| {
            rec.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                color,
                None,
                &rect,
                AntiAliasing::Enabled,
            )
        };
        fill(
            &mut rec,
            Color::from_rgba8(0, 0, 255, 255),
            Rect::new(0.0, 0.0, W as f64, H as f64),
        );
        fill(
            &mut rec,
            Color::from_rgba8(255, 0, 0, 255),
            Rect::new(x, y, x + 12.0, y + 7.0),
        );
        rec.finish_framed()
    }

    #[test]
    fn retained_jpeg_composites_a_transparent_patch_after_an_opaque_frame() {
        let r = SceneRasterizer::new();
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(W, H, 0, 0);
        rec.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, W as f64, H as f64),
            AntiAliasing::Enabled,
        );
        let base = r.rasterize_and_retain(
            &rec.finish_framed(),
            "rgba",
            0,
            false,
            "opaque",
            0xffff_ffff,
        );
        assert_eq!(base.len(), 8 + (W * H * 4) as usize);
        assert!(base[8..]
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| *px == [255, 255, 255, 255]));
        let mut expected = base[8..].to_vec();
        let mut patch = RecordingScene::for_replay();
        patch.set_viewport(16, 16, 0, 0);
        patch.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(0, 200, 0, 128),
            None,
            &Rect::new(0.0, 0.0, 16.0, 16.0),
            AntiAliasing::Enabled,
        );
        for y in 8..24usize {
            for x in 8..24usize {
                let offset = (y * W as usize + x) * 4;
                expected[offset..offset + 4].copy_from_slice(&[0, 100, 0, 128]);
            }
        }
        let jpeg = r.rasterize_partial(&patch.finish_framed(), 8, 8, "jpeg", 60, "opaque");
        let fresh = encode_jpeg(&mut expected.clone(), W, H, 60).unwrap();
        assert_eq!(jpeg, fresh);
        assert_eq!(
            &r.encode_retained("rgba", 0, "opaque")[8..],
            expected.as_slice()
        );
    }

    #[test]
    fn retained_jpeg_respects_group_opacity_and_destination_out() {
        for erase in [false, true] {
            let mut rec = RecordingScene::for_replay();
            rec.set_viewport(W, H, 0, 0);
            let bounds = Rect::new(0.0, 0.0, W as f64, H as f64);
            if erase {
                rec.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    Color::WHITE,
                    None,
                    &bounds,
                    AntiAliasing::Enabled,
                );
            }
            rec.push_layer(
                Fill::NonZero,
                BlendMode::new(
                    peniko::Mix::Normal,
                    if erase {
                        peniko::Compose::DestOut
                    } else {
                        peniko::Compose::SrcOver
                    },
                ),
                if erase { 1.0 } else { 0.5 },
                Affine::IDENTITY,
                &bounds,
                None,
                None,
            );
            rec.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(255, 0, 0, 255),
                None,
                &bounds,
                AntiAliasing::Enabled,
            );
            rec.pop_layer();
            let r = SceneRasterizer::new();
            let framed = rec.finish_framed();
            let rgba = r.rasterize_and_retain(&framed, "rgba", 0, false, "group", 0xffff_ffff);
            assert_eq!(rgba.len(), 8 + (W * H * 4) as usize);
            assert_eq!(rgba[11], if erase { 0 } else { 128 });
            let fresh = encode_jpeg(&mut rgba[8..].to_vec(), W, H, 60).unwrap();
            assert_eq!(
                r.rasterize_and_retain(&framed, "jpeg", 60, false, "group", 0xffff_ffff),
                fresh
            );
            assert_eq!(r.encode_retained("rgba", 0, "group"), rgba);
        }
    }

    #[test]
    fn retained_jpeg_full_frames_match_a_fresh_encode() {
        let raster = SceneRasterizer::new();
        let frames = [
            (40.0, 50.0),
            (40.0, 50.0),
            (70.0, H as f64 - 7.0),
            (10.0, 0.0),
            (40.0, 50.0),
        ];
        for quality in [80, 95] {
            for (i, &(x, y)) in frames.iter().enumerate() {
                let scene = block_scene(x, y);
                let fresh = SceneRasterizer::new().rasterize(&scene, "jpeg", quality, false);
                let out =
                    raster.rasterize_and_retain(&scene, "jpeg", quality, false, "k", 0xffff_ffff);
                assert_eq!(out, fresh, "q{quality} frame {i}: retained encode differs");
            }
        }
    }

    fn page_window(x: i32, y: i32, w: u32, h: u32) -> Vec<u8> {
        const CELL: i32 = 9;
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(w, h, 0, 0);
        for row in y / CELL..=(y + h as i32) / CELL {
            for col in x / CELL..=(x + w as i32) / CELL {
                let color =
                    Color::from_rgba8((row * 37 % 256) as u8, (col * 53 % 256) as u8, 128, 255);
                let (cx, cy) = ((col * CELL - x) as f64, (row * CELL - y) as f64);
                let cell = Rect::new(cx, cy, cx + CELL as f64, cy + CELL as f64);
                rec.fill(
                    Fill::NonZero,
                    Affine::IDENTITY,
                    color,
                    None,
                    &cell,
                    AntiAliasing::Enabled,
                );
            }
        }
        rec.finish_framed()
    }

    #[test]
    fn scroll_shift_matches_a_fresh_frame() {
        let (w, h) = (W as i32, H as i32);
        let scrolls = [
            (0, 0),
            (0, 23),
            (0, 5),
            (13, 40),
            (4, 40),
            (4, 56),
            (4, 48),
            (4, 64),
            (4, 40 + h - 1),
        ];
        for format in ["rgba", "jpeg"] {
            let raster = SceneRasterizer::new();
            raster.rasterize_and_retain(
                &page_window(0, 0, W, H),
                format,
                80,
                false,
                "k",
                0xffff_ffff,
            );
            for pair in scrolls.windows(2) {
                let ((ox, oy), (sx, sy)) = (pair[0], pair[1]);
                let (dx, dy) = (sx - ox, sy - oy);
                assert!(raster.shift_retained("k", -dx, -dy));
                if dy != 0 {
                    let top = if dy > 0 { h - dy } else { 0 };
                    let band = page_window(sx, sy + top, W, dy.unsigned_abs());
                    assert!(raster.blit_partial(&band, 0, top, "k"));
                }
                if dx != 0 {
                    let left = if dx > 0 { w - dx } else { 0 };
                    let band = page_window(sx + left, sy, dx.unsigned_abs(), H);
                    assert!(raster.blit_partial(&band, left, 0, "k"));
                }
                let out = raster.encode_retained(format, 80, "k");
                let fresh =
                    SceneRasterizer::new().rasterize(&page_window(sx, sy, W, H), format, 80, false);
                assert!(
                    out == fresh,
                    "{format} scroll ({sx},{sy}): shifted frame differs"
                );
            }
        }
    }

    #[test]
    fn rasterize_partial_requires_matching_retained_key() {
        let raster = SceneRasterizer::new();
        let patch = solid_scene(8, 8, Color::from_rgba8(255, 0, 0, 255));
        assert!(raster
            .rasterize_partial(&patch, 0, 0, "rgba", 80, "k1")
            .is_empty());
        let base = solid_scene(W, H, Color::WHITE);
        let _ = raster.rasterize_and_retain(&base, "rgba", 80, false, "k1", 0xffff_ffff);
        assert!(raster
            .rasterize_partial(&patch, 0, 0, "rgba", 80, "other")
            .is_empty());
        let _ = raster.rasterize(&base, "rgba", 80, false);
        assert_eq!(raster.retained_frame_key(), "k1");
    }

    #[test]
    fn reserve_frame_presizes_scratch_and_creates_no_base() {
        let raster = SceneRasterizer::new();
        raster.reserve_frame(W, H);
        assert_eq!(raster.retained_frame_key(), "");
        let patch = solid_scene(8, 8, Color::from_rgba8(255, 0, 0, 255));
        assert!(raster
            .rasterize_partial(&patch, 0, 0, "rgba", 80, "k1")
            .is_empty());
        let base = solid_scene(W, H, Color::from_rgba8(0, 0, 255, 255));
        let _ = raster.rasterize_and_retain(&base, "rgba", 80, false, "k1", 0xffff_ffff);
        assert_eq!(raster.retained_frame_key(), "k1");
        let out = raster.rasterize_partial(&patch, 30, 40, "rgba", 80, "k1");
        assert_eq!(u32_le(&out[0..4]), W);
        let px = |x: u32, y: u32| {
            let off = 8 + ((y * W + x) * 4) as usize;
            (out[off], out[off + 1], out[off + 2])
        };
        assert_eq!(px(35, 45), (255, 0, 0), "inside the patch");
        assert_eq!(px(5, 5), (0, 0, 255), "outside untouched");
    }

    #[test]
    fn rasterize_partial_clamps_offframe_patches() {
        let raster = SceneRasterizer::new();
        let base = solid_scene(W, H, Color::from_rgba8(0, 0, 255, 255));
        let _ = raster.rasterize_and_retain(&base, "rgba", 80, false, "k", 0xffff_ffff);
        let patch = solid_scene(20, 10, Color::from_rgba8(255, 0, 0, 255));
        let out = raster.rasterize_partial(&patch, -10, -5, "rgba", 80, "k");
        let px = |x: u32, y: u32| {
            let off = 8 + ((y * W + x) * 4) as usize;
            (out[off], out[off + 1], out[off + 2])
        };
        assert_eq!(px(0, 0), (255, 0, 0), "overlapping quadrant lands");
        assert_eq!(px(9, 4), (255, 0, 0));
        assert_eq!(px(10, 0), (0, 0, 255), "clamped at the patch edge");
        assert_eq!(px(0, 5), (0, 0, 255));
        let out2 = raster.rasterize_partial(&patch, W as i32 + 5, 0, "rgba", 80, "k");
        assert!(!out2.is_empty());
        let off00 = 8_usize;
        assert_eq!(out2[off00], 255, "prior composite persists");
        let off = 8 + ((50 * W + 50) * 4) as usize;
        assert_eq!(out2[off + 2], 255, "base pixels unchanged");
    }

    #[test]
    fn replay_matches_direct_render_no_resources() {
        let (framed, _) = record_scene(None, None);
        let store = ResourceStore::default();
        let (buf, w, h, stats) = replay_to_rgba(&framed, &store).unwrap();
        assert_eq!((w, h), (W, H));
        assert_eq!(stats.missing_fonts, 0);
        assert_eq!(stats.missing_images, 0);
        let direct = direct_render(None, None);
        assert_buffers_close(&buf, &direct, 0.001);
    }

    fn translucent_overlaps_in_fractional_clip<S: PaintScene>(scene: &mut S) {
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, W as f64, H as f64),
            AntiAliasing::Enabled,
        );
        scene.push_clip_layer(
            Fill::NonZero,
            Affine::IDENTITY,
            &Rect::new(20.5, 20.5, 100.5, 80.5),
        );
        for (rect, rgba) in [
            (Rect::new(10.0, 10.0, 110.0, 90.0), [255, 0, 0, 128]),
            (Rect::new(40.0, 30.0, 130.0, 100.0), [0, 0, 255, 128]),
        ] {
            let [r, g, b, a] = rgba;
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                Color::from_rgba8(r, g, b, a),
                None,
                &rect,
                AntiAliasing::Enabled,
            );
        }
        scene.pop_layer();
    }

    fn dest_out_layer_in_whole_pixel_clip<S: PaintScene>(scene: &mut S) {
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &Rect::new(0.0, 0.0, W as f64, H as f64),
            AntiAliasing::Enabled,
        );
        scene.push_clip_layer(
            Fill::NonZero,
            Affine::IDENTITY,
            &Rect::new(20.0, 20.0, 100.0, 80.0),
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(255, 0, 0, 255),
            None,
            &Rect::new(10.0, 10.0, 110.0, 90.0),
            AntiAliasing::Enabled,
        );
        let hole = Rect::new(40.0, 30.0, 80.0, 60.0);
        scene.push_layer(
            Fill::NonZero,
            BlendMode::new(peniko::Mix::Normal, peniko::Compose::DestOut),
            1.0,
            Affine::IDENTITY,
            &hole,
            None,
            None,
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &hole,
            AntiAliasing::Enabled,
        );
        scene.pop_layer();
        scene.pop_layer();
    }

    fn replay_diff_from_clip_layers(
        record: fn(&mut RecordingScene),
        direct: fn(&mut anyrender_vello_cpu::VelloCpuScenePainter),
    ) -> u8 {
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(W, H, 0, 0);
        record(&mut rec);
        let (replayed, _, _, _) =
            replay_to_rgba(&rec.finish_framed(), &ResourceStore::default()).unwrap();
        let mut layered = vec![0u8; (W as usize) * (H as usize) * 4];
        VelloCpuImageRenderer::new(W, H).render(direct, &mut layered);
        replayed
            .iter()
            .zip(&layered)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap()
    }

    const CLIP_ROUNDING: u8 = 1;

    #[test]
    fn a_fractional_clip_replays_as_a_clip_layer() {
        let worst = replay_diff_from_clip_layers(
            translucent_overlaps_in_fractional_clip,
            translucent_overlaps_in_fractional_clip,
        );
        assert!(worst <= CLIP_ROUNDING, "replay is off by {worst}");
    }

    #[test]
    fn a_destination_out_layer_keeps_its_clip_a_layer() {
        let worst = replay_diff_from_clip_layers(
            dest_out_layer_in_whole_pixel_clip,
            dest_out_layer_in_whole_pixel_clip,
        );
        assert!(worst <= CLIP_ROUNDING, "replay is off by {worst}");
    }

    // Two whole-pixel path clips, as CSS `clip-path` on a sharp box records them; only the
    // first holds a mask layer.
    fn mask_in_one_of_two_path_clips<S: PaintScene>(scene: &mut S) {
        let clip = |x: f64| Rect::new(x, 20.0, x + 60.0, 80.0).to_path(0.1);
        let aa = AntiAliasing::Enabled;
        let white = Rect::new(0.0, 0.0, W as f64, H as f64);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::WHITE,
            None,
            &white,
            aa,
        );
        scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &clip(10.0));
        let red = Color::from_rgba8(255, 0, 0, 255);
        scene.fill(Fill::NonZero, Affine::IDENTITY, red, None, &white, aa);
        let hole = Rect::new(30.0, 40.0, 50.0, 60.0).to_path(0.1);
        scene.push_mask_layer(Fill::NonZero, MaskMode::Alpha, Affine::IDENTITY, &hole);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::BLACK,
            None,
            &white,
            aa,
        );
        scene.pop_layer();
        scene.pop_layer();
        scene.push_clip_layer(Fill::NonZero, Affine::IDENTITY, &clip(90.0));
        let translucent = Color::from_rgba8(0, 0, 255, 128);
        for dx in [0.0, 15.0] {
            let overlap = Rect::new(95.0 + dx, 25.0, 130.0 + dx, 75.0);
            scene.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                translucent,
                None,
                &overlap,
                aa,
            );
        }
        scene.pop_layer();
    }

    #[test]
    fn a_mask_keeps_only_its_own_clip_a_layer() {
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(W, H, 0, 0);
        mask_in_one_of_two_path_clips(&mut rec);
        let scan = scan_layer_composition(&rec.finish_framed(), (W, H));
        assert_eq!(scan.clip_needs_layer, vec![true, false]);

        let worst = replay_diff_from_clip_layers(
            mask_in_one_of_two_path_clips,
            mask_in_one_of_two_path_clips,
        );
        assert!(worst <= CLIP_ROUNDING, "replay is off by {worst}");
    }

    #[test]
    fn scan_layer_composition_matches_scene_flags() {
        let font = test_font();
        let img = test_image(8);
        let (full_scene, _) = record_scene(Some(&font), Some(&img));
        let mut mask_rec = RecordingScene::for_replay();
        mask_rec.set_viewport(W, H, 0, 0);
        mask_in_one_of_two_path_clips(&mut mask_rec);
        let mask_scene = mask_rec.finish_framed();

        for scene in [&full_scene, &mask_scene] {
            let fast = scan_layer_composition(scene, (W, H));
            let header = scene_decode::parse_header(scene).unwrap();
            let flags = scene_decode::peek_scene_meta(scene, &header)
                .expect("v19 scene should emit TAG_SCENE_META");
            use crate::paint::scene_record::{
                SCENE_FLAG_HAS_FILTER, SCENE_FLAG_HAS_NON_SOURCE_OVER, SCENE_FLAG_OPAQUE_BG,
                SCENE_FLAG_UNBALANCED,
            };
            assert_eq!(flags & SCENE_FLAG_HAS_FILTER != 0, fast.has_filter);
            assert_eq!(
                flags & SCENE_FLAG_HAS_NON_SOURCE_OVER != 0,
                fast.non_source_over
            );
            assert_eq!(flags & SCENE_FLAG_UNBALANCED != 0, fast.unbalanced);
            assert_eq!(flags & SCENE_FLAG_OPAQUE_BG != 0, fast.opaque_background);
        }
        assert_eq!(
            scan_layer_composition(&mask_scene, (W, H)).clip_needs_layer,
            vec![true, false]
        );

        // Two consecutive same-color text runs: the second reuses `PAINT_SAME_AS_PREV`,
        // which the pre-scan must skip and resolve without error.
        let mut text_rec = RecordingScene::new();
        text_rec.set_viewport(W, H, 0, 0);
        let red = Color::from_rgba8(255, 0, 0, 255);
        for y in [20.0, 60.0] {
            text_rec.draw_glyphs(
                &font,
                16.0,
                GlyphPixelSnap::Hinted,
                &[],
                Vec2::ZERO,
                Fill::NonZero,
                red,
                1.0,
                Affine::IDENTITY,
                None,
                [AnyGlyph {
                    id: 0x2C,
                    x: 4.0,
                    y,
                }]
                .into_iter(),
                AntiAliasing::Enabled,
            );
        }
        let text_scene = text_rec.finish_framed();
        let mut stats = scene_decode::StatsVisitor::default();
        scene_decode::decode(&text_scene, &mut stats).unwrap();
        assert_eq!(stats.text_run, 2, "both runs must encode as text runs");
        let (scan, res) = scene_decode::scan_composition_ops(
            &text_scene,
            |_| false,
            |compose| compose_from_u8(compose) != peniko::Compose::SrcOver,
        );
        assert!(
            res.is_ok(),
            "same-color text runs must scan cleanly: {res:?}"
        );
        assert!(!scan.unbalanced);
    }

    #[test]
    fn replay_matches_direct_render_with_font_and_inline_image() {
        let font = test_font();
        let img = test_image(16);
        let (framed, _) = record_scene(Some(&font), Some(&img));
        let mut store = ResourceStore::default();
        let key = font_data_key(crate::paint::scene_record::fx_hash_u64(font.data.data()), 0);
        store.insert_font(key, font.clone());
        let (buf, _, _, stats) = replay_to_rgba(&framed, &store).unwrap();
        assert_eq!(stats.missing_fonts, 0);
        assert_eq!(stats.missing_images, 0);
        assert_eq!(stats.text_runs, 0);
        let direct = direct_render(Some(&font), Some(&img));
        assert_buffers_close(&buf, &direct, 0.001);
    }

    fn uniform_image(side: u32, rgba: [u8; 4]) -> ImageData {
        ImageData {
            data: Blob::from(rgba.repeat((side * side) as usize)),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: side,
            height: side,
        }
    }

    fn scaled_image_fill<S: PaintScene>(scene: &mut S, img: &ImageData) {
        let brush = ImageBrush {
            image: img.clone(),
            sampler: image_sampler(),
        };
        scene.fill(
            Fill::NonZero,
            Affine::translate((10.3, 7.6)) * Affine::scale_non_uniform(0.84, 1.7),
            brush.as_ref(),
            None,
            &Rect::new(0.0, 0.0, img.width as f64, img.height as f64),
            AntiAliasing::Enabled,
        );
    }

    #[test]
    fn solid_color_image_replays_identical_to_the_image_brush() {
        let (inline_side, store_side) = (16, 64);
        for side in [inline_side, store_side] {
            let img = uniform_image(side, [200, 30, 90, 255]);
            assert!(opaque_solid_color(&img).is_some());
            let mut direct = vec![0u8; (W * H * 4) as usize];
            VelloCpuImageRenderer::new(W, H)
                .render(|scene| scaled_image_fill(scene, &img), &mut direct);
            let mut rec = RecordingScene::for_replay();
            rec.set_viewport(W, H, 0, 0);
            scaled_image_fill(&mut rec, &img);
            let images = rec.drain_rbi_images();
            let framed = rec.finish_framed();
            let mut store = ResourceStore::default();
            for (hash, info) in &images {
                put_image_batch(&mut store, *hash, info);
            }
            assert_eq!(store.solid_images.len(), images.len());
            let (buf, _, _, stats) = replay_to_rgba(&framed, &store).unwrap();
            assert_eq!(stats.missing_images, 0);
            assert!(
                buf == direct,
                "{side} px solid image diverged from the image brush"
            );
        }
        assert!(opaque_solid_color(&uniform_image(4, [200, 30, 90, 254])).is_none());
        assert!(opaque_solid_color(&test_image(4)).is_none());
    }

    fn oblique_ops<S: PaintScene>(scene: &mut S, font: &FontData, skew: Option<Affine>) {
        let glyphs = [
            AnyGlyph {
                id: 0x2C,
                x: 10.0,
                y: 60.0,
            },
            AnyGlyph {
                id: 0x2D,
                x: 40.0,
                y: 60.0,
            },
            AnyGlyph {
                id: 0x2E,
                x: 70.0,
                y: 60.0,
            },
        ];
        scene.draw_glyphs(
            font,
            48.0,
            GlyphPixelSnap::Hinted,
            &[],
            Vec2::ZERO,
            Fill::NonZero,
            Color::from_rgba8(0, 0, 0, 255),
            1.0,
            Affine::IDENTITY,
            skew,
            glyphs.iter().copied(),
            AntiAliasing::Enabled,
        );
    }

    fn oblique_direct(font: &FontData, skew: Option<Affine>) -> Vec<u8> {
        let mut buffer = vec![0u8; (W as usize) * (H as usize) * 4];
        let mut renderer = VelloCpuImageRenderer::new(W, H);
        renderer.render(|scene| oblique_ops(scene, font, skew), &mut buffer);
        buffer
    }

    fn oblique_replayed(font: &FontData, skew: Option<Affine>) -> Vec<u8> {
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(W, H, 0, 0);
        oblique_ops(&mut rec, font, skew);
        let framed = rec.finish_framed();
        let mut store = ResourceStore::default();
        let key = font_data_key(crate::paint::scene_record::fx_hash_u64(font.data.data()), 0);
        store.insert_font(key, font.clone());
        let (buf, _, _, _) = replay_to_rgba(&framed, &store).unwrap();
        buf
    }

    fn lean(buf: &[u8]) -> f64 {
        let band = |y0: u32, y1: u32| -> Option<f64> {
            let mut sum = 0.0;
            let mut n = 0.0;
            for y in y0..y1 {
                for x in 0..W {
                    let a = buf[((y * W + x) * 4 + 3) as usize];
                    if a > 64 {
                        sum += x as f64;
                        n += 1.0;
                    }
                }
            }
            if n > 0.0 {
                Some(sum / n)
            } else {
                None
            }
        };
        let top = band(26, 38).expect("no ink in the top band");
        let bottom = band(48, 60).expect("no ink in the bottom band");
        top - bottom
    }

    #[test]
    fn a_synthetic_oblique_run_replays_the_way_it_renders() {
        let font = test_font();
        let skew = Some(Affine::skew(-14f64.to_radians().tan(), 0.0));

        let direct = oblique_direct(&font, skew);
        let replayed = oblique_replayed(&font, skew);

        let direct_lean = lean(&direct);
        assert!(
            direct_lean > 0.0,
            "the reference render leans left ({direct_lean:.2}); the skew convention \
             changed and this test is measuring the wrong thing"
        );
        let replay_lean = lean(&replayed);
        assert!(
            replay_lean > 0.0,
            "replayed italic leans LEFT ({replay_lean:.2}) where the painter leans \
             right ({direct_lean:.2}) — a glyph-space shear applied in device space"
        );
        assert_buffers_close(&replayed, &direct, 0.001);
    }

    #[test]
    fn an_upright_run_replays_identically() {
        let font = test_font();
        assert_buffers_close(
            &oblique_replayed(&font, None),
            &oblique_direct(&font, None),
            0.001,
        );
    }

    #[test]
    fn missing_scan_rejects_a_truncated_inline_image_after_a_valid_ref() {
        let (mut framed, _) = record_scene(None, Some(&test_image(2)));
        let header = scene_decode::parse_header(&framed).unwrap();
        let off = header.resource_offset as usize;
        let mut reference = 42u64.to_le_bytes().to_vec();
        reference.extend_from_slice(&1u32.to_le_bytes());
        reference.extend_from_slice(&1u32.to_le_bytes());
        reference.extend_from_slice(&[0, 1, 0, 0]);
        reference.extend_from_slice(&0u32.to_le_bytes());
        framed.splice(off + 4..off + 4, reference);
        framed[off..off + 4].copy_from_slice(&2u32.to_le_bytes());

        let store = ResourceStore::default();
        let mut expected = vec![1, 0, 0, 0, RBI_RESOURCE_KIND_IMAGE];
        expected.extend_from_slice(&42u64.to_le_bytes());
        assert_eq!(missing_resources(&store, &framed), expected);

        framed.pop();
        assert_eq!(missing_resources(&store, &framed), vec![0; 4]);
    }

    #[test]
    fn missing_then_put_resolves_webp_image_and_font() {
        let font = test_font();
        let img = test_image(64);
        let (framed, drains) = record_scene(Some(&font), Some(&img));
        let mut store = ResourceStore::default();

        let missing = missing_resources(&store, &framed);
        let count = u32_le(&missing[0..4]);
        assert_eq!(count, 2, "expect 1 font + 1 webp image missing");

        let mut batch = Vec::new();
        batch.extend_from_slice(&2u32.to_le_bytes());
        let (img_hash, info) = &drains.images[0];
        batch.push(RBI_RESOURCE_KIND_IMAGE);
        batch.extend_from_slice(&img_hash.to_le_bytes());
        batch.extend_from_slice(&((info.wire_bytes.data().len() + 9) as u32).to_le_bytes());
        batch.extend_from_slice(&info.width.to_le_bytes());
        batch.extend_from_slice(&info.height.to_le_bytes());
        batch.push(info.format);
        batch.extend_from_slice(info.wire_bytes.data());
        let (font_hash, blob, idx) = &drains.fonts[0];
        batch.push(RBI_RESOURCE_KIND_FONT_DATA);
        batch.extend_from_slice(&font_hash.to_le_bytes());
        batch.extend_from_slice(&((blob.data().len() + 5) as u32).to_le_bytes());
        batch.push(FONT_DATA_REF_BLOB);
        batch.extend_from_slice(&idx.to_le_bytes());
        batch.extend_from_slice(blob.data());
        assert_eq!(store.put_batch(&batch), 2);

        let missing_after = missing_resources(&store, &framed);
        assert_eq!(u32_le(&missing_after[0..4]), 0);

        let (buf, _, _, stats) = replay_to_rgba(&framed, &store).unwrap();
        assert_eq!(stats.missing_fonts, 0);
        assert_eq!(stats.missing_images, 0);
        let direct = direct_render(Some(&font), Some(&img));
        assert_buffers_close(&buf, &direct, 0.001);
    }

    #[test]
    fn unusable_font_blob_is_refused_and_stops_the_ask_loop() {
        let font = test_font();
        let (framed, drains) = record_scene(Some(&font), None);
        let mut store = ResourceStore::default();
        assert_eq!(u32_le(&missing_resources(&store, &framed)[0..4]), 1);

        let (font_hash, _, idx) = &drains.fonts[0];
        let body = b"wOF2\xde\xad\xbe\xef not a font at all";
        let mut batch = Vec::new();
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.push(RBI_RESOURCE_KIND_FONT_DATA);
        batch.extend_from_slice(&font_hash.to_le_bytes());
        batch.extend_from_slice(&((body.len() + 5) as u32).to_le_bytes());
        batch.push(FONT_DATA_REF_BLOB);
        batch.extend_from_slice(&idx.to_le_bytes());
        batch.extend_from_slice(body);

        assert_eq!(
            store.put_batch(&batch),
            0,
            "an unusable face stores nothing"
        );
        assert!(!store.fonts.contains_key(font_hash));
        assert!(store.broken_fonts.contains(font_hash));
        assert_eq!(u32_le(&missing_resources(&store, &framed)[0..4]), 0);
        let (_, _, _, stats) = replay_to_rgba(&framed, &store).unwrap();
        assert_eq!(stats.missing_fonts, 1);
    }

    #[test]
    fn unusable_font_asset_is_refused_and_clears_the_pending_entry() {
        let font = test_font();
        let (framed, drains) = record_scene(Some(&font), None);
        let mut store = ResourceStore::default();
        let (font_hash, _, idx) = &drains.fonts[0];

        let path = "/fonts/NotAFace.ttf";
        let mut body = vec![FONT_DATA_REF_ASSET];
        body.extend_from_slice(&idx.to_le_bytes());
        body.extend_from_slice(path.as_bytes());
        let mut batch = Vec::new();
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.push(RBI_RESOURCE_KIND_FONT_DATA);
        batch.extend_from_slice(&font_hash.to_le_bytes());
        batch.extend_from_slice(&(body.len() as u32).to_le_bytes());
        batch.extend_from_slice(&body);
        store.put_batch(&batch);
        assert_eq!(
            store.pending_assets.get(font_hash).map(String::as_str),
            Some(path)
        );

        assert_eq!(store.put_font_asset(path, b"OTTO not a real face"), 0);
        assert!(store.broken_fonts.contains(font_hash));
        assert!(!store.pending_assets.contains_key(font_hash));
        assert!(!store.fonts.contains_key(font_hash));
        assert_eq!(u32_le(&missing_resources(&store, &framed)[0..4]), 0);
    }

    // The renderer reports a url-ref whose pull returned nothing as empty bytes; the next
    // scan must not ask for it again, or every render re-fetches the page-chosen URL.
    #[test]
    fn font_url_ref_that_delivered_nothing_is_not_asked_for_again() {
        let font = test_font();
        let (framed, drains) = record_scene(Some(&font), None);
        let mut store = ResourceStore::default();
        let (font_hash, _, idx) = &drains.fonts[0];

        let path = "https://fonts.example/gone.woff2";
        let mut body = vec![FONT_DATA_REF_ASSET];
        body.extend_from_slice(&idx.to_le_bytes());
        body.extend_from_slice(path.as_bytes());
        let mut batch = Vec::new();
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.push(RBI_RESOURCE_KIND_FONT_DATA);
        batch.extend_from_slice(&font_hash.to_le_bytes());
        batch.extend_from_slice(&(body.len() as u32).to_le_bytes());
        batch.extend_from_slice(&body);
        store.put_batch(&batch);

        assert_eq!(store.put_font_asset(path, &[]), 0);
        assert!(store.pending_assets.is_empty());
        assert_eq!(u32_le(&missing_resources(&store, &framed)[0..4]), 0);
    }

    #[test]
    fn asset_ref_flow_pends_then_resolves() {
        let font = test_font();
        let fd_key = font_data_key(crate::paint::scene_record::fx_hash_u64(font.data.data()), 0);
        let mut store = ResourceStore::default();
        let name = b"/fonts/NotoSans.ttf";
        let mut batch = Vec::new();
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.push(RBI_RESOURCE_KIND_FONT_DATA);
        batch.extend_from_slice(&fd_key.to_le_bytes());
        batch.extend_from_slice(&((name.len() + 5) as u32).to_le_bytes());
        batch.push(FONT_DATA_REF_ASSET);
        batch.extend_from_slice(&0u32.to_le_bytes());
        batch.extend_from_slice(name);
        store.put_batch(&batch);
        assert_eq!(store.pending_assets.len(), 1);
        store.put_font_asset("/fonts/NotoSans.ttf", font.data.data());
        assert!(store.pending_assets.is_empty());
        assert!(store.fonts.contains_key(&fd_key));
    }

    fn engine_ref_batch(key: u64, w: u32, h: u32, hint: (u32, u32)) -> Vec<u8> {
        let mut batch = Vec::new();
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.push(RBI_RESOURCE_KIND_IMAGE);
        batch.extend_from_slice(&key.to_le_bytes());
        batch.extend_from_slice(&17u32.to_le_bytes());
        batch.extend_from_slice(&w.to_le_bytes());
        batch.extend_from_slice(&h.to_le_bytes());
        batch.push(crate::paint::scene_record::IMAGE_FORMAT_ENGINE_REF);
        batch.extend_from_slice(&hint.0.to_le_bytes());
        batch.extend_from_slice(&hint.1.to_le_bytes());
        batch
    }

    #[test]
    fn engine_ref_keeps_the_decode_hint() {
        let mut store = ResourceStore::default();
        store.put_batch(&engine_ref_batch(42, 800, 600, (200, 150)));
        assert_eq!(store.pending_images.get(&42), Some(&(800, 600, (200, 150))));
    }

    #[test]
    fn abandoned_engine_ref_is_not_re_pended() {
        let store = SceneRasterizer::default();
        store.put_resources(&engine_ref_batch(7, 64, 64, (64, 64)));
        assert_eq!(store.pending_images(), vec!["7".to_string()]);

        assert_eq!(store.abandon_image("7"), 1);
        assert!(store.pending_images().is_empty());

        store.put_resources(&engine_ref_batch(7, 64, 64, (64, 64)));
        assert!(
            store.pending_images().is_empty(),
            "abandoned ref was re-pended by the next replay"
        );
    }

    #[test]
    fn reset_resources_forgets_every_supplied_image() {
        let raster = SceneRasterizer::default();
        let mut batch = Vec::new();
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.push(RBI_RESOURCE_KIND_IMAGE);
        batch.extend_from_slice(&9u64.to_le_bytes());
        batch.extend_from_slice(&13u32.to_le_bytes());
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.push(0);
        batch.extend_from_slice(&[255, 0, 0, 255]);
        assert_eq!(raster.put_resources(&batch), 1);
        assert!(raster.store.borrow().images.contains_key(&9));
        raster.reset_resources();
        assert!(raster.store.borrow().images.is_empty());
    }

    // Paths reach JSON verbatim: quote stripping loses bytes, and raw control
    // characters or backslashes break the parser.
    #[test]
    fn pending_font_assets_round_trips_every_path() {
        for path in [
            "/fonts/normal.ttf",
            "/fonts/a\nb.ttf",
            "/fonts/a\\xb.ttf",
            "/fonts/a\"b.ttf",
        ] {
            let raster = SceneRasterizer::default();
            raster
                .store
                .borrow_mut()
                .pending_assets
                .insert(42, path.to_owned());
            let json: serde_json::Value =
                serde_json::from_str(&raster.pending_font_assets()).expect("font assets JSON");
            assert_eq!(json[0], serde_json::json!({"hash": "42", "path": path}));
        }
    }

    fn png_bytes(rgba: &[u8], w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_raw(w, h, rgba.to_vec()).unwrap();
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn encoded_image(png: Vec<u8>, w: u32, h: u32) -> ImageData {
        ImageData {
            data: Blob::from(png),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: w,
            height: h,
        }
    }

    fn put_image_batch(
        store: &mut ResourceStore,
        hash: u64,
        info: &crate::paint::scene_record::ImageInfo,
    ) {
        let prefix = if info.format == 2 { 17 } else { 9 };
        let mut batch = Vec::new();
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.push(RBI_RESOURCE_KIND_IMAGE);
        batch.extend_from_slice(&hash.to_le_bytes());
        batch.extend_from_slice(&((info.wire_bytes.data().len() + prefix) as u32).to_le_bytes());
        batch.extend_from_slice(&info.width.to_le_bytes());
        batch.extend_from_slice(&info.height.to_le_bytes());
        batch.push(info.format);
        if info.format == 2 {
            batch.extend_from_slice(&info.needed_w.to_le_bytes());
            batch.extend_from_slice(&info.needed_h.to_le_bytes());
        }
        batch.extend_from_slice(info.wire_bytes.data());
        assert_eq!(store.put_batch(&batch), 1);
    }

    #[test]
    fn mip_dims_follows_hint_and_ceiling() {
        assert_eq!(mip_dims(1024, 512, 0, 0, 4096), (1024, 512));
        assert_eq!(mip_dims(8192, 4096, 0, 0, 4096), (4096, 2048));
        assert_eq!(mip_dims(1024, 1024, 100, 100, 4096), (128, 128));
        assert_eq!(mip_dims(1024, 1024, 512, 512, 4096), (512, 512));
        assert_eq!(mip_dims(1024, 1024, 513, 513, 4096), (1024, 1024));
        assert_eq!(mip_dims(800, 600, 800, 600, 4096), (800, 600));
        assert_eq!(mip_dims(8192, 8192, 8192, 8192, 4096), (4096, 4096));
    }

    #[test]
    fn encoded_image_ships_original_bytes_and_replays() {
        let decoded = test_image(64);
        let png = png_bytes(decoded.data.data(), 64, 64);
        let enc = encoded_image(png.clone(), 64, 64);

        let (framed, drains) = record_scene(None, Some(&enc));
        assert_eq!(drains.images.len(), 1);
        let (hash, info) = &drains.images[0];
        assert_eq!(info.format, 2);
        assert_eq!(info.wire_bytes.data(), png.as_slice());

        let mut store = ResourceStore::default();
        assert_eq!(u32_le(&missing_resources(&store, &framed)[0..4]), 1);
        put_image_batch(&mut store, *hash, info);
        assert_eq!(u32_le(&missing_resources(&store, &framed)[0..4]), 0);

        let (buf, _, _, stats) = replay_to_rgba(&framed, &store).unwrap();
        assert_eq!(stats.missing_images, 0);
        let direct = direct_render(None, Some(&decoded));
        assert_buffers_close(&buf, &direct, 0.001);
    }

    #[test]
    fn encoded_image_mip_decode_upscales_via_brush_transform() {
        let (w, h) = (4096u32, 8u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                let red = (x / 256) % 2 == 0;
                rgba.extend_from_slice(if red {
                    &[255, 0, 0, 255]
                } else {
                    &[0, 0, 255, 255]
                });
            }
        }
        let enc = encoded_image(png_bytes(&rgba, w, h), w, h);

        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(W, H, 0, 0);
        let brush = ImageBrush {
            image: enc.clone(),
            sampler: image_sampler(),
        };
        rec.fill(
            Fill::NonZero,
            Affine::scale(0.25),
            brush.as_ref(),
            None,
            &Rect::new(0.0, 0.0, w as f64, h as f64),
            AntiAliasing::Enabled,
        );
        let images = rec.drain_rbi_images();
        let framed = rec.finish_framed();

        let (hash, info) = &images[0];
        assert_eq!((info.needed_w, info.needed_h), (1024, 2));

        let mut store = ResourceStore::default();
        put_image_batch(&mut store, *hash, info);
        let stored = store.images.get(hash).unwrap();
        assert_eq!((stored.width, stored.height), (1024, 2));
        assert_eq!(u32_le(&missing_resources(&store, &framed)[0..4]), 0);

        let (buf, bw, _, stats) = replay_to_rgba(&framed, &store).unwrap();
        assert_eq!(stats.missing_images, 0);
        let px = |x: u32, y: u32| {
            let i = ((y * bw + x) * 4) as usize;
            (buf[i], buf[i + 1], buf[i + 2])
        };
        let (r, g, b) = px(35, 1);
        assert!(
            r > 200 && b < 60,
            "expected red at x=35, got {:?}",
            (r, g, b)
        );
        let (r2, g2, b2) = px(70, 1);
        assert!(
            b2 > 200 && r2 < 60,
            "expected blue at x=70, got {:?}",
            (r2, g2, b2)
        );
        let _ = (g, g2);
    }

    #[test]
    fn undersized_cached_decode_counts_as_missing_upgrade() {
        let (w, h) = (1024u32, 8u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x % 256) as u8, 0, 0, 255]);
            }
        }
        let enc = encoded_image(png_bytes(&rgba, w, h), w, h);
        let record_at = |scale: f64| {
            let mut rec = RecordingScene::for_replay();
            rec.set_viewport(W, H, 0, 0);
            let brush = ImageBrush {
                image: enc.clone(),
                sampler: image_sampler(),
            };
            rec.fill(
                Fill::NonZero,
                Affine::scale(scale),
                brush.as_ref(),
                None,
                &Rect::new(0.0, 0.0, w as f64, h as f64),
                AntiAliasing::Enabled,
            );
            let images = rec.drain_rbi_images();
            (rec.finish_framed(), images)
        };

        let (framed_small, images_small) = record_at(0.25);
        let mut store = ResourceStore::default();
        let (hash, info) = &images_small[0];
        put_image_batch(&mut store, *hash, info);
        assert_eq!(store.images.get(hash).unwrap().width, 256);
        assert_eq!(u32_le(&missing_resources(&store, &framed_small)[0..4]), 0);

        let (framed_full, images_full) = record_at(1.0);
        assert_eq!(u32_le(&missing_resources(&store, &framed_full)[0..4]), 1);
        let (hash2, info2) = &images_full[0];
        assert_eq!(hash2, hash, "same content hash across frames");
        put_image_batch(&mut store, *hash2, info2);
        assert_eq!(store.images.get(hash).unwrap().width, 1024);
        assert_eq!(u32_le(&missing_resources(&store, &framed_full)[0..4]), 0);
    }

    #[test]
    fn undecodable_image_marks_broken_and_stops_the_miss_loop() {
        let bad_gif: Vec<u8> = vec![
            0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0xff,
            0xff, 0xff, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00,
            0x00,
        ];
        let enc = encoded_image(bad_gif, 1, 1);
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(W, H, 0, 0);
        let brush = ImageBrush {
            image: enc,
            sampler: image_sampler(),
        };
        rec.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            brush.as_ref(),
            None,
            &Rect::new(0.0, 0.0, 1.0, 1.0),
            AntiAliasing::Enabled,
        );
        let images = rec.drain_rbi_images();
        let framed = rec.finish_framed();
        let (hash, info) = &images[0];

        let mut store = ResourceStore::default();
        assert_eq!(u32_le(&missing_resources(&store, &framed)[0..4]), 1);
        let prefix = if info.format == 2 { 17 } else { 9 };
        let mut batch = Vec::new();
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.push(RBI_RESOURCE_KIND_IMAGE);
        batch.extend_from_slice(&hash.to_le_bytes());
        batch.extend_from_slice(&((info.wire_bytes.data().len() + prefix) as u32).to_le_bytes());
        batch.extend_from_slice(&info.width.to_le_bytes());
        batch.extend_from_slice(&info.height.to_le_bytes());
        batch.push(info.format);
        if info.format == 2 {
            batch.extend_from_slice(&info.needed_w.to_le_bytes());
            batch.extend_from_slice(&info.needed_h.to_le_bytes());
        }
        batch.extend_from_slice(info.wire_bytes.data());
        assert_eq!(store.put_batch(&batch), 0, "malformed gif must not decode");
        assert_eq!(
            u32_le(&missing_resources(&store, &framed)[0..4]),
            0,
            "broken image must drop off the missing list"
        );
    }

    #[test]
    fn decode_bomb_dims_rejected_before_decode() {
        let mut png: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&100_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        png.extend_from_slice(b"IHDR");
        let crc = {
            let mut h = crc32fast::Hasher::new();
            h.update(b"IHDR");
            h.update(&ihdr);
            h.finalize()
        };
        png.extend_from_slice(&ihdr);
        png.extend_from_slice(&crc.to_be_bytes());
        assert!(
            decode_image_payload(0, 0, 2, (16, 16), png.as_slice().into()).is_none(),
            "declared-dims bomb must bail before decode"
        );
        assert!(
            decode_image_payload(100_000, 100_000, 1, (0, 0), (&[0u8; 8][..]).into()).is_none()
        );
    }

    #[test]
    fn odd_dims_mip_decode_terminates_the_miss_loop() {
        let (w, h) = (330u32, 325u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 0, 255]);
            }
        }
        let enc = encoded_image(png_bytes(&rgba, w, h), w, h);
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(W, H, 0, 0);
        let brush = ImageBrush {
            image: enc.clone(),
            sampler: image_sampler(),
        };
        rec.fill(
            Fill::NonZero,
            Affine::scale(0.394),
            brush.as_ref(),
            None,
            &Rect::new(0.0, 0.0, w as f64, h as f64),
            AntiAliasing::Enabled,
        );
        let images = rec.drain_rbi_images();
        let framed = rec.finish_framed();
        let mut store = ResourceStore::default();
        let (hash, info) = &images[0];
        put_image_batch(&mut store, *hash, info);
        let cached = store.images.get(hash).unwrap();
        assert_eq!((cached.width, cached.height), (165, 162));
        assert_eq!(
            u32_le(&missing_resources(&store, &framed)[0..4]),
            0,
            "cached decode satisfies the hint — loop terminates"
        );
    }

    fn blank_image(w: u32, h: u32) -> ImageData {
        ImageData {
            data: Blob::from(vec![0u8; (w * h * 4) as usize]),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: w,
            height: h,
        }
    }

    #[test]
    fn engine_ref_re_pends_a_cached_decode_the_hint_outgrows() {
        let mut store = ResourceStore::default();
        store.insert_image(11, blank_image(250, 251));
        store.put_batch(&engine_ref_batch(11, 500, 503, (250, 252)));
        assert_eq!(store.pending_images.get(&11), Some(&(500, 503, (250, 252))));
        assert_eq!(
            store.images.get(&11).map(|img| (img.width, img.height)),
            Some((250, 251)),
            "the cached copy keeps painting until the larger decode lands"
        );
    }

    #[test]
    fn engine_ref_does_not_re_pend_a_covering_decode() {
        let mut store = ResourceStore::default();
        store.insert_image(11, blank_image(250, 251));
        store.put_batch(&engine_ref_batch(11, 500, 503, (250, 251)));
        store.put_batch(&engine_ref_batch(11, 500, 503, (120, 120)));
        assert!(store.pending_images.is_empty());
    }

    fn odd_dims_scene(enc: &ImageData, scale: f64) -> (u64, (u32, u32), Vec<u8>) {
        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(W, H, 0, 0);
        let brush = ImageBrush {
            image: enc.clone(),
            sampler: image_sampler(),
        };
        rec.fill(
            Fill::NonZero,
            Affine::scale(scale),
            brush.as_ref(),
            None,
            &Rect::new(0.0, 0.0, enc.width as f64, enc.height as f64),
            AntiAliasing::Enabled,
        );
        let images = rec.drain_rbi_images();
        let (hash, info) = &images[0];
        (*hash, (info.needed_w, info.needed_h), rec.finish_framed())
    }

    fn odd_dims_png() -> (Vec<u8>, u32, u32) {
        let (w, h) = (500u32, 503u32);
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 0, 255]);
            }
        }
        (png_bytes(&rgba, w, h), w, h)
    }

    #[test]
    fn engine_ref_upgrade_terminates_the_undersized_miss_loop() {
        let (png, w, h) = odd_dims_png();
        let enc = encoded_image(png.clone(), w, h);
        let (hash, small_hint, small_scene) = odd_dims_scene(&enc, 0.499);
        let (big_hash, big_hint, big_scene) = odd_dims_scene(&enc, 0.5);
        assert_eq!(hash, big_hash);
        assert_eq!((small_hint, big_hint), ((250, 251), (250, 252)));

        let mut store = ResourceStore::default();
        store.put_batch(&engine_ref_batch(hash, w, h, small_hint));
        assert_eq!(store.put_image_bytes(hash, &png), 1);
        let cached = store.images.get(&hash).unwrap();
        assert_eq!((cached.width, cached.height), (250, 251));
        assert_eq!(u32_le(&missing_resources(&store, &small_scene)[0..4]), 0);

        assert_eq!(u32_le(&missing_resources(&store, &big_scene)[0..4]), 1);
        store.put_batch(&engine_ref_batch(hash, w, h, big_hint));
        assert_eq!(store.pending_image_keys(), vec![hash]);
        assert_eq!(store.put_image_bytes(hash, &png), 1);
        let cached = store.images.get(&hash).unwrap();
        assert_eq!((cached.width, cached.height), (500, 503));
        assert_eq!(store.image_bytes_total, 500 * 503 * 4);
        assert_eq!(u32_le(&missing_resources(&store, &big_scene)[0..4]), 0);
        assert_eq!(u32_le(&missing_resources(&store, &small_scene)[0..4]), 0);
    }

    #[test]
    fn abandoned_upgrade_keeps_the_cached_decode_and_stops_the_miss_loop() {
        let (png, w, h) = odd_dims_png();
        let enc = encoded_image(png.clone(), w, h);
        let (hash, small_hint, _) = odd_dims_scene(&enc, 0.499);
        let (_, big_hint, big_scene) = odd_dims_scene(&enc, 0.5);

        let raster = SceneRasterizer::default();
        let key = hash.to_string();
        raster.put_resources(&engine_ref_batch(hash, w, h, small_hint));
        assert_eq!(raster.put_image_bytes(&key, &png), 1);
        raster.put_resources(&engine_ref_batch(hash, w, h, big_hint));
        assert_eq!(raster.pending_images(), vec![key.clone()]);

        assert_eq!(raster.abandon_image(&key), 1);
        let store = raster.store.borrow();
        let cached = store.images.get(&hash).unwrap();
        assert_eq!((cached.width, cached.height), (250, 251));
        assert_eq!(
            u32_le(&missing_resources(&store, &big_scene)[0..4]),
            0,
            "a failed upgrade must paint the smaller copy, not miss every frame"
        );
        drop(store);
        raster.put_resources(&engine_ref_batch(hash, w, h, big_hint));
        assert!(raster.pending_images().is_empty());
    }

    #[test]
    fn evicted_failed_upgrade_is_fetched_again() {
        let (png, w, h) = odd_dims_png();
        let enc = encoded_image(png, w, h);
        let (hash, big_hint, big_scene) = odd_dims_scene(&enc, 0.5);

        let mut store = ResourceStore::default();
        store.insert_image(hash, blank_image(250, 251));
        store.put_batch(&engine_ref_batch(hash, w, h, big_hint));
        store.abandon_image_key(hash);
        assert_eq!(u32_le(&missing_resources(&store, &big_scene)[0..4]), 0);

        store.insert_image(hash ^ 1, blank_image(8, 8));
        store.evict_images_over(0);
        assert!(!store.images.contains_key(&hash));
        assert_eq!(
            u32_le(&missing_resources(&store, &big_scene)[0..4]),
            1,
            "an evicted copy must not leave the image as a silent hole"
        );
        store.put_batch(&engine_ref_batch(hash, w, h, big_hint));
        assert_eq!(store.pending_image_keys(), vec![hash]);
    }

    #[test]
    fn asset_ref_resolves_by_path_when_hashes_differ() {
        let full = test_font();
        let stripped_hash_key = font_data_key(0xdead_beef_cafe_f00d, 0);
        let name = b"/fonts/noto-color-emoji.woff2";
        let mut store = ResourceStore::default();
        let mut batch = Vec::new();
        batch.extend_from_slice(&1u32.to_le_bytes());
        batch.push(RBI_RESOURCE_KIND_FONT_DATA);
        batch.extend_from_slice(&stripped_hash_key.to_le_bytes());
        batch.extend_from_slice(&((name.len() + 5) as u32).to_le_bytes());
        batch.push(FONT_DATA_REF_ASSET);
        batch.extend_from_slice(&0u32.to_le_bytes());
        batch.extend_from_slice(name);
        store.put_batch(&batch);
        assert_eq!(store.pending_assets.len(), 1);

        store.put_font_asset("/fonts/noto-color-emoji.woff2", full.data.data());
        assert!(store.pending_assets.is_empty());
        assert!(
            store.fonts.contains_key(&stripped_hash_key),
            "full font must register under the stripped-blob key"
        );
        let content_key =
            font_data_key(crate::paint::scene_record::fx_hash_u64(full.data.data()), 0);
        assert!(store.fonts.contains_key(&content_key));
        let mut store2 = ResourceStore::default();
        store2.put_batch(&batch);
        store2.put_font_asset("/fonts/other.woff2", full.data.data());
        assert!(!store2.fonts.contains_key(&stripped_hash_key));
    }

    #[test]
    fn resource_store_evicts_oldest_over_budget() {
        let mut store = ResourceStore::default();
        for i in 0..8u64 {
            store.insert_image(i, test_image(16));
        }
        store.evict_images_over(3 * 16 * 16 * 4);
        assert!(store.image_bytes_total <= 3 * 16 * 16 * 4);
        assert!(!store.images.contains_key(&0));
        assert!(store.images.contains_key(&7));
        let font = test_font();
        for i in 0..4u64 {
            store.insert_font(i, font.clone());
        }
        store.evict_fonts_over(font.data.data().len() * 2);
        assert!(store.font_bytes_total <= font.data.data().len() * 2);
        assert!(!store.fonts.contains_key(&0));
        assert!(store.fonts.contains_key(&3));
    }

    fn inline_scene(entries: &[(u64, u32, u32, &[u8])]) -> Vec<u8> {
        let entries: Vec<_> = entries
            .iter()
            .map(|(hash, w, h, bytes)| (*hash, *w, *h, 1, *bytes))
            .collect();
        inline_scene_entries(&entries)
    }

    fn inline_scene_entries(entries: &[(u64, u32, u32, u8, &[u8])]) -> Vec<u8> {
        let (mut scene, _) = record_scene(None, None);
        let offset = (scene.len() as u32).to_le_bytes();
        scene[28..32].copy_from_slice(&offset);
        scene.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (hash, w, h, format, bytes) in entries {
            scene.extend_from_slice(&hash.to_le_bytes());
            scene.extend_from_slice(&w.to_le_bytes());
            scene.extend_from_slice(&h.to_le_bytes());
            scene.extend_from_slice(&[0, *format, 0, 0]);
            scene.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            scene.extend_from_slice(bytes);
        }
        scene
    }

    fn inline_totals(scene: &[u8]) -> (Vec<u64>, usize) {
        let header = crate::paint::scene_decode::parse_header(scene).unwrap();
        let res = crate::paint::scene_decode::parse_resources_borrowed(scene, &header).unwrap();
        let store = ResourceStore::default();
        let ctx = ReplayContext::new(&store, &res, None);
        let mut keys: Vec<u64> = ctx.inline_images.keys().copied().collect();
        let images = &ctx.inline_images;
        let total: usize = images.values().map(|i| i.data.data().len()).sum();
        drop(ctx);
        keys.sort_unstable();
        // The renderer-core slice omits kitesurf-core's tty module.
        #[cfg(not(feature = "scene-rasterizer-wasm"))]
        {
            let tty = crate::tty::grid::inline_images(scene);
            let mut tty_keys: Vec<u64> = tty.keys().copied().collect();
            tty_keys.sort_unstable();
            assert_eq!(keys, tty_keys);
            let tty_total: usize = tty.values().map(|i| i.rgba.data().len()).sum();
            assert_eq!(total, tty_total);
        }
        (keys, total)
    }

    #[test]
    fn inline_images_share_one_bounded_decode() {
        let mut webp = Vec::new();
        let rgba = vec![255u8; 1024 * 1024 * 4];
        image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
            .encode(&rgba, 1024, 1024, image::ExtendedColorType::Rgba8)
            .unwrap();
        let entries: Vec<(u64, u32, u32, &[u8])> =
            (1..=13).map(|i| (i, 1024, 1024, webp.as_slice())).collect();
        let one = inline_scene(&entries[..1]);
        assert_eq!(inline_totals(&one), (vec![1], 1024 * 1024 * 4));
        let many = inline_scene(&entries);
        let expected = ((1..=12).collect(), 12 * 1024 * 1024 * 4);
        assert_eq!(inline_totals(&many), expected);
        let false_header = inline_scene(&[(1, 1024, 768, webp.as_slice())]);
        assert_eq!(inline_totals(&false_header), (vec![], 0));
    }

    #[test]
    fn inline_image_cache_reuses_blob_id_and_solid_color_on_warm_replay() {
        let rgba = [40u8, 80, 120, 255].repeat(4);
        let scene = inline_scene_entries(&[(9, 2, 2, 0, rgba.as_slice())]);
        let header = scene_decode::parse_header(&scene).unwrap();
        let res = scene_decode::parse_resources_borrowed(&scene, &header).unwrap();
        let store = ResourceStore::default();
        let mut cache = InlineImageCache::default();
        let cold = ReplayContext::new(&store, &res, Some(&mut cache));
        let cold_id = cold.inline_images.get(&9).expect("cold decode").data.id();
        let cold_solid = cold.solid_image(9);
        assert_eq!(cold_solid, Some(solid(40, 80, 120, 255)));
        drop(cold);
        let warm = ReplayContext::new(&store, &res, Some(&mut cache));
        let warm_img = warm.inline_images.get(&9).expect("warm cache hit");
        assert_eq!(warm_img.data.id(), cold_id);
        assert_eq!(warm.solid_image(9), cold_solid);
    }

    #[test]
    fn inline_image_cache_evicts_by_count_and_bytes_and_rejects_oversize() {
        let image = test_image(1);
        let payload = image.data.data();
        let key = |hash: u64| InlineImageKey {
            hash,
            width: 1,
            height: 1,
            format: 0,
            payload_len: 4,
        };
        let mut cache = InlineImageCache::default();
        for hash in 0..=INLINE_IMAGE_CACHE_MAX_ENTRIES as u64 {
            cache.insert(key(hash), image.clone(), None, None, 4);
        }
        assert_eq!(cache.entries.len(), INLINE_IMAGE_CACHE_MAX_ENTRIES);
        assert_eq!(cache.total_bytes, INLINE_IMAGE_CACHE_MAX_ENTRIES * 4);
        assert!(
            cache.get(key(0), payload).is_none(),
            "oldest count entry evicted"
        );
        assert!(cache
            .get(key(INLINE_IMAGE_CACHE_MAX_ENTRIES as u64), payload)
            .is_some());

        let chunk = 4 * 1024 * 1024;
        let mut cache = InlineImageCache::default();
        for hash in 0..5u64 {
            cache.insert(key(hash), image.clone(), None, None, chunk);
        }
        assert_eq!(cache.total_bytes, INLINE_IMAGE_CACHE_MAX_BYTES);
        assert_eq!(cache.entries.len(), INLINE_IMAGE_CACHE_MAX_BYTES / chunk);
        assert!(
            cache.get(key(0), payload).is_none(),
            "oldest byte entry evicted"
        );
        assert!(cache.get(key(4), payload).is_some());

        let mut cache = InlineImageCache::default();
        for bytes in [
            INLINE_IMAGE_CACHE_MAX_ENTRY_BYTES + 1,
            INLINE_IMAGE_CACHE_MAX_BYTES + 1,
        ] {
            cache.insert(key(1), image.clone(), None, None, bytes);
        }
        assert!(cache.entries.is_empty());
        assert_eq!(cache.total_bytes, 0);
    }

    #[test]
    fn inline_image_cache_hits_respect_the_scene_image_budget() {
        let side = 512u32;
        let pixels = side * side * 4;
        let image = ImageData {
            data: Blob::from(vec![7u8; pixels as usize]),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: side,
            height: side,
        };
        let payload = [0u8; 4];
        // Small accounting keeps 64 shared-blob entries under the cache byte cap.
        let mut cache = InlineImageCache::default();
        let mut entries = Vec::new();
        for hash in 1..=64u64 {
            cache.insert(
                InlineImageKey {
                    hash,
                    width: side,
                    height: side,
                    format: 1,
                    payload_len: payload.len(),
                },
                image.clone(),
                None,
                Some(payload.to_vec().into_boxed_slice()),
                1,
            );
            entries.push((hash, side, side, 1u8, payload.as_slice()));
        }
        assert_eq!(cache.entries.len(), INLINE_IMAGE_CACHE_MAX_ENTRIES);
        let scene = inline_scene_entries(&entries);
        let header = scene_decode::parse_header(&scene).unwrap();
        let res = scene_decode::parse_resources_borrowed(&scene, &header).unwrap();
        let (images, _) = decode_inline_images_borrowed(&res, Some(&mut cache));
        let fit = IMAGE_BYTES_BUDGET / pixels as usize;
        assert_eq!(images.len(), fit);
        assert!(images.contains_key(&1));
        assert!(!images.contains_key(&(fit as u64 + 1)));
    }

    #[test]
    fn inline_image_cache_rejects_colliding_payload_bytes() {
        let first = [10u8, 20, 30, 255].repeat(4);
        let second = [40u8, 50, 60, 255].repeat(4);
        let scene_a = inline_scene_entries(&[(7, 2, 2, 0, first.as_slice())]);
        let scene_b = inline_scene_entries(&[(7, 2, 2, 0, second.as_slice())]);
        let header_a = scene_decode::parse_header(&scene_a).unwrap();
        let res_a = scene_decode::parse_resources_borrowed(&scene_a, &header_a).unwrap();
        let header_b = scene_decode::parse_header(&scene_b).unwrap();
        let res_b = scene_decode::parse_resources_borrowed(&scene_b, &header_b).unwrap();
        let store = ResourceStore::default();
        let mut cache = InlineImageCache::default();
        {
            let ctx = ReplayContext::new(&store, &res_a, Some(&mut cache));
            let img = ctx.inline_images.get(&7).expect("first decode");
            assert_eq!(img.data.data(), first.as_slice());
        }
        {
            let ctx = ReplayContext::new(&store, &res_b, Some(&mut cache));
            let img = ctx.inline_images.get(&7).expect("second decode");
            assert_eq!(img.data.data(), second.as_slice());
        }

        let mut webp = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
            .encode(&[255u8, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        let invalid = vec![0u8; webp.len()];
        let valid_scene = inline_scene_entries(&[(8, 1, 1, 1, webp.as_slice())]);
        let invalid_scene = inline_scene_entries(&[(8, 1, 1, 1, invalid.as_slice())]);
        let valid_header = scene_decode::parse_header(&valid_scene).unwrap();
        let valid_res =
            scene_decode::parse_resources_borrowed(&valid_scene, &valid_header).unwrap();
        let invalid_header = scene_decode::parse_header(&invalid_scene).unwrap();
        let invalid_res =
            scene_decode::parse_resources_borrowed(&invalid_scene, &invalid_header).unwrap();
        {
            let ctx = ReplayContext::new(&store, &valid_res, Some(&mut cache));
            assert!(ctx.inline_images.contains_key(&8), "valid WebP decodes");
        }
        {
            let ctx = ReplayContext::new(&store, &invalid_res, Some(&mut cache));
            assert!(
                !ctx.inline_images.contains_key(&8),
                "invalid WebP must not reuse the cached decode"
            );
        }
    }

    #[test]
    fn inline_image_cache_lru_hit_survives_eviction() {
        let image = test_image(1);
        let payload = image.data.data();
        let key = |hash: u64| InlineImageKey {
            hash,
            width: 1,
            height: 1,
            format: 0,
            payload_len: payload.len(),
        };
        let mut cache = InlineImageCache::default();
        for hash in 0..INLINE_IMAGE_CACHE_MAX_ENTRIES as u64 {
            cache.insert(key(hash), image.clone(), None, None, payload.len());
        }
        assert!(cache.get(key(0), payload).is_some(), "entry 0 present");
        cache.insert(
            key(INLINE_IMAGE_CACHE_MAX_ENTRIES as u64),
            image.clone(),
            None,
            None,
            payload.len(),
        );
        assert_eq!(cache.entries.len(), INLINE_IMAGE_CACHE_MAX_ENTRIES);
        assert!(
            cache.entries.contains_key(&key(0)),
            "hit entry survives eviction"
        );
        assert!(
            !cache.entries.contains_key(&key(1)),
            "least recently used entry is evicted"
        );
    }

    #[test]
    fn reset_resources_drops_cached_inline_images() {
        let red = ImageData {
            data: Blob::from([255u8, 0, 0, 255].repeat(4)),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: 2,
            height: 2,
        };
        let blue = ImageData {
            data: Blob::from([0u8, 0, 255, 255].repeat(4)),
            format: peniko::ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: 2,
            height: 2,
        };
        let (scene_a, _) = record_scene(None, Some(&red));
        let header = scene_decode::parse_header(&scene_a).unwrap();
        let resource_offset = header.resource_offset as usize;
        assert_ne!(resource_offset, 0);
        assert_eq!(scene_a[resource_offset + 21], 0, "raw RGBA payload");
        let payload_start = resource_offset + 4 + 24;
        let payload_len = u32::from_le_bytes(
            scene_a[payload_start - 4..payload_start]
                .try_into()
                .unwrap(),
        ) as usize;
        assert_eq!(payload_len, blue.data.data().len());
        let mut scene_b = scene_a.clone();
        scene_b[payload_start..payload_start + payload_len].copy_from_slice(blue.data.data());

        let raster = SceneRasterizer::new();
        let first = raster.rasterize(&scene_a, "rgba", 80, false);
        assert!(!first.is_empty());
        {
            let renderer = raster.renderer.borrow();
            let cached = renderer.as_ref().expect("cached renderer");
            assert_eq!(cached.inline_cache.entries.len(), 1);
        }
        let pixel = |frame: &[u8], x: u32, y: u32| -> (u8, u8, u8) {
            let i = 8 + ((y * W + x) * 4) as usize;
            (frame[i], frame[i + 1], frame[i + 2])
        };
        let (r, g, b) = pixel(&first, 110, 10);
        assert!(
            r > 200 && b < 60,
            "expected red at image pixel, got {:?}",
            (r, g, b)
        );

        raster.reset_resources();
        {
            let renderer = raster.renderer.borrow();
            let cached = renderer.as_ref().expect("cached renderer retained");
            assert!(cached.inline_cache.entries.is_empty());
            assert_eq!(cached.inline_cache.total_bytes, 0);
        }
        let second = raster.rasterize(&scene_b, "rgba", 80, false);
        assert!(!second.is_empty());
        let (r2, g2, b2) = pixel(&second, 110, 10);
        assert!(
            b2 > 200 && r2 < 60,
            "expected blue at image pixel, got {:?}",
            (r2, g2, b2)
        );
        let _ = (g, g2);
    }

    #[test]
    fn parse_resources_borrowed_matches_owned_decode_and_rejects_truncation() {
        let font = test_font();
        let image = test_image(3);
        let (scene, _) = record_scene(Some(&font), Some(&image));
        let header = scene_decode::parse_header(&scene).unwrap();
        let owned = scene_decode::parse_resources(&scene, &header).unwrap();
        let borrowed = scene_decode::parse_resources_borrowed(&scene, &header).unwrap();
        assert_eq!(borrowed.by_hash.len(), owned.by_hash.len());
        assert_eq!(borrowed.font_meta.len(), owned.font_meta.len());
        for (hash, res) in &borrowed.by_hash {
            let owned_res = owned.by_hash.get(hash).expect("image resource present");
            assert_eq!(res.width, owned_res.width);
            assert_eq!(res.height, owned_res.height);
            assert_eq!(res.format, owned_res.format);
            assert_eq!(res.kind, owned_res.kind);
            assert_eq!(res.data, owned_res.data.as_slice());
        }
        for (id, meta) in &borrowed.font_meta {
            let owned_meta = owned.font_meta.get(id).expect("font meta present");
            assert_eq!(meta.blob_hash, owned_meta.blob_hash);
            assert_eq!(meta.face_index, owned_meta.face_index);
        }
        assert!(!borrowed.by_hash.is_empty(), "image entry present");
        assert!(!borrowed.font_meta.is_empty(), "font meta present");

        let truncated = &scene[..scene.len() - 1];
        let header = scene_decode::parse_header(truncated).unwrap();
        let owned_err = scene_decode::parse_resources(truncated, &header).unwrap_err();
        let borrowed_err = scene_decode::parse_resources_borrowed(truncated, &header).unwrap_err();
        assert_eq!(borrowed_err, owned_err);
    }

    fn assert_buffers_close(a: &[u8], b: &[u8], max_diff_frac: f64) {
        assert_eq!(a.len(), b.len());
        let mut diff = 0usize;
        let (a_pixels, _) = a.as_chunks::<4>();
        let (b_pixels, _) = b.as_chunks::<4>();
        for (pa, pb) in a_pixels.iter().zip(b_pixels) {
            let d = pa
                .iter()
                .zip(pb.iter())
                .map(|(x, y)| (*x as i32 - *y as i32).abs())
                .max()
                .unwrap_or(0);
            if d > 8 {
                diff += 1;
            }
        }
        let frac = diff as f64 / (a.len() / 4) as f64;
        assert!(
            frac <= max_diff_frac,
            "pixel diff fraction {} > {} ({} px)",
            frac,
            max_diff_frac,
            diff
        );
    }

    #[test]
    fn glyph_mask_cache_is_deterministic_across_frames_and_fallbacks() {
        let font = test_font();
        let draw_run = |scene: &mut anyrender_vello_cpu::VelloCpuScenePainter,
                        transform: Affine,
                        color: Color| {
            let glyphs = [
                AnyGlyph {
                    id: 0x2C,
                    x: 8.0,
                    y: 40.0,
                },
                AnyGlyph {
                    id: 0x03,
                    x: 24.0,
                    y: 40.0,
                },
                AnyGlyph {
                    id: 0x2C,
                    x: 36.0,
                    y: 40.0,
                },
                AnyGlyph {
                    id: 0x2D,
                    x: 60.0,
                    y: 40.0,
                },
                // Straddles right edge and fully offscreen glyph.
                AnyGlyph {
                    id: 0x2C,
                    x: (W as f32) - 4.0,
                    y: 40.0,
                },
                AnyGlyph {
                    id: 0x2D,
                    x: (W as f32) + 80.0,
                    y: 40.0,
                },
            ];
            scene.draw_glyphs(
                &font,
                28.0,
                GlyphPixelSnap::Hinted,
                &[],
                Vec2::ZERO,
                Fill::NonZero,
                color,
                1.0,
                transform,
                None,
                glyphs.iter().copied(),
                AntiAliasing::Enabled,
            );
        };
        let mut renderer = VelloCpuImageRenderer::new(W, H);
        let mut frame1 = vec![0u8; (W as usize) * (H as usize) * 4];
        let mut frame2 = vec![0u8; (W as usize) * (H as usize) * 4];
        renderer.render(
            |s| draw_run(s, Affine::IDENTITY, Color::from_rgba8(10, 20, 30, 255)),
            &mut frame1,
        );
        renderer.reset();
        renderer.render(
            |s| draw_run(s, Affine::IDENTITY, Color::from_rgba8(10, 20, 30, 255)),
            &mut frame2,
        );
        assert_eq!(
            frame1, frame2,
            "warm glyph mask cache must match cold frame bit-for-bit"
        );
        assert!(
            frame1.chunks_exact(4).any(|px| px[3] > 0),
            "glyphs must produce ink"
        );

        // Differential check: non-uniform scale bypasses GlyphMaskCache and uses
        // glifo directly; pixels must match the cached upright render closely.
        let mut uncached = vec![0u8; (W as usize) * (H as usize) * 4];
        renderer.reset();
        renderer.render(
            |s| {
                draw_run(
                    s,
                    Affine::scale_non_uniform(1.0, 1.00001),
                    Color::from_rgba8(10, 20, 30, 255),
                )
            },
            &mut uncached,
        );
        assert_buffers_close(&frame1, &uncached, 0.001);

        // Negative control: rotated run bypasses cache and renders ink without
        // affecting cached upright glyphs.
        let mut rotated = vec![0u8; (W as usize) * (H as usize) * 4];
        renderer.reset();
        renderer.render(
            |s| draw_run(s, Affine::rotate(0.25), Color::from_rgba8(200, 30, 40, 255)),
            &mut rotated,
        );
        assert!(
            rotated.chunks_exact(4).any(|px| px[0] > 100),
            "rotated fallback must render"
        );
    }

    #[test]
    fn axis_aligned_linear_gradients_match_direct_endpoints_and_transparency() {
        use peniko::{ColorStop, Extend, Gradient};
        let (w, h) = (64u32, 64u32);
        let mut renderer = VelloCpuImageRenderer::new(w, h);
        let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];

        for extend in [Extend::Pad, Extend::Repeat, Extend::Reflect] {
            // Vertical opaque gradient from red (y=16) to blue (y=48).
            let mut vgrad = Gradient::new_linear((0.0, 16.0), (0.0, 48.0)).with_extend(extend);
            vgrad.stops = peniko::ColorStops::from(
                &[
                    ColorStop {
                        offset: 0.0,
                        color: Color::from_rgba8(255, 0, 0, 255).into(),
                    },
                    ColorStop {
                        offset: 1.0,
                        color: Color::from_rgba8(0, 0, 255, 255).into(),
                    },
                ][..],
            );
            renderer.reset();
            renderer.render(
                |s| {
                    s.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        &vgrad,
                        None,
                        &Rect::new(0.0, 0.0, 64.0, 64.0),
                        AntiAliasing::Enabled,
                    );
                },
                &mut buf,
            );
            // At y=16, every column must share the same pixel (pure vertical).
            let row16 = &buf[(16 * w * 4) as usize..(17 * w * 4) as usize];
            for px in row16.chunks_exact(4) {
                assert_eq!(
                    px,
                    &row16[..4],
                    "vertical gradient must be uniform across x ({extend:?})"
                );
            }
            if extend == Extend::Pad {
                assert_eq!(&buf[0..4], &[255, 0, 0, 255]);
                assert_eq!(
                    &buf[((63 * w) * 4) as usize..((63 * w) * 4 + 4) as usize],
                    &[0, 0, 255, 255]
                );
            }

            // Horizontal semi-transparent gradient over green background.
            let mut hgrad = Gradient::new_linear((16.0, 0.0), (48.0, 0.0)).with_extend(extend);
            hgrad.stops = peniko::ColorStops::from(
                &[
                    ColorStop {
                        offset: 0.0,
                        color: Color::from_rgba8(255, 0, 0, 0).into(),
                    },
                    ColorStop {
                        offset: 1.0,
                        color: Color::from_rgba8(255, 0, 0, 128).into(),
                    },
                ][..],
            );
            renderer.reset();
            renderer.render(
                |s| {
                    s.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        Color::from_rgba8(0, 200, 0, 255),
                        None,
                        &Rect::new(0.0, 0.0, 64.0, 64.0),
                        AntiAliasing::Enabled,
                    );
                    s.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        &hgrad,
                        None,
                        &Rect::new(0.0, 0.0, 64.0, 64.0),
                        AntiAliasing::Enabled,
                    );
                },
                &mut buf,
            );
            // Pure horizontal: every row at x=50 must share the same pixel.
            let p0 = &buf[(50 * 4) as usize..(50 * 4 + 4) as usize];
            for y in 1..h {
                let py = &buf[((y * w + 50) * 4) as usize..((y * w + 50) * 4 + 4) as usize];
                assert_eq!(
                    py, p0,
                    "horizontal gradient must be uniform across y ({extend:?})"
                );
            }
            if extend == Extend::Pad {
                // Left pad is transparent -> green background preserved.
                assert_eq!(&buf[0..4], &[0, 200, 0, 255]);
                // Right pad has red blended over green.
                assert!(p0[0] > 100 && p0[1] > 80 && p0[3] == 255);
            }
        }
    }

    #[test]
    fn scratch_buffer_reuse_and_opaque_jpeg_fast_path_preserve_pixels() {
        let raster = SceneRasterizer::new();

        // 1. Negative control: transparent scene with semi-transparent blue must still
        // composite over white identically to explicit encode_jpeg.
        let mut s3 = RecordingScene::for_replay();
        s3.set_viewport(64, 64, 0, 0);
        s3.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(0, 0, 200, 128),
            None,
            &Rect::new(16.0, 16.0, 48.0, 48.0),
            AntiAliasing::Enabled,
        );
        let f3 = s3.finish_framed();
        let j3 = raster.rasterize(&f3, "jpeg", 80, false);
        let store = ResourceStore::default();
        let (mut rgba3, w3, h3, stats3) = replay_to_rgba(&f3, &store).unwrap();
        assert!(
            !stats3.opaque,
            "transparent scene must not set stats.opaque"
        );
        let expected_j3 = encode_jpeg(&mut rgba3, w3, h3, 80).unwrap();
        assert_eq!(j3, expected_j3, "non-opaque JPEG must composite over white");

        // 2. Negative control: opaque bg followed by DestOut clears alpha, so
        // stats.opaque must be false.
        let mut s4 = RecordingScene::for_replay();
        s4.set_viewport(64, 64, 0, 0);
        s4.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(200, 100, 50, 255),
            None,
            &Rect::new(0.0, 0.0, 64.0, 64.0),
            AntiAliasing::Enabled,
        );
        s4.push_layer(
            Fill::NonZero,
            BlendMode::new(peniko::Mix::Normal, peniko::Compose::DestOut),
            1.0,
            Affine::IDENTITY,
            &Rect::new(0.0, 0.0, 64.0, 64.0),
            None,
            None,
        );
        s4.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(0, 0, 0, 255),
            None,
            &Rect::new(16.0, 16.0, 48.0, 48.0),
            AntiAliasing::Enabled,
        );
        s4.pop_layer();
        let f4 = s4.finish_framed();
        let (mut rgba4, w4, h4, stats4) = replay_to_rgba(&f4, &store).unwrap();
        assert!(
            !stats4.opaque,
            "DestOut over opaque bg must not set stats.opaque"
        );
        let j4 = raster.rasterize(&f4, "jpeg", 80, false);
        assert_eq!(j4, encode_jpeg(&mut rgba4, w4, h4, 80).unwrap());
    }

    #[test]
    fn same_as_prev_after_text_run_keeps_the_pre_text_paint() {
        let font = test_font();
        let mut scene = RecordingScene::new();
        scene.set_viewport(200, 100, 0, 0);
        let red = Color::from_rgba8(255, 0, 0, 255);
        let blue = Color::from_rgba8(0, 0, 255, 255);
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            red,
            None,
            &Rect::new(0.0, 0.0, 100.0, 20.0),
            AntiAliasing::Enabled,
        );
        scene.draw_glyphs(
            &font,
            16.0,
            GlyphPixelSnap::Hinted,
            &[],
            Vec2::ZERO,
            Fill::NonZero,
            blue,
            1.0,
            Affine::IDENTITY,
            None,
            [AnyGlyph {
                id: 0x2C,
                x: 4.0,
                y: 40.0,
            }]
            .into_iter(),
            AntiAliasing::Enabled,
        );
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            red,
            None,
            &Rect::new(0.0, 60.0, 100.0, 80.0),
            AntiAliasing::Enabled,
        );
        let framed = scene.finish_framed();

        #[derive(Default)]
        struct CaptureFills {
            fills: Vec<(u8, u8, u8, u8)>,
        }
        impl SceneVisitor for CaptureFills {
            fn on_push_layer(
                &mut self,
                _: u8,
                _: u8,
                _: f32,
                _: DecodedTransform,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_push_clip_layer(&mut self, _: DecodedTransform, _: &[DecodedPathEl]) {}
            fn on_pop_layer(&mut self) {}
            fn on_fill(
                &mut self,
                _: DecodedFillRule,
                _: DecodedTransform,
                _: Option<DecodedTransform>,
                paint: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
                if let DecodedPaint::Solid { r, g, b, a } = paint {
                    self.fills.push((r, g, b, a));
                }
            }
            fn on_stroke(
                &mut self,
                _: f32,
                _: f32,
                _: DecodedCap,
                _: DecodedJoin,
                _: f32,
                _: &[f32],
                _: DecodedTransform,
                _: Option<DecodedTransform>,
                _: DecodedPaint,
                _: &[DecodedPathEl],
            ) {
            }
            fn on_glyph_run(
                &mut self,
                _: u32,
                _: f32,
                _: &[i16],
                _: DecodedTransform,
                _: DecodedPaint,
                _: &[(u32, f32, f32)],
            ) {
            }
        }
        let mut cap = CaptureFills::default();
        scene_decode::decode(&framed, &mut cap).unwrap();
        assert_eq!(cap.fills, vec![(255, 0, 0, 255), (255, 0, 0, 255)]);
    }

    #[test]
    fn identical_encoded_patterns_reuse_id_and_match_direct() {
        let mut tile_scene = anyrender::Scene::new();
        tile_scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(220, 40, 80, 255),
            None,
            &Rect::new(0.0, 0.0, 8.0, 8.0),
            AntiAliasing::Enabled,
        );
        tile_scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(40, 180, 220, 255),
            None,
            &Rect::new(8.0, 8.0, 16.0, 16.0),
            AntiAliasing::Enabled,
        );
        let pat = anyrender::Pattern::new(tile_scene, Rect::new(0.0, 0.0, 16.0, 16.0));
        let draw_both = |s: &mut dyn FnMut(&anyrender::Pattern, Rect)| {
            s(&pat, Rect::new(0.0, 0.0, 64.0, 64.0));
            s(&pat, Rect::new(64.0, 0.0, 128.0, 64.0));
        };

        let mut rec = RecordingScene::for_replay();
        rec.set_viewport(128, 64, 0, 0);
        draw_both(&mut |p, r| {
            rec.fill(
                Fill::NonZero,
                Affine::IDENTITY,
                anyrender::PaintRef::Pattern(p),
                None,
                &r,
                AntiAliasing::Enabled,
            );
        });
        let framed = rec.finish_framed();

        let mut direct = vec![0u8; 128 * 64 * 4];
        VelloCpuImageRenderer::new(128, 64).render(
            |scene| {
                draw_both(&mut |p, r| {
                    scene.fill(
                        Fill::NonZero,
                        Affine::IDENTITY,
                        anyrender::PaintRef::Pattern(p),
                        None,
                        &r,
                        AntiAliasing::Enabled,
                    );
                });
            },
            &mut direct,
        );

        let store = ResourceStore::default();
        let (replayed, _, _, _) = replay_to_rgba(&framed, &store).unwrap();
        assert_eq!(
            replayed, direct,
            "replayed pattern must match direct render"
        );
        assert_eq!(
            store.patterns.borrow().len(),
            1,
            "identical pattern fills must share one cached Pattern id"
        );
    }

    #[test]
    fn deeply_nested_pattern_is_bounded_without_stack_overflow() {
        use crate::paint::scene_record::{
            HEADER_MAGIC, HEADER_SIZE, PAINT_PATTERN, PATH_PREC_RECT_F32, TAG_FILL,
            TXFORM_IDENTITY, WIRE_VERSION,
        };
        // Construct 250 levels of nested PAINT_PATTERN fills.
        let mut inner = Vec::new();
        for _ in 0..250 {
            let mut next = Vec::with_capacity(inner.len() + 48);
            next.push(TAG_FILL);
            next.push(0); // NonZero
            next.push(TXFORM_IDENTITY);
            next.push(0); // no brush_transform
            next.push(PAINT_PATTERN);
            for f in [0.0f32, 0.0, 16.0, 16.0] {
                next.extend_from_slice(&f.to_le_bytes());
            }
            next.extend_from_slice(&(inner.len() as u32).to_le_bytes());
            next.extend_from_slice(&inner);
            next.push(PATH_PREC_RECT_F32);
            for f in [0.0f32, 0.0, 16.0, 16.0] {
                next.extend_from_slice(&f.to_le_bytes());
            }
            inner = next;
        }
        let mut framed = vec![0u8; HEADER_SIZE];
        framed[0..4].copy_from_slice(&HEADER_MAGIC);
        framed[4..8].copy_from_slice(&WIRE_VERSION.to_le_bytes());
        framed[8..12].copy_from_slice(&16u32.to_le_bytes());
        framed[12..16].copy_from_slice(&16u32.to_le_bytes());
        framed[24..28].copy_from_slice(&1u32.to_le_bytes());
        let res_off = (HEADER_SIZE + inner.len()) as u32;
        framed[28..32].copy_from_slice(&res_off.to_le_bytes());
        framed.extend_from_slice(&inner);
        framed.extend_from_slice(&0u32.to_le_bytes()); // 0 resources

        let raster = SceneRasterizer::new();
        let out = raster.rasterize(&framed, "rgba", 80, false);
        assert_eq!(out.len(), 8 + 16 * 16 * 4);
    }

    fn raw_pattern_fill_scene(tile: [f32; 4], sub_ops: &[u8]) -> Vec<u8> {
        use crate::paint::scene_record::{
            HEADER_MAGIC, HEADER_SIZE, PAINT_PATTERN, PATH_PREC_RECT_F32, TAG_FILL,
            TXFORM_IDENTITY, WIRE_VERSION,
        };
        let mut ops = vec![TAG_FILL, 0, TXFORM_IDENTITY, 0, PAINT_PATTERN];
        for v in tile {
            ops.extend_from_slice(&v.to_le_bytes());
        }
        ops.extend_from_slice(&(sub_ops.len() as u32).to_le_bytes());
        ops.extend_from_slice(sub_ops);
        ops.push(PATH_PREC_RECT_F32);
        for v in [0.0f32, 0.0, 32.0, 32.0] {
            ops.extend_from_slice(&v.to_le_bytes());
        }
        let mut framed = vec![0u8; HEADER_SIZE];
        framed[0..4].copy_from_slice(&HEADER_MAGIC);
        framed[4..8].copy_from_slice(&WIRE_VERSION.to_le_bytes());
        framed[8..12].copy_from_slice(&32u32.to_le_bytes());
        framed[12..16].copy_from_slice(&32u32.to_le_bytes());
        framed[24..28].copy_from_slice(&1u32.to_le_bytes());
        framed.extend_from_slice(&ops);
        framed
    }

    fn solid_fill_sub_ops(rgba: [u8; 4]) -> Vec<u8> {
        use crate::paint::scene_record::{PAINT_SOLID, PATH_PREC_RECT_F32, TAG_FILL, TXFORM_IDENTITY};
        let mut ops = vec![TAG_FILL, 0, TXFORM_IDENTITY, 0, PAINT_SOLID];
        ops.extend_from_slice(&rgba);
        ops.push(PATH_PREC_RECT_F32);
        for v in [0.0f32, 0.0, 8.0, 8.0] {
            ops.extend_from_slice(&v.to_le_bytes());
        }
        ops
    }

    #[test]
    fn invalid_pattern_tile_is_rejected() {
        let sub = solid_fill_sub_ops([255, 0, 0, 255]);
        for tile in [
            [0.0, 0.0, 0.0, 8.0],
            [0.0, 0.0, 8.0, 0.0],
            [8.0, 0.0, 0.0, 8.0],
            [f32::NAN, 0.0, 8.0, 8.0],
        ] {
            let scene = raw_pattern_fill_scene(tile, &sub);
            let store = ResourceStore::default();
            let (buf, _, _, _) = replay_to_rgba(&scene, &store).unwrap();
            assert!(
                buf.iter().all(|&b| b == 0),
                "tile {tile:?} should be rejected"
            );
        }
        let scene = raw_pattern_fill_scene([0.0, 0.0, 8.0, 8.0], &sub);
        let store = ResourceStore::default();
        let (buf, _, _, _) = replay_to_rgba(&scene, &store).unwrap();
        assert!(
            buf.chunks_exact(4).any(|px| px[0] == 255 && px[3] == 255),
            "a valid tile must paint"
        );
    }

    #[test]
    fn pattern_cache_invalidates_when_an_image_is_inserted() {
        use crate::paint::scene_record::{PAINT_IMAGE, PATH_PREC_RECT_F32, TAG_FILL, TXFORM_IDENTITY};
        let mut sub = vec![TAG_FILL, 0, TXFORM_IDENTITY, 0, PAINT_IMAGE];
        sub.extend_from_slice(&9u64.to_le_bytes());
        sub.push(PATH_PREC_RECT_F32);
        for v in [0.0f32, 0.0, 8.0, 8.0] {
            sub.extend_from_slice(&v.to_le_bytes());
        }
        let scene = raw_pattern_fill_scene([0.0, 0.0, 8.0, 8.0], &sub);
        let mut store = ResourceStore::default();
        store.insert_image(9, uniform_image(8, [255, 0, 0, 255]));
        let (first, _, _, _) = replay_to_rgba(&scene, &store).unwrap();
        assert_eq!(&first[0..4], &[255, 0, 0, 255]);
        assert_eq!(store.patterns.borrow().len(), 1);
        store.insert_image(9, uniform_image(8, [0, 0, 255, 255]));
        let (second, _, _, _) = replay_to_rgba(&scene, &store).unwrap();
        assert_eq!(
            &second[0..4],
            &[0, 0, 255, 255],
            "cached pattern kept the old image"
        );
    }

    #[test]
    fn pattern_cache_key_tracks_resource_generation() {
        let mut store = ResourceStore::default();
        let gen0 = store.resource_generation;
        let ops: Arc<[u8]> = Arc::from(&b"ops"[..]);
        let key = PatternCacheKey {
            tile_bits: [0; 4],
            ops_hash: crate::paint::scene_record::fx_hash_u64(&ops),
            ops_len: ops.len(),
            resource_generation: gen0,
            resource_fingerprint: 0,
            pattern_depth: 0,
        };
        let pat = anyrender::Pattern::new(anyrender::Scene::new(), Rect::new(0.0, 0.0, 8.0, 8.0));
        store.cache_pattern(key, &ops, pat, 0);
        assert!(store.cached_pattern(key, &ops).is_some());
        let font = test_font();
        store.insert_font(1, font);
        assert_ne!(store.resource_generation, gen0);
        let key2 = PatternCacheKey {
            resource_generation: store.resource_generation,
            ..key
        };
        assert!(store.cached_pattern(key2, &ops).is_none());
        let gen1 = store.resource_generation;
        store.insert_image(2, test_image(8));
        assert_ne!(store.resource_generation, gen1);
    }

    #[test]
    fn pattern_cache_byte_budget_is_bounded() {
        let store = ResourceStore::default();
        let pattern =
            || anyrender::Pattern::new(anyrender::Scene::new(), Rect::new(0.0, 0.0, 8.0, 8.0));
        let key = |ops: &Arc<[u8]>, hash: u64| PatternCacheKey {
            tile_bits: [0; 4],
            ops_hash: hash,
            ops_len: ops.len(),
            resource_generation: store.resource_generation,
            resource_fingerprint: 0,
            pattern_depth: 0,
        };
        let first: Arc<[u8]> = vec![1u8; 600_000].into();
        let second: Arc<[u8]> = vec![2u8; 600_000].into();
        store.cache_pattern(key(&first, 1), &first, pattern(), 0);
        assert_eq!(store.patterns.borrow().len(), 1);
        assert!(store.pattern_cache_bytes.get() <= MAX_CACHED_PATTERN_BYTES);
        store.cache_pattern(key(&second, 2), &second, pattern(), 0);
        assert_eq!(
            store.patterns.borrow().len(),
            1,
            "budget overflow must evict old entries"
        );
        assert!(store.pattern_cache_bytes.get() <= MAX_CACHED_PATTERN_BYTES);
        let huge: Arc<[u8]> = vec![3u8; 1_100_000].into();
        store.cache_pattern(key(&huge, 3), &huge, pattern(), 0);
        assert!(store.pattern_cache_bytes.get() <= MAX_CACHED_PATTERN_BYTES);
        assert!(
            store.cached_pattern(key(&huge, 3), &huge).is_none(),
            "oversized entry must not be cached"
        );
    }
}
