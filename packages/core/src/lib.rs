// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Wasm-facing document core: owns page DOM state and exposes style, layout,
//! paint, and resource APIs.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use blitz_dom::{
    BaseDocument, DocumentConfig, NodeData, UserAgentStylesheet, DEFAULT_CSS as BLITZ_DEFAULT_CSS,
};
use blitz_html::{HtmlDocument, HtmlProvider, ScriptingHtmlProvider};
use blitz_traits::NodeId;
use wasm_bindgen::prelude::*;

use paint::render::{DamageFanout, RbiImageRecency};
use style::transitions::{
    collect_animation_events, AnimationEvent, AnimationStates, TransitionEvent, TransitionStates,
};

mod dom;
mod js;
#[cfg(target_arch = "wasm32")]
mod boa_code_store;
#[cfg(any(target_arch = "wasm32", test))]
mod small_alloc;
#[cfg(target_arch = "wasm32")]
mod swap_alloc;

// The counting allocator: it is what lets the store know when wasm memory is under pressure,
// so the store's own paths are the only callers of its hook.
#[cfg(target_arch = "wasm32")]
#[global_allocator]
static ALLOCATOR: swap_alloc::SwapAlloc = swap_alloc::SwapAlloc;
mod ks_tracing;
mod layout;
mod paint;
mod resources;
mod style;
#[cfg(test)]
mod test_assets;
#[cfg(test)]
mod test_support;
mod text_encoding;
mod tty;
mod zlib_text;

type HandleMap<K, V> = rustc_hash::FxHashMap<K, V>;

/// Stable `u32` handles for nodes, as given out to JS. Seeded nodes take handle
/// `slot - 1` (the root is handle 0), so only their versions are stored.
/// `sparse_latest` and `latest_beyond` track later generations; older ones that
/// still resolve stay in `displaced`.
pub(crate) struct NodeHandleMap {
    next_external: u32,
    /// The version seeded handle `e` was given for slot `e + 1`; 0 for a slot
    /// that was free when seeded, or once the handle is retired.
    seeded_versions: SeededVersions,
    dynamic_forward: HandleMap<u32, NodeId>,
    /// Latest handle of each slot past the seeded range, from its first slot.
    latest_beyond: Vec<u32>,
    /// Latest handle of a seeded-range slot that has one besides its seeded
    /// handle (`NO_EXTERNAL` once that one is retired), and of outlier slots.
    sparse_latest: HandleMap<u32, u32>,
    displaced: HandleMap<NodeId, u32>,
}

/// [`NodeHandleMap::seeded_versions`] in about two bits a slot: almost every
/// slot of a parsed tree holds its first version, so only the others are kept.
struct SeededVersions {
    len: usize,
    /// Bit `e`: handle `e` is live.
    live: Box<[u32]>,
    /// Bit `e`: handle `e`'s version is in `other`, not [`Self::FIRST`].
    has_other: Box<[u32]>,
    other: HandleMap<u32, u32>,
}

impl SeededVersions {
    /// The version a node tree gives a slot's first node.
    const FIRST: u32 = 1;
    /// The version of a handle that is no longer live.
    const RETIRED: u32 = 0;

    fn new(len: usize, versions: impl IntoIterator<Item = (usize, u32)>) -> Self {
        let words = len.div_ceil(32);
        let mut seeded = Self {
            len,
            live: vec![0; words].into_boxed_slice(),
            has_other: vec![0; words].into_boxed_slice(),
            other: HandleMap::default(),
        };
        for (index, version) in versions {
            debug_assert_ne!(version, Self::RETIRED, "a live node's version is never 0");
            Self::set(&mut seeded.live, index);
            if version != Self::FIRST {
                Self::set(&mut seeded.has_other, index);
                seeded.other.insert(index as u32, version);
            }
        }
        seeded
    }

    fn dense_first(len: usize) -> Self {
        let words = len.div_ceil(32);
        let mut live = vec![u32::MAX; words];
        let rem = len % 32;
        if rem != 0 {
            if let Some(last) = live.last_mut() {
                *last = (1u32 << rem) - 1;
            }
        }
        Self {
            len,
            live: live.into_boxed_slice(),
            has_other: vec![0u32; words].into_boxed_slice(),
            other: HandleMap::default(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    /// Set bit `index` of `bits`, which packs 32 slots to a word.
    #[inline]
    fn set(bits: &mut [u32], index: usize) {
        bits[index / 32] |= 1 << (index % 32);
    }

    /// Clear bit `index` of `bits`.
    #[inline]
    fn clear(bits: &mut [u32], index: usize) {
        bits[index / 32] &= !(1 << (index % 32));
    }

    #[inline]
    fn bit(bits: &[u32], index: usize) -> bool {
        bits[index / 32] & (1 << (index % 32)) != 0
    }

    /// Handle `index`'s version, [`Self::RETIRED`] once retired; `None` past the seeded range.
    #[inline]
    fn get(&self, index: usize) -> Option<u32> {
        if index >= self.len {
            return None;
        }
        if !Self::bit(&self.live, index) {
            return Some(Self::RETIRED);
        }
        if !Self::bit(&self.has_other, index) {
            return Some(Self::FIRST);
        }
        Some(self.other[&(index as u32)])
    }

    /// Retire handle `index`, returning whether it is in the seeded range.
    fn retire(&mut self, index: usize) -> bool {
        if index >= self.len {
            return false;
        }
        Self::clear(&mut self.live, index);
        if Self::bit(&self.has_other, index) {
            Self::clear(&mut self.has_other, index);
            self.other.remove(&(index as u32));
        }
        true
    }
}

#[inline]
fn slot_of(id: NodeId) -> usize {
    id.as_u64() as u32 as usize
}

impl NodeHandleMap {
    const NO_EXTERNAL: u32 = u32::MAX;

    fn seeded(doc: &BaseDocument) -> Self {
        let root = doc.root_node().id();
        assert_eq!(slot_of(root), 1, "the document root must be handle 0");
        let (slots, seeded_versions) = if let Some(count) = doc.tree().dense_initial_count() {
            (count, SeededVersions::dense_first(count))
        } else {
            let slots = doc
                .tree()
                .iter()
                .map(|(id, _)| slot_of(id))
                .max()
                .unwrap_or(0);
            let versions = SeededVersions::new(
                slots,
                doc.tree()
                    .iter()
                    .map(|(id, _)| (slot_of(id) - 1, (id.as_u64() >> 32) as u32)),
            );
            (slots, versions)
        };
        Self {
            next_external: u32::try_from(slots).expect("external node handle space exhausted"),
            seeded_versions,
            dynamic_forward: HandleMap::default(),
            latest_beyond: Vec::new(),
            sparse_latest: HandleMap::default(),
            displaced: HandleMap::default(),
        }
    }

    /// The live seeded handle for `slot`, if any (slot 0 is the node tree's sentinel).
    #[inline]
    fn seeded_external(&self, slot: usize) -> Option<u32> {
        let index = slot.checked_sub(1)?;
        (self.seeded_versions.get(index)? != SeededVersions::RETIRED).then_some(index as u32)
    }

    #[inline]
    fn latest(&self, slot: usize) -> Option<u32> {
        let seeded = self.seeded_versions.len();
        let latest = match self.sparse_latest.get(&(slot as u32)) {
            Some(&external) => external,
            None if slot > seeded => *self.latest_beyond.get(slot - seeded - 1)?,
            None => return self.seeded_external(slot),
        };
        (latest != Self::NO_EXTERNAL).then_some(latest)
    }

    #[inline]
    pub(crate) fn resolve(&self, external: u32) -> Option<NodeId> {
        let Some(version) = self.seeded_versions.get(external as usize) else {
            return self.dynamic_forward.get(&external).copied();
        };
        (version != SeededVersions::RETIRED)
            .then(|| NodeId::from_u64((u64::from(version) << 32) | u64::from(external + 1)))
    }

    #[inline]
    pub(crate) fn external_for_opaque(&self, opaque: usize) -> Option<u32> {
        let id = NodeId::from_u64(opaque as u64);
        // An opaque ID carries the generation on 64-bit, but not on wasm32, where
        // the slot's latest handle is the only answer available.
        if usize::BITS == 32 {
            return self.latest(slot_of(id));
        }
        self.existing_external(id)
    }

    #[inline]
    pub(crate) fn existing_external(&self, id: NodeId) -> Option<u32> {
        self.latest(slot_of(id))
            .filter(|&external| self.resolve(external) == Some(id))
            .or_else(|| self.displaced.get(&id).copied())
    }

    fn external_for_live_opaque(&mut self, doc: &BaseDocument, opaque: usize) -> Option<u32> {
        // OpaqueNode omits the NodeId generation on wasm32; check its slot against the live tree.
        if let Some(external) = self.external_for_opaque(opaque) {
            if self.resolve(external).is_some_and(|internal| {
                internal.as_u64() as usize == opaque && doc.get_node(internal).is_some()
            }) {
                return Some(external);
            }
        }

        let internal = doc
            .tree()
            .iter()
            .find_map(|(id, _)| (id.as_u64() as usize == opaque).then_some(id))?;
        Some(self.external_for(internal))
    }

    #[inline]
    pub(crate) fn external_for(&mut self, internal: NodeId) -> u32 {
        if let Some(external) = self.existing_external(internal) {
            return external;
        }
        let external = self.next_external;
        self.next_external = self
            .next_external
            .checked_add(1)
            .expect("external node handle space exhausted");
        self.dynamic_forward.insert(external, internal);

        if let Some(previous) = self.set_latest(slot_of(internal), external) {
            // The older generation still resolves, so keep its handle reachable.
            if let Some(previous_id) = self.resolve(previous) {
                self.displaced.insert(previous_id, previous);
            }
        }
        external
    }

    /// Make `external` the latest handle of `slot` and return the one it replaced.
    fn set_latest(&mut self, slot: usize, external: u32) -> Option<u32> {
        if slot <= self.seeded_versions.len() {
            // Slots are reused rarely, so the seeded range keeps its other handles sparse.
            self.sparse_latest
                .insert(slot as u32, external)
                .or_else(|| self.seeded_external(slot))
        } else if slot > self.next_external as usize {
            // A forged ID must not allocate a reverse vector up to its slot, so
            // outliers take a sparse entry rather than grow the dense vector.
            self.sparse_latest.insert(slot as u32, external)
        } else {
            self.set_latest_beyond(slot, external)
        }
    }

    /// Store `external` in the dense reverse index, growing it to cover the slot.
    fn set_latest_beyond(&mut self, slot: usize, external: u32) -> Option<u32> {
        let index = slot - self.seeded_versions.len() - 1;
        if index >= self.latest_beyond.len() {
            self.grow_latest_beyond(index);
        }

        let previous = self
            .sparse_latest
            .remove(&(slot as u32))
            .unwrap_or(self.latest_beyond[index]);
        self.latest_beyond[index] = external;
        Some(previous)
    }

    /// Grow the dense reverse index to cover `index`, by an eighth of its length
    /// per step: doubling for one new slot would hold megabytes of headroom on a
    /// large document.
    fn grow_latest_beyond(&mut self, index: usize) {
        let len = self.latest_beyond.len();
        if index >= self.latest_beyond.capacity() {
            self.latest_beyond
                .reserve_exact((index + 1 - len).max(len / 8));
        }
        self.latest_beyond.resize(index + 1, Self::NO_EXTERNAL);
    }

    fn retire(&mut self, internal: NodeId) {
        let Some(external) = self.existing_external(internal) else {
            return;
        };
        let slot = slot_of(internal);
        self.forget_handle(slot, external);
        self.displaced.remove(&internal);
        self.forget_latest(slot, external);
    }

    /// Drop `external` itself: a seeded version, or the dynamic forward entry.
    fn forget_handle(&mut self, slot: usize, external: u32) {
        if !self.seeded_versions.retire(external as usize) {
            self.dynamic_forward.remove(&external);
            return;
        }
        // The slot's tombstone only shadowed this handle.
        if self.sparse_latest.get(&(slot as u32)) == Some(&Self::NO_EXTERNAL) {
            self.sparse_latest.remove(&(slot as u32));
        }
    }

    /// Leave the slot without a latest handle if `external` was it. A displaced
    /// seeded handle must not become the slot's latest again.
    fn forget_latest(&mut self, slot: usize, external: u32) {
        if self.sparse_latest.get(&(slot as u32)) == Some(&external) {
            if self.seeded_external(slot).is_some() {
                self.sparse_latest.insert(slot as u32, Self::NO_EXTERNAL);
            } else {
                self.sparse_latest.remove(&(slot as u32));
            }
        }

        let seeded = self.seeded_versions.len();
        if let Some(current) = slot
            .checked_sub(seeded + 1)
            .and_then(|index| self.latest_beyond.get_mut(index))
        {
            if *current == external {
                *current = Self::NO_EXTERNAL;
            }
        }
    }
}

#[cfg(test)]
fn blitz_node_id(external: u32) -> NodeId {
    NodeId::from_u64((1u64 << 32) | u64::from(external + 1))
}

#[cfg(test)]
fn wasm_node_id(internal: NodeId) -> u32 {
    (internal.as_u64() as u32) - 1
}

#[wasm_bindgen(start)]
pub fn start() {
    install_panic_hook();
    ks_tracing::init();
    style::cssom::init_style_prefs();
}

fn install_panic_hook() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let payload = info.payload();
            let msg: &str = if let Some(s) = payload.downcast_ref::<&str>() {
                s
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.as_str()
            } else {
                ""
            };
            let location = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_default();
            let stylo_cascade = location.contains("stylo")
                || location.contains("data.rs")
                || msg.contains("primary_styles")
                || msg.contains("Option::unwrap()` on a `None` value");
            let refcell_cascade =
                msg.contains("RefCell already") || msg.contains("already mutably borrowed");
            if stylo_cascade || refcell_cascade {
                ks_panic_log(&location, msg);
                return;
            }
            #[cfg(feature = "console_error_panic_hook")]
            console_error_panic_hook::hook(info);
        }));
    });
}

// Console-error extern + JS `Error` constructor for stack capture.
// Bare extern matches the technique `console_error_panic_hook` itself
// uses internally (see registry source); keeps the dep graph unchanged.
#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console, js_name = error)]
    fn console_error(msg: &str);

    #[wasm_bindgen(js_namespace = console, js_name = warn)]
    fn console_warn(msg: &str);
}

pub(crate) fn console_warn_str(msg: &str) {
    #[cfg(target_arch = "wasm32")]
    console_warn(msg);
    #[cfg(not(target_arch = "wasm32"))]
    eprintln!("{msg}");
}

#[wasm_bindgen]
extern "C" {

    // FFI: Keep a distinct Rust name because `JsError` is imported; `js_class`
    // still binds this type to the global JavaScript `Error` constructor.
    #[wasm_bindgen(js_name = "Error")]
    type KsPanicError;

    #[wasm_bindgen(constructor, js_class = "Error")]
    fn new() -> KsPanicError;

    #[wasm_bindgen(structural, method, getter, js_class = "Error")]
    fn stack(this: &KsPanicError) -> String;
}

fn ks_panic_log(location: &str, msg: &str) {
    let err = KsPanicError::new();
    let stack = err.stack();
    let head = if location.is_empty() {
        format!("[cs panic] {}", msg)
    } else {
        format!("[cs panic] @{} :: {}", location, msg)
    };
    let full = format!("{}\n{}", head, stack);
    console_error(&full);
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
enum LayoutMode {
    Full,
    Off,
}

#[cfg(test)]
pub(crate) static STYLE_CASCADE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

static DIMS_ONLY_IMAGES: AtomicBool = AtomicBool::new(false);

thread_local! {
    static TTY_UA_SHEET: RefCell<Option<UserAgentStylesheet>> =
        const { RefCell::new(None) };
}

#[wasm_bindgen(js_name = "setTtyUaCss")]
pub fn set_tty_ua_css(css: String) {
    TTY_UA_SHEET.with(|c| {
        *c.borrow_mut() = if css.trim().is_empty() {
            None
        } else {
            Some(UserAgentStylesheet::parse(&css))
        };
    });
}

thread_local! {
    static TTY_CELL: Cell<Option<(f32, f32)>> = const { Cell::new(None) };
}

#[wasm_bindgen(js_name = "setTtyCellGrid")]
pub fn set_tty_cell_grid(w: f32, h: f32) {
    let ok = |v: f32| v.is_finite() && v >= 1.0;
    TTY_CELL.with(|c| c.set(if ok(w) && ok(h) { Some((w, h)) } else { None }));
}

fn tty_ua_sheet() -> Option<UserAgentStylesheet> {
    TTY_UA_SHEET.with(|c| c.borrow().clone())
}

// Blitz hides <noscript> only under `@media (scripting)`, a feature servo's stylo build lacks,
// so a document whose scripts run needs its own rule or every fallback paints over the page.
static SCRIPTING_UA_SHEET: LazyLock<UserAgentStylesheet> = LazyLock::new(|| {
    UserAgentStylesheet::parse(
        "@namespace url(http://www.w3.org/1999/xhtml);\n\
         noscript { display: none !important; }\n",
    )
});

fn configure_html_parser(config: &mut DocumentConfig, scripting: bool) {
    if scripting {
        config.html_parser_provider = Some(Arc::new(ScriptingHtmlProvider));
        config.ua_stylesheets.push(SCRIPTING_UA_SHEET.clone());
    } else {
        config.html_parser_provider = Some(Arc::new(HtmlProvider));
    }
}

/// Parses `html` with the parser's scripting flag set to `scripting`, for the whole document and
/// every later fragment parse; with it on, `<noscript>` holds raw text and generates no box.
#[cfg_attr(hotpath_wasm, hotpath::measure)]
pub(crate) fn parse_html_document(
    html: &str,
    mut config: DocumentConfig,
    scripting: bool,
) -> HtmlDocument {
    configure_html_parser(&mut config, scripting);
    HtmlDocument::from_html_with_scripting(html, config, scripting)
}

fn parse_html_parts_deferred(
    parts: &[&str],
    mut config: DocumentConfig,
    scripting: bool,
) -> HtmlDocument {
    configure_html_parser(&mut config, scripting);
    HtmlDocument::from_html_parts_with_scripting_deferred(parts, config, scripting)
}

const DEFAULT_VIEWPORT_WIDTH: u32 = 1280;
const DEFAULT_VIEWPORT_HEIGHT: u32 = 720;

const UTF8_STRIDE_BYTES: usize = 64;
const UTF8_MAX_TAIL_BYTES: usize = 3;
const UTF8_CONT_MASK: u8 = 0xC0;
const UTF8_CONT_TAG: u8 = 0x80;

/// Whether every byte of a 64-byte stride is ASCII; wasm32 uses four SIMD128 lanes.
#[inline]
fn stride_all_ascii(stride: &[u8; UTF8_STRIDE_BYTES]) -> bool {
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use crate::dom::source_scan::load_v128;
        use core::arch::wasm32::{i8x16_bitmask, v128_or};

        let (Ok(b0), Ok(b1), Ok(b2), Ok(b3)) = (
            <&[u8; 16]>::try_from(&stride[0..16]),
            <&[u8; 16]>::try_from(&stride[16..32]),
            <&[u8; 16]>::try_from(&stride[32..48]),
            <&[u8; 16]>::try_from(&stride[48..64]),
        ) else {
            return true;
        };
        let any = v128_or(
            v128_or(load_v128(b0), load_v128(b1)),
            v128_or(load_v128(b2), load_v128(b3)),
        );
        i8x16_bitmask(any) == 0
    }
    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    {
        stride.iter().all(|&byte| byte < 0x80)
    }
}

/// Bit `i` is set when byte `i` of the 64-byte stride is non-ASCII.
#[inline]
fn stride_high_mask(stride: &[u8; UTF8_STRIDE_BYTES]) -> u64 {
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    {
        use crate::dom::source_scan::load_v128;
        use core::arch::wasm32::i8x16_bitmask;

        let (Ok(b0), Ok(b1), Ok(b2), Ok(b3)) = (
            <&[u8; 16]>::try_from(&stride[0..16]),
            <&[u8; 16]>::try_from(&stride[16..32]),
            <&[u8; 16]>::try_from(&stride[32..48]),
            <&[u8; 16]>::try_from(&stride[48..64]),
        ) else {
            return 0;
        };
        let lane_mask = |lane: &[u8; 16]| u64::from(i8x16_bitmask(load_v128(lane)));
        lane_mask(b0) | (lane_mask(b1) << 16) | (lane_mask(b2) << 32) | (lane_mask(b3) << 48)
    }
    #[cfg(not(all(target_arch = "wasm32", target_feature = "simd128")))]
    {
        let mut mask = 0u64;
        for (i, &byte) in stride.iter().enumerate() {
            if byte >= 0x80 {
                mask |= 1u64 << i;
            }
        }
        mask
    }
}

/// Validates `bytes` as UTF-8 using 64-byte wasm SIMD ASCII skips and `core::str::from_utf8` on
/// coalesced non-ASCII spans, falling back to `String::from_utf8_lossy` on invalid UTF-8.
#[cfg_attr(hotpath_wasm, hotpath::measure)]
pub(crate) fn simd_from_utf8_lossy(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    let len = bytes.len();
    let mut rest = bytes;
    let mut pos = 0usize;
    while let Some((stride, next)) = rest.split_first_chunk::<UTF8_STRIDE_BYTES>() {
        if stride_all_ascii(stride) {
            rest = next;
            pos += UTF8_STRIDE_BYTES;
            continue;
        }
        let mask = stride_high_mask(stride);
        let check_start = pos + mask.trailing_zeros() as usize;
        let mut last = pos + (u64::BITS - mask.leading_zeros()) as usize;
        let mut look = next;
        let mut next_pos = pos + UTF8_STRIDE_BYTES;
        while let Some((stride, after)) = look.split_first_chunk::<UTF8_STRIDE_BYTES>() {
            if stride_all_ascii(stride) {
                look = after;
                next_pos += UTF8_STRIDE_BYTES;
                break;
            }
            let mask = stride_high_mask(stride);
            last = next_pos + (u64::BITS - mask.leading_zeros()) as usize;
            look = after;
            next_pos += UTF8_STRIDE_BYTES;
        }
        // A multi-byte char starting at the last high byte may continue past the stride.
        let mut end = last;
        let limit = end.saturating_add(UTF8_MAX_TAIL_BYTES).min(len);
        while end < limit && (bytes[end] & UTF8_CONT_MASK) == UTF8_CONT_TAG {
            end += 1;
        }
        if core::str::from_utf8(&bytes[check_start..end]).is_err() {
            return String::from_utf8_lossy(bytes);
        }
        if end > next_pos {
            look = look.get(end - next_pos..).unwrap_or_default();
        }
        rest = look;
        pos = next_pos.max(end);
    }
    if core::str::from_utf8(rest).is_err() {
        return String::from_utf8_lossy(bytes);
    }
    // SAFETY: Every byte in `bytes` is proven valid UTF-8: ASCII strides hold only bytes below
    // 0x80, and each maximal run of non-ASCII strides is checked by `core::str::from_utf8` from
    // its first high byte through its last (plus any continuation bytes past the stride); invalid
    // input returns `String::from_utf8_lossy`. Bytes between checked spans are ASCII.
    std::borrow::Cow::Borrowed(unsafe { core::str::from_utf8_unchecked(bytes) })
}

static DARK_COLOR_SCHEME: AtomicBool = AtomicBool::new(false);

#[wasm_bindgen(js_name = "setDarkColorScheme")]
pub fn set_dark_color_scheme(dark: bool) {
    DARK_COLOR_SCHEME.store(dark, Ordering::Relaxed);
}

pub(crate) fn dark_color_scheme() -> bool {
    DARK_COLOR_SCHEME.load(Ordering::Relaxed)
}

pub(crate) fn emulated_color_scheme() -> blitz_traits::shell::ColorScheme {
    use blitz_traits::shell::ColorScheme;
    if dark_color_scheme() {
        ColorScheme::Dark
    } else {
        ColorScheme::Light
    }
}

#[wasm_bindgen(js_name = "setDimsOnlyImages")]
pub fn set_dims_only_images(enabled: bool) {
    DIMS_ONLY_IMAGES.store(enabled, Ordering::Relaxed);
}

pub(crate) fn renderer_mode() -> bool {
    DIMS_ONLY_IMAGES.load(Ordering::Relaxed)
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    static ANIMATION_CLOCK: Cell<Option<f64>> = const { Cell::new(None) };
}

fn now_for_animations() -> f64 {
    #[cfg(target_arch = "wasm32")]
    {
        if let Some(now) = ANIMATION_CLOCK.get() {
            return now;
        }
        // Local workerd advances Date.now() during synchronous script execution, so layout flushes
        // share one sample until the script yields.
        wasm_bindgen_futures::spawn_local(async {
            ANIMATION_CLOCK.set(None);
        });
        // Date.now() can freeze during execution, so the parent stamps its own clock onto every
        // message and page-script mirrors the max into ksInternals.clockFloorMs. Take whichever
        // clock is further along.
        let mut now_ms = js_sys::Date::now();
        if let Some(floor) = js::internals::get("clockFloorMs").and_then(|v| v.as_f64()) {
            if floor > now_ms {
                now_ms = floor;
            }
        }
        let now = now_ms / 1000.0;
        ANIMATION_CLOCK.set(Some(now));
        now
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
    }
}

/// Resolve-pipeline dirtiness. Every change that dirties layout also dirties styles, so a
/// style-only flush (`ensure_style`) stays valid until the next one.
struct LayoutDirty {
    layout: std::cell::Cell<bool>,
    style: std::cell::Cell<bool>,
}

impl LayoutDirty {
    fn new() -> Self {
        Self {
            layout: std::cell::Cell::new(true),
            style: std::cell::Cell::new(true),
        }
    }

    fn get(&self) -> bool {
        self.layout.get()
    }

    fn set(&self, dirty: bool) {
        self.layout.set(dirty);
        self.style.set(dirty);
    }
}

pub(crate) struct PinnedRectsCacheEntry {
    pub(crate) key: (u32, u32, u32),
    pub(crate) rects: Option<Vec<f64>>,
}

type PinnedCandidatesCacheEntry = (u32, Option<Rc<[NodeId]>>);

/// Holds one page's DOM and associated mutable state behind the Wasm handle.
/// Dropping the handle releases that state; Boa fast-path references hold only weak links.
#[wasm_bindgen]
pub struct DomHandle {
    // Rc so the boa→blitz fast path (dom_fastpath.rs) can hold a Weak
    // and never dangle if JS frees the handle: upgrade fails → slow path.
    doc: Rc<RefCell<HtmlDocument>>,
    /// Maps blitz node IDs to the stable IDs JavaScript and CDP see. Shared with the Boa fast
    /// path, which mints IDs for nodes it returns.
    node_handles: Rc<RefCell<NodeHandleMap>>,
    /// Elements whose aria-hidden the accessibility tree dropped because they held focus. Chrome
    /// keeps such an element exposed after focus moves on, for as long as the document lives.
    pub(crate) ax_discarded_aria_hidden: RefCell<HashSet<u32>>,
    /// The document URL; relative URLs resolve against it.
    base_url: String,
    /// Whether the page's scripts run in this document, which decides how `<noscript>` parses,
    /// serializes and renders.
    scripting: bool,
    /// Set by DOM and viewport changes; the next geometry read runs a resolve.
    layout_dirty: LayoutDirty,
    /// A transition or animation was running at the last resolve, so later reads resolve again
    /// even when the DOM is unchanged.
    animating: Cell<bool>,
    /// Animation clock of the last resolve. An animating page skips a resolve when the clock has
    /// not advanced.
    last_resolve_now: Cell<f64>,
    /// Bumped by every resolve that can change geometry or overflow, so caches and size
    /// polls can tell "nothing relaid out since I looked" without re-reading geometry.
    layout_epoch: Cell<u32>,
    /// Bumped only when box construction (`position`) or `background-attachment: fixed` changes.
    pinned_candidates_epoch: Cell<u32>,
    /// Cached `(layout_epoch, scale_bits, scroll_width, scroll_height)` for the root element so
    /// scroll ticks do not re-walk the DOM tree while layout is unchanged.
    root_scroll_excess: Cell<Option<(u32, u64, f32, f32)>>,
    /// Cached pinned rects keyed on `(layout_epoch, scroll_x_bits, scroll_y_bits)`.
    pinned_rects_cache: RefCell<Option<PinnedRectsCacheEntry>>,
    /// Pinned candidates per `pinned_candidates_epoch`: `None` when a node has a fixed
    /// background, so a scroll cannot be shifted at all.
    pinned_candidates_cache: RefCell<Option<PinnedCandidatesCacheEntry>>,
    /// Resolves run so far: `[mutation-driven, animation-only]`. An animation-only resolve
    /// re-cascades every running animation with nothing else to show for it. Reported through
    /// Kitesurf.getMemoryStats.
    resolve_counts: std::cell::Cell<[u32; 2]>,
    #[cfg(test)]
    style_passes: std::cell::Cell<u32>,
    /// Per-(node, property) transition state as of the last resolve.
    /// Diffed against the next one to synthesise the DOM events;
    /// stylo clears `is_new` before we ever see it.
    transition_states: RefCell<TransitionStates>,
    /// Transition events queued for `takeTransitionEvents`.
    transition_events: RefCell<Vec<TransitionEvent>>,
    /// Per-animation phase as of the last resolve, diffed like `transition_states`.
    animation_states: RefCell<AnimationStates>,
    /// Animation events queued for `takeAnimationEvents`.
    animation_events: RefCell<Vec<AnimationEvent>>,
    /// True while the page has an `animation*` listener. Resolves always track animation
    /// phases, but rank and queue events only while this is set.
    animation_events_requested: Cell<bool>,
    /// Element.animate effects. Each resolve samples them into stylo's script animations,
    /// and a running one keeps `animating` set the way a CSS animation does.
    waapi: RefCell<style::waapi::Waapi>,
    /// `Off` skips style and layout entirely, for callers that only need the DOM.
    layout_mode: Cell<LayoutMode>,
    /// `position: sticky` nodes found by the last layout.
    sticky_nodes: RefCell<Vec<NodeId>>,
    /// True once `sticky_nodes` has been collected after layout; only CONSTRUCT damage rescans.
    sticky_collected: Cell<bool>,
    /// True when `set_page_scroll` deferred sticky pin updates while layout was dirty.
    sticky_scroll_dirty: Cell<bool>,
    /// Sticky nodes from the previous layout, so a node that stops being sticky has its pin
    /// offset cleared.
    pinned_nodes: RefCell<Vec<NodeId>>,
    /// Page scroll position that sticky offsets are computed against.
    page_scroll: Cell<layout::sticky::PageScroll>,
    /// Resolved top, right, bottom, and left sticky insets per node, for computed style.
    sticky_insets: RefCell<HashMap<NodeId, [Option<f32>; 4]>>,
    /// The node holding each template's content once the DOM shim has moved it out of the
    /// element, keyed by the template. Serialization reads the content from there.
    template_contents: RefCell<crate::dom::tree::TemplateContents>,
    /// Queues the document's resource fetches for the host and receives their results.
    net_provider: Arc<crate::resources::net::KitesurfNetProvider>,
    /// Set by `ShellProvider::request_redraw` whenever blitz queues a message or redraw.
    pending_redraw: Arc<AtomicBool>,
    /// Set when a Stylo cascade panics so `prepare_for_paint` sweeps unstyled nodes once.
    cascade_panicked: Cell<bool>,
    /// Backing surfaces for the page's `<canvas>` 2D contexts.
    canvas2d: RefCell<paint::canvas2d::CanvasRegistry>,
    // Resources referenced by recorded scenes, kept so the renderer can fetch the ones it lacks
    // (`getPaintResources`).
    /// Glyph outline paths by glyph hash.
    rbi_glyph_cache: RefCell<HashMap<u64, Vec<u8>>>,
    /// Glyphs whose outlines were already extracted, per font.
    rbi_glyph_seen: RefCell<crate::paint::scene_record::GlyphSeen>,
    /// Reverse cmap and advance tables per font, reused across recordings.
    rbi_font_tables: RefCell<crate::paint::scene_record::FontTableCache>,
    /// Font data and face index by font hash.
    rbi_font_bytes: RefCell<HashMap<u64, (peniko::Blob<u8>, u32)>>,
    /// Encoded images by image hash.
    rbi_image_cache: RefCell<HashMap<u64, crate::paint::scene_record::ImageInfo>>,
    /// Last recording that used each image, for evicting stale entries.
    rbi_image_recency: RefCell<RbiImageRecency>,
    /// The last scene recorded for the host to copy out of linear memory (`stagedScenePtr`).
    staged_scene: RefCell<Vec<u8>>,
    /// Shares blitz's single damage summary between screencast and other readers.
    damage_fanout: RefCell<DamageFanout>,
}

// Pairs with blitz-dom's net/iframe ResourceLoad and NavigateIframe sends, which call
// `request_redraw` after enqueuing; PendingFontFaces is drained on the next handle_messages.
struct RedrawTrackingShellProvider(Arc<AtomicBool>);

impl blitz_traits::shell::ShellProvider for RedrawTrackingShellProvider {
    fn request_redraw(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

// wasm-bindgen requires this marker for exported receivers. The handle is
// isolate-local, unwinding drops its RefCell guards, and layout recovery clears
// style snapshots and rebuilds inline trees stranded by a panic.
impl std::panic::RefUnwindSafe for DomHandle {}

#[wasm_bindgen]
impl DomHandle {
    #[inline]
    fn resolve_node_id(&self, external: u32) -> Option<NodeId> {
        self.node_handles.borrow().resolve(external)
    }

    #[inline]
    fn external_node_id(&self, internal: NodeId) -> u32 {
        self.node_handles.borrow_mut().external_for(internal)
    }

    #[inline]
    fn external_node_id_i32(&self, internal: NodeId) -> i32 {
        self.external_node_id(internal) as i32
    }

    /// Parse `html` into a page document and use `base_url` for relative resources.
    /// Invalid URLs and URLs that cannot serve as a base use `https://kitesurf.local/`.
    #[wasm_bindgen(constructor)]
    pub fn new(html: &str, base_url: &str) -> DomHandle {
        Self::build(html, base_url, false, 1280, 720)
    }

    /// Like `new`, for a document whose scripts run: `<noscript>` content parses as text, in
    /// fragments too, serializes unescaped and renders nothing.
    pub fn scripted(html: &str, base_url: &str) -> DomHandle {
        Self::build(html, base_url, true, 1280, 720)
    }

    fn build(
        html: &str,
        base_url: &str,
        scripting: bool,
        viewport_w: u32,
        viewport_h: u32,
    ) -> DomHandle {
        Self::build_parts(&[html], base_url, scripting, viewport_w, viewport_h)
    }

    fn document_config(
        base_url: &str,
        viewport_w: u32,
        viewport_h: u32,
    ) -> (
        DocumentConfig,
        String,
        Arc<crate::resources::net::KitesurfNetProvider>,
        Arc<AtomicBool>,
    ) {
        crate::style::cssom::init_style_prefs();
        use blitz_traits::shell::Viewport;
        let net_provider = Arc::new(crate::resources::net::KitesurfNetProvider::new());
        let pending_redraw = Arc::new(AtomicBool::new(false));
        let shell_provider: Arc<dyn blitz_traits::shell::ShellProvider> =
            Arc::new(RedrawTrackingShellProvider(pending_redraw.clone()));

        let resolved_base = match url::Url::parse(base_url) {
            Ok(u) if !u.cannot_be_a_base() => base_url.to_string(),
            _ => "https://kitesurf.local/".to_string(),
        };

        let config = DocumentConfig {
            base_url: Some(resolved_base.clone()),
            net_provider: Some(net_provider.clone()),
            shell_provider: Some(shell_provider),
            viewport: Some(Viewport::new(
                viewport_w.max(1),
                viewport_h.max(1),
                1.0,
                emulated_color_scheme(),
            )),
            font_ctx: Some(crate::resources::fonts::get_or_init_font_context()),
            dims_only_images: DIMS_ONLY_IMAGES.load(Ordering::Relaxed),
            ..Default::default()
        };
        (config, resolved_base, net_provider, pending_redraw)
    }

    /// A handle for the document `parse` builds from the handle's configuration, out of a
    /// source of `source_len` bytes.
    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    pub(crate) fn build_with(
        source_len: usize,
        base_url: &str,
        scripting: bool,
        viewport_w: u32,
        viewport_h: u32,
        parse: impl FnOnce(DocumentConfig) -> HtmlDocument,
    ) -> DomHandle {
        let _ks_span =
            tracing::info_span!("wasm.parse_document", html_bytes = source_len).entered();
        let (config, resolved_base, net_provider, pending_redraw) =
            Self::document_config(base_url, viewport_w, viewport_h);
        let doc = parse(config);
        Self::finish_build_doc(doc, resolved_base, net_provider, pending_redraw, scripting)
    }

    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn parse_parts(
        parts: &[&str],
        base_url: &str,
        scripting: bool,
        viewport_w: u32,
        viewport_h: u32,
    ) -> (
        HtmlDocument,
        String,
        Arc<crate::resources::net::KitesurfNetProvider>,
        Arc<AtomicBool>,
    ) {
        let html_bytes: usize = parts.iter().map(|s| s.len()).sum();
        let _ks_span = tracing::info_span!("wasm.parse_document", html_bytes).entered();
        let (config, resolved_base, net_provider, pending_redraw) =
            Self::document_config(base_url, viewport_w, viewport_h);
        let doc = parse_html_parts_deferred(parts, config, scripting);
        (doc, resolved_base, net_provider, pending_redraw)
    }

    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn finish_build_doc(
        mut doc: HtmlDocument,
        resolved_base: String,
        net_provider: Arc<crate::resources::net::KitesurfNetProvider>,
        pending_redraw: Arc<AtomicBool>,
        scripting: bool,
    ) -> DomHandle {
        doc.shrink_node_storage();
        if let Some(sheet) = tty_ua_sheet() {
            doc.add_user_agent_stylesheet(sheet);
        }
        if let Some((cw, ch)) = TTY_CELL.with(|c| c.get()) {
            let base: &mut BaseDocument = doc.as_mut();
            base.set_round_grid(cw, ch);
        }
        let node_handles = NodeHandleMap::seeded(&doc);
        DomHandle {
            doc: Rc::new(RefCell::new(doc)),
            node_handles: Rc::new(RefCell::new(node_handles)),
            ax_discarded_aria_hidden: RefCell::default(),
            base_url: resolved_base,
            scripting,
            layout_dirty: LayoutDirty::new(),
            animating: Cell::new(false),
            last_resolve_now: Cell::new(f64::NEG_INFINITY),
            layout_epoch: Cell::new(0),
            pinned_candidates_epoch: Cell::new(0),
            root_scroll_excess: Cell::new(None),
            pinned_rects_cache: RefCell::new(None),
            pinned_candidates_cache: RefCell::new(None),
            resolve_counts: Cell::new([0, 0]),
            #[cfg(test)]
            style_passes: std::cell::Cell::new(0),
            transition_states: RefCell::new(TransitionStates::default()),
            transition_events: RefCell::new(Vec::new()),
            animation_states: RefCell::new(AnimationStates::default()),
            animation_events: RefCell::new(Vec::new()),
            animation_events_requested: Cell::new(false),
            waapi: RefCell::new(style::waapi::Waapi::default()),
            sticky_nodes: RefCell::new(Vec::new()),
            sticky_collected: Cell::new(false),
            sticky_scroll_dirty: Cell::new(false),
            pinned_nodes: RefCell::new(Vec::new()),
            page_scroll: Cell::new(Default::default()),
            sticky_insets: RefCell::new(HashMap::new()),
            template_contents: RefCell::new(HashMap::new()),
            layout_mode: Cell::new(LayoutMode::Full),
            net_provider,
            pending_redraw,
            cascade_panicked: Cell::new(false),
            canvas2d: RefCell::new(paint::canvas2d::CanvasRegistry::default()),
            rbi_glyph_cache: RefCell::new(HashMap::new()),
            rbi_glyph_seen: RefCell::new(Default::default()),
            rbi_font_tables: RefCell::new(Default::default()),
            rbi_font_bytes: RefCell::new(HashMap::new()),
            rbi_image_cache: RefCell::new(HashMap::new()),
            rbi_image_recency: RefCell::new(RbiImageRecency::default()),
            staged_scene: RefCell::new(Vec::new()),
            damage_fanout: RefCell::new(DamageFanout::default()),
        }
    }

    fn build_parts(
        parts: &[&str],
        base_url: &str,
        scripting: bool,
        viewport_w: u32,
        viewport_h: u32,
    ) -> DomHandle {
        let (doc, resolved_base, net_provider, pending_redraw) =
            Self::parse_parts(parts, base_url, scripting, viewport_w, viewport_h);
        Self::finish_build_doc(doc, resolved_base, net_provider, pending_redraw, scripting)
    }

    /// Parse `head + insert + tail` like [`DomHandle::new`]. Joining here, not in JS, avoids
    /// flattening a document-sized JS string that lives until the next major GC.
    pub fn new_spliced(head: &str, insert: &str, tail: &str, base_url: &str) -> DomHandle {
        Self::build_parts(
            &[head, insert, tail],
            base_url,
            false,
            DEFAULT_VIEWPORT_WIDTH,
            DEFAULT_VIEWPORT_HEIGHT,
        )
    }

    /// Parse a UTF-8 document like [`DomHandle::new_spliced`], with `insert` at byte `insert_at`.
    /// Bytes let PageScript free the source right away; a JS string lives until a major GC.
    /// Optional viewport dimensions let responsive image selection (`sizes`, `<source media>`)
    /// match the real viewport during HTML parse instead of the 1280x720 fallback.
    #[wasm_bindgen(js_name = "newUtf8")]
    pub fn new_utf8(
        source: Vec<u8>,
        insert_at: usize,
        insert: &str,
        base_url: &str,
        viewport_width: Option<u32>,
        viewport_height: Option<u32>,
    ) -> DomHandle {
        Self::from_utf8(
            source,
            insert_at,
            insert,
            base_url,
            false,
            viewport_width,
            viewport_height,
        )
    }

    /// Like `newUtf8`, for a document whose scripts run (see [`DomHandle::scripted`]).
    #[wasm_bindgen(js_name = "scriptedUtf8")]
    pub fn scripted_utf8(
        source: Vec<u8>,
        insert_at: usize,
        insert: &str,
        base_url: &str,
        viewport_width: Option<u32>,
        viewport_height: Option<u32>,
    ) -> DomHandle {
        Self::from_utf8(
            source,
            insert_at,
            insert,
            base_url,
            true,
            viewport_width,
            viewport_height,
        )
    }

    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn from_utf8(
        source: Vec<u8>,
        insert_at: usize,
        insert: &str,
        base_url: &str,
        scripting: bool,
        viewport_width: Option<u32>,
        viewport_height: Option<u32>,
    ) -> DomHandle {
        let vw = viewport_width
            .filter(|&w| w > 0)
            .unwrap_or(DEFAULT_VIEWPORT_WIDTH);
        let vh = viewport_height
            .filter(|&h| h > 0)
            .unwrap_or(DEFAULT_VIEWPORT_HEIGHT);
        let (doc, resolved_base, net_provider, pending_redraw) = {
            let text = simd_from_utf8_lossy(&source);
            if insert.is_empty() || insert_at > text.len() || !text.is_char_boundary(insert_at) {
                Self::parse_parts(&[&text], base_url, scripting, vw, vh)
            } else {
                let (head, tail) = text.split_at(insert_at);
                Self::parse_parts(&[head, insert, tail], base_url, scripting, vw, vh)
            }
        };
        // Release the owned UTF-8 input buffer before handle seeding so peak linear memory does
        // not hold the raw HTML alongside the finished handle map.
        drop(source);
        Self::finish_build_doc(doc, resolved_base, net_provider, pending_redraw, scripting)
    }

    #[wasm_bindgen(js_name = "nodeCount")]
    pub fn node_count(&self) -> usize {
        match self.doc.try_borrow() {
            Ok(d) => d.tree().len(),
            Err(_) => 0,
        }
    }

    #[wasm_bindgen(js_name = "isPoisoned")]
    pub fn is_poisoned(&self) -> bool {
        self.doc.try_borrow().is_err()
    }

    #[wasm_bindgen(js_name = "panicProbe")]
    pub fn panic_probe(&self, kind: &str) -> i32 {
        match kind {
            "borrow-mut-then-panic" => {
                let _guard = self.doc.borrow_mut();
                panic!("[panic-probe] deliberate panic with borrow_mut guard live");
            }
            "noop" => 0,
            _ => -1,
        }
    }

    #[wasm_bindgen(js_name = "hasPendingCriticalResources")]
    pub fn has_pending_critical_resources(&self) -> bool {
        match self.doc.try_borrow() {
            Ok(d) => d.has_pending_critical_resources(),
            Err(_) => false,
        }
    }

    #[wasm_bindgen(js_name = "forceFullRestyle")]
    pub fn force_full_restyle(&self) -> u32 {
        let mut doc = match self.doc.try_borrow_mut() {
            Ok(d) => d,
            Err(_) => return 0,
        };
        let root_id = doc.root_node().id();
        let count = Cell::new(0u32);
        let count_ref = &count;
        doc.iter_subtree_mut(root_id, move |node_id, d| {
            if let Some(node) = d.get_node_mut(node_id) {
                if node
                    .try_stylo_element_data()
                    .is_some_and(|data| data.get().is_some())
                {
                    node.set_restyle_hint(
                        ::style::invalidation::element::restyle_hints::RestyleHint::restyle_subtree(
                        ),
                    );
                    count_ref.set(count_ref.get().saturating_add(1));
                }
            }
        });
        self.layout_dirty.set(true);
        count.get()
    }

    #[wasm_bindgen(js_name = "documentNodeId")]
    pub fn document_node_id(&self) -> u32 {
        0
    }

    #[wasm_bindgen(js_name = "prepareForPaint")]
    pub fn prepare_for_paint(&self, width: u32, height: u32) -> u32 {
        use blitz_traits::shell::Viewport;
        let _ks_span = tracing::info_span!("wasm.prepare_for_paint", width, height).entered();

        let Ok(mut doc) = self.doc.try_borrow_mut() else {
            return 0;
        };
        let mut changed = false;
        let current = doc.as_ref().viewport();
        if current.window_size != (width, height) || current.scale_f64() != 1.0 {
            doc.as_mut()
                .set_viewport(Viewport::new(width, height, 1.0, emulated_color_scheme()));
            changed = true;
        }
        if self.layout_mode.get() != LayoutMode::Full {
            self.layout_mode.set(LayoutMode::Full);
            changed = true;
        }
        let cleared = if self.cascade_panicked.replace(false) {
            clear_unstyled_cascade(&mut doc)
        } else {
            0
        };
        drop(doc);
        if changed || cleared > 0 {
            self.layout_dirty.set(true);
        }
        cleared
    }

    fn flush_slot_assignments(&self) {
        if let Ok(mut doc) = self.doc.try_borrow_mut() {
            doc.flush_slot_assignments();
        }
    }

    fn resolve_until_images_settle(&self) {
        const MAX_RESOURCE_SETTLE_PASSES: usize = 3;
        for _ in 0..MAX_RESOURCE_SETTLE_PASSES {
            self.ensure_layout();
            let sync_image_urls = self.net_provider.take_sync_image_urls();
            let mut layout_image_applied = false;
            if let Ok(mut d) = self.doc.try_borrow_mut() {
                // Replaced images (ImageType::Image) change a box's intrinsic size; background and
                // mask layers do not. Check waiters before draining, which consumes them.
                layout_image_applied = sync_image_urls
                    .iter()
                    .any(|url| !d.as_ref().pending_image_nodes(url).is_empty());
                // Drain synchronous data: URI responses queued during resolve or before a clean
                // ensure_layout that returned without draining them.
                self.drain_document_messages(d.as_mut());
            }
            if !layout_image_applied && !self.net_provider.take_sync_layout_resource_delivered() {
                break;
            }
            self.layout_dirty.set(true);
        }
    }

    /// Clear the redraw flag and drain blitz's document message queue as one atomic step.
    pub(crate) fn drain_document_messages(&self, doc: &mut blitz_dom::BaseDocument) {
        self.pending_redraw.store(false, Ordering::Relaxed);
        doc.handle_messages();
    }

    /// Ensure layout for geometry/paint reads without ticking animation-only work when clean.
    pub(crate) fn ensure_layout_for_read(&self) {
        if self.layout_dirty.get() {
            self.ensure_layout();
        }
    }

    fn ensure_layout(&self) {
        self.flush_resolve(false);
    }

    /// For readers of computed values only: restyles without layout, which waits for the next
    /// geometry read or paint.
    fn ensure_style(&self) {
        self.flush_resolve(true);
    }

    #[cfg_attr(hotpath_wasm, hotpath::measure)]
    fn flush_resolve(&self, requested_style_only: bool) {
        if self.layout_mode.get() == LayoutMode::Off {
            return;
        }
        let dirty = self.layout_dirty.get();
        if !dirty && !self.animating.get() {
            return;
        }
        let styles_fresh = requested_style_only && dirty && !self.layout_dirty.style.get();
        if styles_fresh && !self.animating.get() {
            return;
        }
        let now = now_for_animations();
        // Within one clock sample, a clean or already restyled document has nothing new to show.
        if (!dirty || styles_fresh) && now <= self.last_resolve_now.get() {
            return;
        }
        // An animation-only refresh keeps the full resolve it always ran.
        let style_only = requested_style_only && dirty;
        let mut doc = match self.doc.try_borrow_mut() {
            Ok(d) => d,
            Err(_) => return,
        };
        if !style_only {
            self.count_resolve(!dirty);
        }
        #[cfg(test)]
        let _cascade_guard = STYLE_CASCADE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let waapi_running = {
                let mut waapi = self.waapi.borrow_mut();
                !waapi.is_empty() && waapi.sample(doc.as_mut(), now * 1000.0)
            };
            // blitz's resolve_style and resolve both call handle_messages() at entry.
            self.pending_redraw.store(false, Ordering::Relaxed);
            let laid_out = !style_only || !doc.as_mut().resolve_style(now);
            if laid_out {
                if style_only {
                    self.count_resolve(false);
                }
                self.pending_redraw.store(false, Ordering::Relaxed);
                doc.as_mut().resolve(now);
            }
            // Inside the same borrow: stylo retires a finished
            // transition during resolve, so the diff has to run before
            // anything else can touch the document.
            let animating = doc.as_ref().has_active_animations() || waapi_running;
            // Mint the external handle while the target's live generation is
            // still available. TransitionStates then keeps that handle if the
            // slot is removed and reused before the event is drained.
            let mut states = self.transition_states.borrow_mut();
            let mut events = self.transition_events.borrow_mut();
            let mut node_handles = self.node_handles.borrow_mut();
            style::transitions::collect_events(
                doc.as_ref(),
                now,
                &mut states,
                &mut events,
                |opaque| node_handles.external_for_live_opaque(doc.as_ref(), opaque),
            );
            struct ResolveOutcome {
                animating: bool,
                laid_out: bool,
                damage: ::style::selector_parser::RestyleDamage,
                layout_changed: bool,
                had_construct_damage: bool,
                bg_attachment_changed: bool,
            }
            let (damage, layout_changed, had_construct_damage, bg_attachment_changed) = if laid_out
            {
                let doc_ref = doc.as_ref();
                let damage = doc_ref.last_resolve_damage();
                let layout_changed = doc_ref.last_resolve_layout_changed();
                let construct = doc_ref.last_resolve_had_construct_damage();
                let bg_att = doc.as_mut().take_background_attachment_changed();
                (damage, layout_changed, construct, bg_att)
            } else {
                (
                    ::style::selector_parser::RestyleDamage::empty(),
                    false,
                    false,
                    false,
                )
            };
            let mut animation_states = self.animation_states.borrow_mut();
            if self.animation_events_requested.get() {
                let mut animation_events = self.animation_events.borrow_mut();
                collect_animation_events(
                    doc.as_ref(),
                    now,
                    &mut animation_states,
                    true,
                    had_construct_damage || !laid_out,
                    &mut animation_events,
                    |opaque| node_handles.external_for_live_opaque(doc.as_ref(), opaque),
                );
            } else {
                let mut discard = Vec::new();
                collect_animation_events(
                    doc.as_ref(),
                    now,
                    &mut animation_states,
                    false,
                    false,
                    &mut discard,
                    |opaque| node_handles.external_for_live_opaque(doc.as_ref(), opaque),
                );
            }
            ResolveOutcome {
                animating,
                laid_out,
                damage,
                layout_changed,
                had_construct_damage,
                bg_attachment_changed,
            }
        }));
        drop(doc);
        match result {
            // A style-only flush keeps layout dirty for the next geometry read or paint.
            Ok(outcome) if !outcome.laid_out => {
                #[cfg(test)]
                self.style_passes.set(self.style_passes.get() + 1);
                self.layout_dirty.style.set(false);
                self.animating.set(outcome.animating);
                self.last_resolve_now.set(now);
            }
            // A full resolve clears both flags and advances the epoch only when geometry,
            // overflow, or box construction could have changed.
            Ok(outcome) => {
                self.layout_dirty.set(false);
                self.animating.set(outcome.animating);
                self.last_resolve_now.set(now);
                let repaint_bits = ::style::selector_parser::RestyleDamage::REPAINT.bits();
                let has_non_repaint = (outcome.damage.bits() & !repaint_bits) != 0;
                let initial_resolve = self.layout_epoch.get() == 0;
                if initial_resolve || outcome.had_construct_damage || outcome.bg_attachment_changed
                {
                    self.pinned_candidates_epoch
                        .set(self.pinned_candidates_epoch.get().wrapping_add(1));
                }
                if initial_resolve || outcome.layout_changed || has_non_repaint {
                    self.layout_epoch
                        .set(self.layout_epoch.get().wrapping_add(1));
                } else if !outcome.damage.is_empty() || outcome.bg_attachment_changed {
                    // Paint-only resolves keep layout_epoch warm so scroll excess survives
                    // spinners; refresh pinned ink rects for outline/box-shadow/filter edits.
                    if let Ok(mut cache) = self.pinned_rects_cache.try_borrow_mut() {
                        *cache = None;
                        drop(cache);
                    }
                }
                let sticky_mode = if !self.sticky_collected.get() || outcome.had_construct_damage {
                    crate::layout::scroll::StickyResolve::RescanAndApply
                } else if outcome.layout_changed
                    || has_non_repaint
                    || self.sticky_scroll_dirty.get()
                {
                    crate::layout::scroll::StickyResolve::ApplyOnly
                } else {
                    crate::layout::scroll::StickyResolve::Skip
                };
                self.apply_sticky_after_resolve(sticky_mode);
            }
            Err(_) => {
                self.cascade_panicked.set(true);
                if let Ok(mut d) = self.doc.try_borrow_mut() {
                    d.as_mut().clear_style_snapshots();
                    d.as_mut().recover_from_layout_panic();
                }
            }
        }
    }

    /// Count one resolve in the mutation-driven or animation-only slot.
    fn count_resolve(&self, animation_only: bool) {
        let mut counts = self.resolve_counts.get();
        let slot = usize::from(animation_only);
        counts[slot] = counts[slot].saturating_add(1);
        self.resolve_counts.set(counts);
    }

    fn connected_node_id(&self, node_id: u32) -> Option<NodeId> {
        let internal_id = self.resolve_node_id(node_id)?;
        let Ok(doc) = self.doc.try_borrow() else {
            return None;
        };
        let root_id = doc.root_node().id();
        let mut current = Some(internal_id);
        while let Some(id) = current {
            if id == root_id {
                return Some(internal_id);
            }
            current = doc.get_node(id).and_then(|node| node.parent_id());
        }
        None
    }

    /// Restyles without layout when styles are dirty, starting any pending `@font-face` fetches.
    #[wasm_bindgen(js_name = "flushStyles")]
    pub fn flush_styles(&self) {
        if self.layout_mode.get() == LayoutMode::Off || !self.layout_dirty.style.get() {
            return;
        }
        self.ensure_style();
    }

    /// `document.fonts.load(font, text)`: fetch the pending faces matching the requested families,
    /// style, weight, and text, without turning on a sticky load-all mode.
    #[wasm_bindgen(js_name = "loadFontFaces")]
    pub fn load_font_faces(&self, families: Vec<String>, italic: bool, weight: u16, text: &str) {
        if let Ok(mut doc) = self.doc.try_borrow_mut() {
            doc.as_mut()
                .demand_font_faces(&families, italic, weight, text);
        }
    }

    /// `[mutationResolves, animationResolves]` since the document was built.
    #[wasm_bindgen(js_name = "resolveCounts")]
    pub fn resolve_counts(&self) -> Vec<u32> {
        self.resolve_counts.get().to_vec()
    }

    #[wasm_bindgen(js_name = "resolveLayout")]
    pub fn resolve_layout(&self) {
        self.ensure_layout();
    }

    #[wasm_bindgen(js_name = "isAnimating")]
    pub fn is_animating(&self) -> bool {
        self.animating.get()
    }

    /// Never resolves itself. With layoutClean, a poll whose epoch is
    /// unchanged knows no box moved, so it can skip its geometry reads.
    #[wasm_bindgen(js_name = "layoutEpoch")]
    pub fn layout_epoch(&self) -> u32 {
        self.layout_epoch.get()
    }

    /// Deliberately does NOT resolve: IntersectionObserver samples the last committed layout.
    #[wasm_bindgen(js_name = "layoutClean")]
    pub fn layout_clean(&self) -> bool {
        self.layout_mode.get() == LayoutMode::Full && !self.layout_dirty.get()
    }

    #[cfg(test)]
    pub(crate) fn doc_for_test(&self) -> &RefCell<HtmlDocument> {
        &self.doc
    }
}

fn clear_unstyled_cascade(doc: &mut BaseDocument) -> u32 {
    let root_id = doc.root_node().id();
    let count = Cell::new(0u32);
    let count_ref = &count;
    doc.iter_subtree_mut(root_id, move |node_id, d| {
        if node_id == root_id {
            return;
        }
        let Some(node) = d.get_node(node_id) else {
            return;
        };
        if !matches!(
            node.data,
            NodeData::Element(_) | NodeData::AnonymousBlock(_)
        ) {
            return;
        }
        let unstyled = node.stylo_element_data().has_data()
            && node.stylo_element_data().primary_styles().is_none();
        if !unstyled {
            return;
        }
        // SAFETY: we hold a &mut BaseDocument, and stylo's traversal
        // is not active — callers run BEFORE the next scene record.
        unsafe {
            node.stylo_element_data().clear();
        }
        node.mark_ancestors_dirty();
        count_ref.set(count_ref.get().saturating_add(1));
    });
    count.get()
}
