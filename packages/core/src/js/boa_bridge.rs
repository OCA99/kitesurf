// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Bridges Boa values, callbacks, and promise jobs to the V8-backed page isolate.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::str;
use std::sync::atomic::{AtomicU32, Ordering};

use boa_engine::{
    builtins::{
        object::OrdinaryObject,
        promise::ResolvingFunctions,
        proxy::{HostPropLeaseVal, HostProxyTraps, Proxy as BoaProxy},
    },
    job::{Job, NativeAsyncJob, PromiseJob},
    js_string,
    native_function::{NativeFunction, NativeFunctionPointer},
    object::{
        builtins::{JsArray, JsFunction, JsPromise},
        FunctionObjectBuilder, JsObject, JsPrototype, ObjectInitializer,
    },
    property::{PropertyDescriptor, PropertyKey},
    string::{JsStr, JsStrVariant, Latin1JsStringBuilder, Utf16JsStringBuilder},
    value::JsVariant,
    vm::{
        small_scalar::{
            SmallCallOutcome, EXPORT_PLAN_IS_CLASS_CTOR, EXPORT_PLAN_MUTATES_STATE,
            EXPORT_PLAN_USES_ENV_OBJ, EXPORT_PLAN_USES_MATH, EXPORT_PLAN_USES_THIS,
            MAX_EXPORT_PLAN_PROPS,
        },
        ExportedSmallPlan,
    },
    Context, JsError, JsNativeError, JsResult, JsString, JsSymbol, JsValue as BoaValue,
};

use crate::js::boa_array_iter::{
    boa_array_iter_method, snapshot_boa_array_iter_methods, ARRAY_ITER_METHOD_NAMES,
};
use crate::js::lease_table::{
    str_hash_bytes, str_hash_units, EnumLeaseTable, LeaseVal, NegLeaseTable, PropLeaseTable,
    StrSeenHashes, LV_BOA_STR, LV_FALSE, LV_NULL, LV_NUM, LV_OBJ, LV_STR, LV_TRUE, LV_UNDEF,
    LV_V8_FN, PROP_FLAG_CONFIGURABLE, PROP_FLAG_ENUMERABLE, PROP_FLAG_INHERITED, PROP_FLAG_VIRTUAL,
    PROP_FLAG_WRITABLE,
};
use crate::js::v8_scalar_plan::{
    compile_pure_v8_ctor_plan, compile_v8_scalar_plan, exec_pure_v8_ctor_plan,
    exec_v8_pure_num_plan, exec_v8_scalar_plan, PureCtorPlan, V8PlanExec, V8PlanHost, V8PlanOp,
    MAX_THIS_PROPS,
};
use crate::js::{dom_fastpath, internals};

// A runtime-limit (engine) error has no JS value, so page code cannot catch boa's
// recursion guard; hand V8 a plain Error so the callback fails, not the trampoline.
fn error_to_v8(e: &JsError, ctx: &mut Context) -> JsValue {
    match e.clone().into_opaque(ctx) {
        Ok(v) => boa_to_v8(&v, ctx),
        Err(_) => js_sys::Error::new(&format!("kitesurf boa: {e}")).into(),
    }
}
use js_sys::{Array, Function, Object, Promise, Proxy, Reflect, Symbol, WeakMap};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;

const FLAG_NEEDS_HEAL: u32 = 1;
const FLAG_FOR_IN_LIVE: u32 = 2;

// Hot V8->Boa entry state lives in one cell: pointer, depth, publication and flags.
#[derive(Clone, Copy)]
struct EntryState {
    ctx: *mut Context,
    depth: u32,
    max_depth: u32,
    pub_depth: u32,
    frame_pub: u32,
    flags: u32,
}

impl EntryState {
    const NEW: Self = Self {
        ctx: std::ptr::null_mut(),
        depth: 0,
        max_depth: 0,
        pub_depth: 0,
        frame_pub: 0,
        flags: 0,
    };
}

thread_local! {
    static ENTRY: Cell<EntryState> = const { Cell::new(EntryState::NEW) };
    static UNCHAPERONED: Cell<u64> = const { Cell::new(0) };
}

#[inline]
fn mark_needs_heal() {
    ENTRY.with(|cell| {
        let mut s = cell.get();
        if s.flags & FLAG_NEEDS_HEAL == 0 {
            s.flags |= FLAG_NEEDS_HEAL;
            cell.set(s);
        }
    });
}

#[inline]
fn mark_for_in_live() {
    ENTRY.with(|cell| {
        let mut s = cell.get();
        if s.flags & FLAG_FOR_IN_LIVE == 0 {
            s.flags |= FLAG_FOR_IN_LIVE;
            cell.set(s);
        }
    });
}

pub(crate) struct CtxPtrGuard {
    prev_ctx: *mut Context,
    prev_pub: u32,
}

impl CtxPtrGuard {
    #[inline]
    fn finish_check_for_in(self) -> bool {
        let prev_ctx = self.prev_ctx;
        let prev_pub = self.prev_pub;
        std::mem::forget(self);
        ENTRY.with(|cell| {
            let mut s = cell.get();
            s.ctx = prev_ctx;
            s.pub_depth = prev_pub;
            let for_in = s.flags & FLAG_FOR_IN_LIVE != 0;
            cell.set(s);
            for_in
        })
    }
}

impl Drop for CtxPtrGuard {
    fn drop(&mut self) {
        let panicking = std::thread::panicking();
        ENTRY.with(|cell| {
            let mut s = cell.get();
            s.ctx = self.prev_ctx;
            s.pub_depth = self.prev_pub;
            if panicking {
                s.flags |= FLAG_NEEDS_HEAL;
            }
            cell.set(s);
        });
    }
}

pub(crate) fn set_context_ptr(ptr: *mut Context) -> CtxPtrGuard {
    let (prev_ctx, prev_pub) = ENTRY.with(|cell| {
        let mut s = cell.get();
        let prev = (s.ctx, s.pub_depth);
        s.ctx = ptr;
        s.pub_depth = s.pub_depth.wrapping_add(1);
        cell.set(s);
        prev
    });
    CtxPtrGuard { prev_ctx, prev_pub }
}

#[inline]
fn set_context_ptr_and_for_in(ptr: *mut Context) -> (CtxPtrGuard, bool) {
    ENTRY.with(|cell| {
        let mut s = cell.get();
        let prev_ctx = s.ctx;
        let prev_pub = s.pub_depth;
        let for_in_live = s.flags & FLAG_FOR_IN_LIVE != 0;
        s.ctx = ptr;
        s.pub_depth = s.pub_depth.wrapping_add(1);
        cell.set(s);
        (CtxPtrGuard { prev_ctx, prev_pub }, for_in_live)
    })
}

pub(crate) fn set_baseline_context_ptr(ptr: *mut Context) {
    ENTRY.with(|cell| {
        let mut s = cell.get();
        s.ctx = ptr;
        cell.set(s);
    });
}

// Bidirectional side channel shared with the glue's module-private TypedArray view.
// Words [0, 1] carry Boa->V8 returns; words [2, 3] carry V8->Boa returns, so a
// nested call in either direction never clobbers the other pair's pending result.
// Word [4] holds V8->Boa lease flags, [5] lease dirty/live state, [6] the lease epoch,
// [7] index snapshot buffer id, [8] V8 lease extra/holder and [9] construct outcome.
static BRIDGE_RET_META: [AtomicU32; 10] = [const { AtomicU32::new(0) }; 10];
static BRIDGE_STR_BUF: [AtomicU32; 1024] = [const { AtomicU32::new(0) }; 1024];
// Up to 256 f64 elements as u32 pairs for V8->Boa numeric index snapshot/writeback.
static BRIDGE_SHIM_IDX_BUF: [AtomicU32; 512] = [const { AtomicU32::new(0) }; 512];
const BRIDGE_ASCII_MAX: usize = 2048;

pub(crate) fn bridge_str_buf_ptr() -> usize {
    BRIDGE_STR_BUF.as_ptr() as usize
}

pub(crate) fn bridge_shim_idx_buf_ptr() -> usize {
    BRIDGE_SHIM_IDX_BUF.as_ptr() as usize
}

fn has_lone_surrogate(units: &[u16]) -> bool {
    let mut iter = units.iter().copied();
    while let Some(u) = iter.next() {
        if (0xd800..=0xdbff).contains(&u) {
            if !iter.next().is_some_and(|n| (0xdc00..=0xdfff).contains(&n)) {
                return true;
            }
        } else if (0xdc00..=0xdfff).contains(&u) {
            return true;
        }
    }
    false
}

fn write_buf_ascii(bytes: &[u8], base: usize) {
    let (chunks, rem) = bytes.as_chunks::<4>();
    let words = chunks.len() + if rem.is_empty() { 0 } else { 1 };
    let slots = &BRIDGE_STR_BUF[base..base + words];
    for (slot, chunk) in slots.iter().zip(chunks) {
        slot.store(u32::from_le_bytes(*chunk), Ordering::Relaxed);
    }
    if !rem.is_empty() {
        if let Some(slot) = slots.get(chunks.len()) {
            let mut word = [0u8; 4];
            word[..rem.len()].copy_from_slice(rem);
            slot.store(u32::from_le_bytes(word), Ordering::Relaxed);
        }
    }
}

fn write_buf_latin1(bytes: &[u8], base: usize) {
    let (chunks, rem) = bytes.as_chunks::<2>();
    let words = chunks.len() + if rem.is_empty() { 0 } else { 1 };
    let slots = &BRIDGE_STR_BUF[base..base + words];
    for (slot, chunk) in slots.iter().zip(chunks) {
        let word = u32::from(chunk[0]) | (u32::from(chunk[1]) << 16);
        slot.store(word, Ordering::Relaxed);
    }
    if let Some(&b) = rem.first() {
        if let Some(slot) = slots.get(chunks.len()) {
            slot.store(u32::from(b), Ordering::Relaxed);
        }
    }
}

fn write_buf_units(units: &[u16], base: usize) {
    let (chunks, rem) = units.as_chunks::<2>();
    let words = chunks.len() + if rem.is_empty() { 0 } else { 1 };
    let slots = &BRIDGE_STR_BUF[base..base + words];
    for (slot, chunk) in slots.iter().zip(chunks) {
        let word = u32::from(chunk[0]) | (u32::from(chunk[1]) << 16);
        slot.store(word, Ordering::Relaxed);
    }
    if let Some(&u) = rem.first() {
        if let Some(slot) = slots.get(chunks.len()) {
            slot.store(u32::from(u), Ordering::Relaxed);
        }
    }
}

fn write_boa_string_buf(s: &JsString, byte_offset: usize) -> (u32, u32) {
    let repr = s.as_str();
    let base = byte_offset / 4;
    match repr.variant() {
        JsStrVariant::Latin1(bytes) if bytes.is_ascii() => {
            write_buf_ascii(bytes, base);
            (ARG_SCRATCH_ASCII, bytes.len() as u32)
        }
        JsStrVariant::Latin1(bytes) => {
            write_buf_latin1(bytes, base);
            (ARG_SCRATCH_UTF16_VALID, bytes.len() as u32)
        }
        JsStrVariant::Utf16(units) => {
            write_buf_units(units, base);
            let tag = if has_lone_surrogate(units) {
                ARG_SCRATCH_UTF16
            } else {
                ARG_SCRATCH_UTF16_VALID
            };
            (tag, units.len() as u32)
        }
    }
}

fn read_buf_bytes(dst: &mut [u8], word_offset: usize) {
    let len = dst.len();
    let (chunks, rem) = dst.as_chunks_mut::<4>();
    let words = chunks.len() + if rem.is_empty() { 0 } else { 1 };
    let src = &BRIDGE_STR_BUF[word_offset..word_offset + words];
    for (chunk, slot) in chunks.iter_mut().zip(src.iter()) {
        *chunk = slot.load(Ordering::Relaxed).to_le_bytes();
    }
    if !rem.is_empty() {
        if let Some(slot) = src.get(len / 4) {
            let word = slot.load(Ordering::Relaxed).to_le_bytes();
            rem.copy_from_slice(&word[..rem.len()]);
        }
    }
}

fn read_buf_units(dst: &mut [u16], word_offset: usize) {
    let len = dst.len();
    let (chunks, rem) = dst.as_chunks_mut::<2>();
    let words = chunks.len() + if rem.is_empty() { 0 } else { 1 };
    let src = &BRIDGE_STR_BUF[word_offset..word_offset + words];
    for (chunk, slot) in chunks.iter_mut().zip(src.iter()) {
        let word = slot.load(Ordering::Relaxed);
        chunk[0] = word as u16;
        chunk[1] = (word >> 16) as u16;
    }
    if let Some(rest) = rem.first_mut() {
        if let Some(slot) = src.get(len / 2) {
            *rest = slot.load(Ordering::Relaxed) as u16;
        }
    }
}

// Direct-mapped caches for short V8->Boa strings: bounded slots keep repeated renders
// allocation-free while one-shot values replace a slot instead of clearing the table.
const BOA_ASCII_CACHE_LEN: usize = 128;
const BOA_ASCII_CACHE_SLOTS: usize = 256;

thread_local! {
    static BOA_ASCII_STRS: RefCell<[Option<JsString>; BOA_ASCII_CACHE_SLOTS]> =
        const { RefCell::new([const { None }; BOA_ASCII_CACHE_SLOTS]) };
}

fn ascii_cache_slot(bytes: &[u8]) -> usize {
    let len = bytes.len();
    let mut hash = len.wrapping_mul(31);
    if let Some(&b) = bytes.first() {
        hash = hash.wrapping_mul(131).wrapping_add(usize::from(b));
    }
    if let Some(&b) = bytes.get(len >> 1) {
        hash = hash.wrapping_mul(131).wrapping_add(usize::from(b));
    }
    if let Some(&b) = bytes.last() {
        hash = hash.wrapping_mul(131).wrapping_add(usize::from(b));
    }
    (hash ^ (hash >> 8)) & (BOA_ASCII_CACHE_SLOTS - 1)
}

fn js_str_eq_ascii(s: &JsString, bytes: &[u8]) -> bool {
    if s.len() != bytes.len() {
        return false;
    }
    match s.as_str().variant() {
        JsStrVariant::Latin1(b) => b == bytes,
        JsStrVariant::Utf16(u) => u.iter().zip(bytes).all(|(&u, &b)| u == u16::from(b)),
    }
}

#[inline(never)]
fn ascii_buf_to_boa(len: usize, word_offset: usize) -> JsString {
    if len <= BOA_ASCII_CACHE_LEN {
        let mut bytes = [0u8; BOA_ASCII_CACHE_LEN];
        read_buf_bytes(&mut bytes[..len], word_offset);
        let key = &bytes[..len];
        let slot = ascii_cache_slot(key);
        if let Some(s) = BOA_ASCII_STRS.with(|cache| {
            let cache = cache.borrow();
            match &cache[slot] {
                Some(cached) if js_str_eq_ascii(cached, key) => Some(cached.clone()),
                _ => None,
            }
        }) {
            return s;
        }
        let s = JsString::from(JsStr::latin1(key));
        BOA_ASCII_STRS.with(|cache| cache.borrow_mut()[slot] = Some(s.clone()));
        return s;
    }
    let mut builder = Latin1JsStringBuilder::with_capacity(len);
    let mut chunk = [0u8; 64];
    let mut pos = 0usize;
    while pos < len {
        let n = (len - pos).min(chunk.len());
        read_buf_bytes(&mut chunk[..n], word_offset + pos / 4);
        builder.extend_from_slice(&chunk[..n]);
        pos += n;
    }
    builder.build_latin1()
}

const BOA_UTF16_CACHE_LEN: usize = 64;
const BOA_UTF16_CACHE_SLOTS: usize = 256;

thread_local! {
    static BOA_UTF16_STRS: RefCell<[Option<JsString>; BOA_UTF16_CACHE_SLOTS]> =
        const { RefCell::new([const { None }; BOA_UTF16_CACHE_SLOTS]) };
}

fn utf16_cache_slot(units: &[u16]) -> usize {
    let len = units.len();
    let mut hash = len.wrapping_mul(31);
    if let Some(&u) = units.first() {
        hash = hash.wrapping_mul(131).wrapping_add(usize::from(u));
    }
    if let Some(&u) = units.get(len >> 1) {
        hash = hash.wrapping_mul(131).wrapping_add(usize::from(u));
    }
    if let Some(&u) = units.last() {
        hash = hash.wrapping_mul(131).wrapping_add(usize::from(u));
    }
    (hash ^ (hash >> 8)) & (BOA_UTF16_CACHE_SLOTS - 1)
}

fn js_str_eq_units(s: &JsString, units: &[u16]) -> bool {
    if s.len() != units.len() {
        return false;
    }
    match s.as_str().variant() {
        JsStrVariant::Utf16(u) => u == units,
        JsStrVariant::Latin1(bytes) => bytes.iter().zip(units).all(|(&b, &u)| u16::from(b) == u),
    }
}

#[inline(never)]
fn utf16_buf_to_boa(len: usize) -> JsString {
    utf16_buf_at_to_boa(len, 0)
}

#[inline(never)]
fn utf16_buf_at_to_boa(len: usize, word_offset: usize) -> JsString {
    if len <= BOA_UTF16_CACHE_LEN {
        let mut units = [0u16; BOA_UTF16_CACHE_LEN];
        read_buf_units(&mut units[..len], word_offset);
        let key = &units[..len];
        let slot = utf16_cache_slot(key);
        if let Some(s) = BOA_UTF16_STRS.with(|cache| {
            let cache = cache.borrow();
            match &cache[slot] {
                Some(cached) if js_str_eq_units(cached, key) => Some(cached.clone()),
                _ => None,
            }
        }) {
            return s;
        }
        let s = JsString::from(key);
        BOA_UTF16_STRS.with(|cache| cache.borrow_mut()[slot] = Some(s.clone()));
        return s;
    }
    let mut builder = Utf16JsStringBuilder::with_capacity(len);
    let mut chunk = [0u16; 64];
    let mut pos = 0usize;
    while pos < len {
        let n = (len - pos).min(chunk.len());
        read_buf_units(&mut chunk[..n], word_offset + pos / 2);
        builder.extend_from_slice(&chunk[..n]);
        pos += n;
    }
    builder.build()
}

fn ascii_bytes_to_v8(bytes: &[u8]) -> JsValue {
    write_buf_ascii(bytes, BRIDGE_ASCII_MAX / 4);
    __ks_str_from_ascii_buf(bytes.len() as u32)
}

fn boa_string_to_v8_buf(s: &JsString) -> JsValue {
    let (tag, len) = write_boa_string_buf(s, 0);
    __ks_str_from_buf(tag, len)
}

const V8_LEASE_FLAGS_WORD: usize = 4;
const V8_LEASE_STATE_WORD: usize = 5;
const V8_LEASE_EPOCH_WORD: usize = 6;
const V8_LEASE_EXTRA_WORD: usize = 8;
const V8_INDEX_META_WORD: usize = 8;
const V8_CONSTRUCT_WORD: usize = 9;
const V8_EXTRA_STILL_PRESENT: u32 = 1;
const V8_EXTRA_SAFE_EXTENSIBLE: u32 = 2;
const V8_EXTRA_IS_PROTO: u32 = 4;
const V8_EXTRA_SET_DATA: u32 = 8;
const V8_EXTRA_WRITABLE: u32 = 16;
const V8_EXTRA_ENUMERABLE: u32 = 32;
const V8_EXTRA_CONFIGURABLE: u32 = 64;
const V8_LEASE_READ: u32 = 1;
const V8_LEASE_WRITABLE: u32 = 2;
const V8_LEASE_ENUMERABLE: u32 = 4;
const V8_LEASE_CONFIGURABLE: u32 = 8;
const V8_LEASE_OWN: u32 = 16;
const V8_LEASE_CLEAN: u32 = 32;
const V8_LEASE_PRESENT: u32 = 32;
const V8_LEASE_ABSENT: u32 = 64;
const V8_LEASE_PROTO: u32 = 128;
// Own accessor get/set ran Boa code and is never a cached value lease.
const V8_LEASE_ACCESSOR: u32 = 1024;
const V8_LEASE_DIRTY: u32 = 1;
const V8_LEASE_LIVE: u32 = 2;
const V8_LEASE_NEWVALS: u32 = 4;
const V8_LEASE_STRING_MAX: usize = 512;

#[inline]
pub(crate) fn ret_meta_load(word: usize) -> u32 {
    BRIDGE_RET_META[word].load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn ret_meta_set(word: usize, value: u32) {
    BRIDGE_RET_META[word].store(value, Ordering::Relaxed);
}

#[inline]
pub(crate) fn v8_lease_state() -> u32 {
    lease_state()
}

pub(crate) fn bridge_ret_meta_ptr() -> usize {
    BRIDGE_RET_META.as_ptr() as usize
}

// Argument pre-hydration buffer shared with the glue's module-private TypedArray view.
// Word 0 is the property count, words 1..2 the Boa handle, word 3 flags, then 4 words per
// property: Boa key id, tag | writable << 4, and two value words (f64 bits or string id).
const PREHYDRATE_MAX_PROPS: usize = 8;
const PREHYDRATE_WORDS: usize = 64;
static BRIDGE_PREHYDRATE: [AtomicU32; PREHYDRATE_WORDS] =
    [const { AtomicU32::new(0) }; PREHYDRATE_WORDS];
// Spare words past the property entries hold pins whose last prehydration V8
// never read, so the next call can skip rewriting those values.
const PREHYDRATE_COLD_COUNT_WORD: usize = 39;
const PREHYDRATE_COLD_BASE: usize = 40;
const PREHYDRATE_COLD_SLOTS: usize = 4;
const PREHYDRATE_COLD_STRIDE: usize = 3;

const NEW_OBJ_KEY_WORDS: usize = 32;
const NEW_OBJ_ENTRY_WORDS: usize = 4 + NEW_OBJ_KEY_WORDS;
// The two key-id tables are independent, so new keys cross as bounded UTF-16 without a JS call.
static BRIDGE_NEW_OBJ: [AtomicU32; 6 + PREHYDRATE_MAX_PROPS * NEW_OBJ_ENTRY_WORDS] =
    [const { AtomicU32::new(0) }; 6 + PREHYDRATE_MAX_PROPS * NEW_OBJ_ENTRY_WORDS];
const CONSTRUCT_MAX_PROPS: usize = 8;
const CONSTRUCT_ENTRY_WORDS: usize = 4;
// Boa->V8 construct pack: word 0 is the count, then key id, tag/flags, f64 lo and hi.
static BRIDGE_CONSTRUCT_PACK: [AtomicU32; 1 + CONSTRUCT_MAX_PROPS * CONSTRUCT_ENTRY_WORDS] =
    [const { AtomicU32::new(0) }; 1 + CONSTRUCT_MAX_PROPS * CONSTRUCT_ENTRY_WORDS];

pub(crate) fn bridge_construct_pack_ptr() -> usize {
    BRIDGE_CONSTRUCT_PACK.as_ptr() as usize
}

pub(crate) fn bridge_prehydrate_ptr() -> usize {
    BRIDGE_PREHYDRATE.as_ptr() as usize
}

// SmallScalarPlan wire buffer read by the glue's TypedArray view: header, constants,
// property key ids, steps, packed env props, then ASCII string constants.
const PLAN_BUF_WORDS: usize = 175;
const PLAN_WORD_FLAGS: usize = 0;
const PLAN_WORD_COUNTS: usize = 1;
const PLAN_WORD_CONST_COUNT: usize = 2;
const PLAN_WORD_ENV_LO: usize = 3;
const PLAN_WORD_ENV_HI: usize = 4;
const PLAN_WORD_ENV_PROP_COUNT: usize = 5;
const PLAN_CONSTS_BASE: usize = 6;
const PLAN_PROP_IDS_BASE: usize = 22;
const PLAN_STEPS_BASE: usize = 26;
const PLAN_ENV_PROPS_BASE: usize = 58;
const PLAN_ENV_PROPS_MAX: usize = 8;
const PLAN_ENV_PROP_STRIDE: usize = 4;
const PLAN_STR_CONSTS_BASE: usize = 90;
const PLAN_STR_CONST_STRIDE: usize = 20;
const PLAN_STR_CONST_MAX_BYTES: usize = 64;
const PLAN_WORD_EPOCH: usize = 170;
const PLAN_WORD_MATH_OK: usize = 171;
const PLAN_WORD_STR_SLICE_OK: usize = 172;
const PLAN_WORD_V8_MATH_IMUL_OK: usize = 173;
const PLAN_WORD_V8_EPOCH: usize = 174;
static BRIDGE_PLAN_BUF: [AtomicU32; PLAN_BUF_WORDS] = [const { AtomicU32::new(0) }; PLAN_BUF_WORDS];

const _: () = assert!(
    PLAN_ENV_PROPS_BASE + PLAN_ENV_PROPS_MAX * PLAN_ENV_PROP_STRIDE == PLAN_STR_CONSTS_BASE
);
const _: () = assert!(PLAN_STR_CONSTS_BASE + 4 * PLAN_STR_CONST_STRIDE <= PLAN_BUF_WORDS);
const _: () = assert!(PLAN_STR_CONST_MAX_BYTES <= (PLAN_STR_CONST_STRIDE - 1) * 4);

pub(crate) fn bridge_plan_buf_ptr() -> usize {
    let _ = BRIDGE_PLAN_BUF[PLAN_WORD_EPOCH].compare_exchange(
        0,
        1,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
    let _ = BRIDGE_PLAN_BUF[PLAN_WORD_MATH_OK].compare_exchange(
        0,
        1,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
    BRIDGE_PLAN_BUF.as_ptr() as usize
}

#[inline]
fn plan_buf_put(word: usize, value: u32) {
    BRIDGE_PLAN_BUF[word].store(value, Ordering::Relaxed);
}

thread_local! {
    static HAS_EXPORTED_MATH_PLAN: Cell<bool> = const { Cell::new(false) };
}

#[inline]
fn v8_str_slice_pristine() -> bool {
    (BRIDGE_PLAN_BUF[PLAN_WORD_STR_SLICE_OK].load(Ordering::Relaxed) & 1) != 0
}

#[inline]
fn v8_string_ctor_pristine() -> bool {
    (BRIDGE_PLAN_BUF[PLAN_WORD_STR_SLICE_OK].load(Ordering::Relaxed) & 2) != 0
}

#[inline]
fn v8_brand_ok_flag() -> bool {
    (BRIDGE_PLAN_BUF[PLAN_WORD_STR_SLICE_OK].load(Ordering::Relaxed) & 8) != 0
}

#[inline]
fn mark_v8_brand_ok() {
    BRIDGE_PLAN_BUF[PLAN_WORD_STR_SLICE_OK].fetch_or(8, Ordering::Relaxed);
}

#[inline]
fn plan_v8_math_imul_ok() -> bool {
    BRIDGE_PLAN_BUF[PLAN_WORD_V8_MATH_IMUL_OK].load(Ordering::Relaxed) == 1
}

#[inline]
pub(crate) fn sync_plan_math_ok(ctx: &Context) {
    if HAS_EXPORTED_MATH_PLAN.with(Cell::get) {
        BRIDGE_PLAN_BUF[PLAN_WORD_MATH_OK].store(
            u32::from(boa_engine::vm::ks_math_imul_pristine(ctx)),
            Ordering::Relaxed,
        );
    }
}

#[inline]
fn clear_prehydrate() {
    BRIDGE_PREHYDRATE[0].store(0, Ordering::Relaxed);
}

#[inline]
fn lease_state() -> u32 {
    BRIDGE_RET_META[V8_LEASE_STATE_WORD].load(Ordering::Relaxed)
}

#[inline]
fn lease_dirty_pending() -> bool {
    lease_state() & V8_LEASE_DIRTY != 0
}

// V8->Boa lease keys currently held in JS, as a 512-bit hash set cleared on epoch bumps.
const V8_LEASED_KEY_BLOOM_WORDS: usize = 8;
const V8_LEASED_KEY_BLOOM_BITS: usize = V8_LEASED_KEY_BLOOM_WORDS * 64;

thread_local! {
    static V8_LEASED_KEY_BLOOM: RefCell<[u64; V8_LEASED_KEY_BLOOM_WORDS]> =
        const { RefCell::new([0; V8_LEASED_KEY_BLOOM_WORDS]) };
    static V8_LEASED_KEY_UNKNOWN: Cell<bool> = const { Cell::new(false) };
}

#[inline]
fn leased_key_hash(key: &JsString) -> u64 {
    // Hash code units so Latin-1 and UTF-16 views of one string agree.
    let mut hash: u64 = 0x2545_f491_4f6c_dd1d;
    match key.as_str().variant() {
        JsStrVariant::Latin1(bytes) => {
            for &b in bytes {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x100_0000_01b3);
            }
        }
        JsStrVariant::Utf16(units) => {
            for &u in units {
                hash ^= u64::from(u);
                hash = hash.wrapping_mul(0x100_0000_01b3);
            }
        }
    }
    hash ^= (key.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    if hash == 0 {
        1
    } else {
        hash
    }
}

#[inline]
fn mark_leased_key_hash(hash: u64) {
    let bit = (hash as usize) & (V8_LEASED_KEY_BLOOM_BITS - 1);
    V8_LEASED_KEY_BLOOM.with(|cell| {
        cell.borrow_mut()[bit >> 6] |= 1u64 << (bit & 63);
    });
}

#[inline]
fn mark_leased_key(key: &JsString) {
    mark_leased_key_hash(leased_key_hash(key));
}

#[inline]
fn mark_leased_property_key(pk: &PropertyKey) {
    match pk {
        PropertyKey::String(s) => mark_leased_key(s),
        PropertyKey::Index(i) => mark_leased_key(&JsString::from(i.get())),
        PropertyKey::Symbol(_) => {}
    }
}

fn mark_leased_key_id(key_id: u32) {
    if key_id == 0 {
        return;
    }
    let marked = BRIDGE_KEY_TABLE.with(|t| {
        let table = t.borrow();
        if let Some(Some(pk)) = table.get(key_id as usize) {
            mark_leased_property_key(pk);
            true
        } else {
            false
        }
    });
    if !marked {
        V8_LEASED_KEY_UNKNOWN.with(|c| c.set(true));
    }
}

#[inline]
fn clear_v8_leased_key_bloom() {
    V8_LEASED_KEY_BLOOM.with(|cell| cell.borrow_mut().fill(0));
    V8_LEASED_KEY_UNKNOWN.with(|c| c.set(false));
}

#[inline]
fn leased_key_maybe_live(key: &JsString) -> bool {
    if V8_LEASED_KEY_UNKNOWN.with(Cell::get) {
        return true;
    }
    let bit = (leased_key_hash(key) as usize) & (V8_LEASED_KEY_BLOOM_BITS - 1);
    V8_LEASED_KEY_BLOOM.with(|cell| (cell.borrow()[bit >> 6] >> (bit & 63)) & 1 != 0)
}

#[inline]
fn v8_boa_lease_flush_all() {
    __ks_boa_lease_flush();
    clear_v8_leased_key_bloom();
}

#[inline]
fn mark_get_lease_key_id(key_id: u32) {
    if BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed) & V8_LEASE_READ != 0 {
        mark_leased_key_id(key_id);
    }
}

#[inline]
fn mark_get_lease_property_key(pk: &PropertyKey) {
    if BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed) & V8_LEASE_READ != 0 {
        mark_leased_property_key(pk);
    }
}

#[inline]
fn bump_lease_epoch() {
    let next = BRIDGE_RET_META[V8_LEASE_EPOCH_WORD]
        .load(Ordering::Relaxed)
        .wrapping_add(1);
    if next == 0 {
        v8_boa_lease_flush_all();
    } else {
        BRIDGE_RET_META[V8_LEASE_EPOCH_WORD].store(next, Ordering::Relaxed);
        clear_v8_leased_key_bloom();
    }
}

#[inline]
fn bump_plan_epoch() {
    let next = BRIDGE_PLAN_BUF[PLAN_WORD_EPOCH]
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1);
    if next == 0 {
        BRIDGE_PLAN_BUF[PLAN_WORD_EPOCH].store(1, Ordering::Relaxed);
    }
}

#[inline]
fn flush_pending_and_bump_epoch() {
    let state = lease_state();
    if state == 0 {
        return;
    }
    if state & V8_LEASE_DIRTY != 0 {
        v8_boa_lease_flush_all();
    } else {
        debug_assert!(state & V8_LEASE_LIVE != 0);
        BRIDGE_RET_META[V8_LEASE_STATE_WORD].store(0, Ordering::Relaxed);
        bump_lease_epoch();
    }
}

// Batched enumerable-key buffer shared with the glue: word 0 holds the count, then ids.
const KEY_BUF_CAP: usize = 128;
static KEY_BUF: [AtomicU32; KEY_BUF_CAP + 1] = [const { AtomicU32::new(0) }; KEY_BUF_CAP + 1];

pub(crate) fn bridge_key_buf_ptr() -> usize {
    KEY_BUF.as_ptr() as usize
}

thread_local! {
    static KEY_BUF_BUSY: Cell<bool> = const { Cell::new(false) };
}

const BOA_LEASE_READ: u32 = 1;
const BOA_LEASE_WRITABLE: u32 = 2;
const BOA_LEASE_ENUMERABLE: u32 = 4;
const BOA_LEASE_CONFIGURABLE: u32 = 8;
const BOA_LEASE_FALLBACK_RAN: u32 = 16;
const BOA_LEASE_OBJ_INELIGIBLE: u32 = 32;
const BOA_LEASE_KEY_INELIGIBLE: u32 = 64;
const BOA_LEASE_VIRTUAL: u32 = 128;
const BOA_LEASE_INHERITED: u32 = 256;
const BOA_LEASE_V8_FN: u32 = 512;
const BOA_LEASE_ABSENT_CREATABLE: u32 = 1024;
const PROP_LEASE_STRINGS: usize = 64;
const PROP_LEASE_STRING_MAX: usize = 512;
const ENUM_LEASE_KEYS: usize = 64;
const PROTO_CACHE_SLOTS: usize = 64;
const HAS_LEASE_SLOTS: usize = 256;
const HAS_LEASE_KEYS: usize = 8;
const PROTO_SLOT_CAP: usize = 256;
const BOA_STATE_DIRTY: u16 = 1;
const BOA_STATE_LIVE: u16 = 2;
const BOA_STATE_VALUE: u16 = 4;
const BOA_STATE_PROTO: u16 = 8;
const BOA_STATE_NEG: u16 = 16;
const BOA_STATE_IDX: u16 = 32;
const BOA_STATE_STRINGS: u16 = 64;
const BOA_STATE_ENUM: u16 = 128;
const BOA_STATE_HAS: u16 = 256;
const BOA_STATE_INHERITED: u16 = 512;
const BOA_STATE_PURE_CTOR: u16 = 1024;

thread_local! {
    static BOA_TO_V8_STATE: Cell<u16> = const { Cell::new(0) };
    static V8_CTOR_CACHE_EPOCH: Cell<u32> = const { Cell::new(1) };
    static BOA_TO_V8_EPOCH: Cell<u32> = const { Cell::new(1) };
    static BOA_TO_V8_ENUM_EPOCH: Cell<u32> = const { Cell::new(1) };
    static BOA_TO_V8_FOR_IN_EPOCH: Cell<u32> = const { Cell::new(1) };
    static BOA_TO_V8_HAS_EPOCH: Cell<u32> = const { Cell::new(1) };
    static HAS_TRAP_SEEN: Cell<bool> = const { Cell::new(false) };
    static BOA_TO_V8_NEG_EPOCH: Cell<u32> = const { Cell::new(1) };
    static NEG_LEASES_LIVE: Cell<bool> = const { Cell::new(false) };
    static BOA_TO_V8_PROTO_EPOCH: Cell<u32> = const { Cell::new(1) };
    static PROTO_KEY_GEN: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    static HAS_KEY_GEN: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

#[derive(Clone, Copy, Default)]
struct InstanceofEntry {
    lhs_slot: u32,
    rhs_slot: u32,
    epoch: u32,
    result: bool,
}

const INSTANCEOF_CACHE_CAP: usize = 16;
const INSTANCEOF_EMPTY: InstanceofEntry = InstanceofEntry {
    lhs_slot: 0,
    rhs_slot: 0,
    epoch: 0,
    result: false,
};

thread_local! {
    static INSTANCEOF_CACHE: RefCell<[InstanceofEntry; INSTANCEOF_CACHE_CAP]> =
        const { RefCell::new([INSTANCEOF_EMPTY; INSTANCEOF_CACHE_CAP]) };
    static INSTANCEOF_NEXT: Cell<usize> = const { Cell::new(0) };
}

fn instanceof_cache_lookup(lhs_slot: u32, rhs_slot: u32, epoch: u32) -> Option<bool> {
    INSTANCEOF_CACHE.with(|cell| {
        let cache = cell.borrow();
        for entry in cache.iter() {
            if entry.epoch == epoch && entry.lhs_slot == lhs_slot && entry.rhs_slot == rhs_slot {
                return Some(entry.result);
            }
        }
        None
    })
}

fn instanceof_cache_record(lhs_slot: u32, rhs_slot: u32, epoch: u32, result: bool) {
    if epoch == 0 {
        return;
    }
    INSTANCEOF_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        for entry in cache.iter_mut() {
            if entry.lhs_slot == lhs_slot && entry.rhs_slot == rhs_slot {
                *entry = InstanceofEntry {
                    lhs_slot,
                    rhs_slot,
                    epoch,
                    result,
                };
                return;
            }
        }
        let mut idx = INSTANCEOF_NEXT.with(Cell::get) % INSTANCEOF_CACHE_CAP;
        for (i, entry) in cache.iter().enumerate() {
            if entry.epoch == 0 {
                idx = i;
                break;
            }
        }
        cache[idx] = InstanceofEntry {
            lhs_slot,
            rhs_slot,
            epoch,
            result,
        };
        INSTANCEOF_NEXT.with(|c| c.set((idx + 1) % INSTANCEOF_CACHE_CAP));
    });
}

fn clear_instanceof_cache_slot(slot: u32) {
    INSTANCEOF_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        for entry in cache.iter_mut() {
            if entry.lhs_slot == slot || entry.rhs_slot == slot {
                *entry = INSTANCEOF_EMPTY;
            }
        }
    });
}

#[inline]
pub(crate) fn boa_to_v8_epoch() -> u32 {
    BOA_TO_V8_EPOCH.with(Cell::get)
}

#[inline]
fn bump_v8_ctor_cache_epoch() {
    V8_CTOR_CACHE_EPOCH.with(|c| {
        let next = c.get().wrapping_add(1);
        let v = if next == 0 { 1 } else { next };
        c.set(v);
        BRIDGE_PLAN_BUF[PLAN_WORD_V8_EPOCH].store(v, Ordering::Relaxed);
    });
}

#[inline]
fn boa_to_v8_for_in_epoch() -> u32 {
    BOA_TO_V8_FOR_IN_EPOCH.with(Cell::get)
}

#[inline]
fn bump_for_in_epoch() {
    BOA_TO_V8_FOR_IN_EPOCH.with(bump_epoch);
}

#[inline]
fn boa_state() -> u16 {
    BOA_TO_V8_STATE.with(Cell::get)
}

#[inline]
fn value_leases_live() -> bool {
    boa_state() & (BOA_STATE_VALUE | BOA_STATE_STRINGS) != 0
}

#[inline]
fn proto_leases_live() -> bool {
    boa_state() & BOA_STATE_PROTO != 0
}

#[inline]
fn neg_leases_live() -> bool {
    NEG_LEASES_LIVE.with(Cell::get)
}

#[inline]
pub(crate) fn index_leases_live() -> bool {
    boa_state() & BOA_STATE_IDX != 0
}

#[inline]
pub(crate) fn boa_lease_mark_dirty() {
    BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_DIRTY | BOA_STATE_LIVE));
}

#[inline]
pub(crate) fn mark_positive_lease_live() {
    BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_LIVE | BOA_STATE_VALUE));
}

#[inline]
pub(crate) fn mark_index_lease_live() {
    BOA_TO_V8_STATE.with(|c| {
        c.set(c.get() | BOA_STATE_LIVE | BOA_STATE_VALUE | BOA_STATE_IDX);
    });
}

#[inline]
fn mark_enum_lease_live() {
    BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_LIVE | BOA_STATE_ENUM));
}

#[inline]
fn mark_has_lease_live() {
    BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_LIVE | BOA_STATE_HAS));
}

#[inline]
fn mark_proto_cache_live() {
    BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_LIVE | BOA_STATE_PROTO));
}

#[inline]
fn mark_string_lease_live() {
    BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_LIVE | BOA_STATE_STRINGS));
}

#[inline]
pub(crate) fn flush_boa_to_v8_leases() {
    let state = boa_state();
    let for_in_live = ENTRY.with(|c| c.get().flags & FLAG_FOR_IN_LIVE != 0);
    if for_in_live || state & BOA_STATE_ENUM != 0 {
        bump_for_in_epoch();
    }
    if state != 0 {
        flush_boa_to_v8_leases_slow(true);
    }
}

struct HasLeaseEntry {
    key_id: u32,
    key_gen: u32,
    present: bool,
    creatable: bool,
}

struct HasLeaseSlot {
    slot: u32,
    epoch: u32,
    entries: Vec<HasLeaseEntry>,
}

#[derive(Clone, Copy)]
struct ProtoCacheEntry {
    slot: u32,
    epoch: u32,
    kind: u8,
    weak: u64,
}

const PROTO_KIND_EMPTY: u8 = 0;
const PROTO_KIND_NULL: u8 = 1;
const PROTO_KIND_WEAK: u8 = 2;

impl ProtoCacheEntry {
    const EMPTY: Self = Self {
        slot: 0,
        epoch: 0,
        kind: PROTO_KIND_EMPTY,
        weak: 0,
    };
}

struct ProtoCache {
    entries: [ProtoCacheEntry; PROTO_CACHE_SLOTS],
}

impl ProtoCache {
    const fn new() -> Self {
        Self {
            entries: [ProtoCacheEntry::EMPTY; PROTO_CACHE_SLOTS],
        }
    }
}

thread_local! {
    static PROP_LEASES: PropLeaseTable = const { PropLeaseTable::new() };
    static BOA_LEASE_STRINGS: RefCell<Vec<JsString>> = const { RefCell::new(Vec::new()) };
    static NEG_LEASES: RefCell<NegLeaseTable> = const { RefCell::new(NegLeaseTable::new()) };
    static ENUM_LEASES: RefCell<EnumLeaseTable<JsString>> =
        const { RefCell::new(EnumLeaseTable::new()) };
    static PROTO_CACHE: RefCell<ProtoCache> = const { RefCell::new(ProtoCache::new()) };
    static HAS_LEASES: RefCell<[Option<Box<HasLeaseSlot>>; HAS_LEASE_SLOTS]> =
        const { RefCell::new([const { None }; HAS_LEASE_SLOTS]) };
    static PROTO_SLOTS: RefCell<ProtoSlotSet> = const { RefCell::new(ProtoSlotSet::new()) };
}

struct ProtoSlotSet {
    slots: Vec<u32>,
    overflow: bool,
}

impl ProtoSlotSet {
    const fn new() -> Self {
        Self {
            slots: Vec::new(),
            overflow: false,
        }
    }
}

fn mark_proto_slot(slot: u32) {
    if slot == 0 {
        return;
    }
    PROTO_SLOTS.with(|cell| {
        let mut set = cell.borrow_mut();
        if set.overflow || set.slots.contains(&slot) {
            return;
        }
        if set.slots.len() >= PROTO_SLOT_CAP {
            set.overflow = true;
            set.slots.clear();
            return;
        }
        set.slots.push(slot);
    });
}

fn slot_is_proto(slot: u32) -> bool {
    if slot == 0 {
        return false;
    }
    PROTO_SLOTS.with(|cell| {
        let set = cell.borrow();
        set.overflow || set.slots.contains(&slot)
    })
}

fn read_key_gen(cell: &'static std::thread::LocalKey<RefCell<Vec<u32>>>, key_id: u32) -> u32 {
    cell.with(|c| c.borrow().get(key_id as usize).copied().unwrap_or(0))
}

fn bump_key_gen(cell: &'static std::thread::LocalKey<RefCell<Vec<u32>>>, key_id: u32) {
    if key_id == 0 || key_id > 4096 {
        return;
    }
    cell.with(|c| {
        let mut gens = c.borrow_mut();
        let idx = key_id as usize;
        if gens.len() <= idx {
            gens.resize(idx + 1, 0);
        }
        gens[idx] = gens[idx].wrapping_add(1);
    });
}

#[inline]
fn proto_key_gen(key_id: u32) -> u32 {
    read_key_gen(&PROTO_KEY_GEN, key_id)
}

#[inline]
fn has_key_gen(key_id: u32) -> u32 {
    read_key_gen(&HAS_KEY_GEN, key_id)
}

#[inline]
fn bump_proto_key_gen(key_id: u32) {
    if boa_state() & BOA_STATE_INHERITED != 0 {
        bump_key_gen(&PROTO_KEY_GEN, key_id);
    }
}

#[inline]
fn bump_has_key_gen(key_id: u32) {
    bump_key_gen(&HAS_KEY_GEN, key_id);
}

#[inline]
fn lease_val_set_args(v: LeaseVal) -> (u32, f64) {
    match v.tag {
        LV_UNDEF => (0, 0.0),
        LV_NULL => (1, 0.0),
        LV_FALSE => (2, 0.0),
        LV_TRUE => (3, 0.0),
        LV_NUM => (4, f64::from_bits(v.bits)),
        LV_STR => (15, f64::from(v.bits as u32)),
        LV_OBJ => (13, f64::from(v.aux)),
        _ => (0, 0.0),
    }
}

// Zero permanently disables a cache after wrap, so an old epoch cannot reappear.
fn bump_epoch(c: &Cell<u32>) {
    let epoch = c.get();
    if epoch != 0 {
        c.set(epoch.wrapping_add(1));
    }
}

fn boa_lease_string_push(s: JsString) -> Option<u32> {
    BOA_LEASE_STRINGS.with(|cell| {
        let mut strings = cell.borrow_mut();
        if strings.len() >= PROP_LEASE_STRINGS {
            return None;
        }
        let aux = strings.len() as u32;
        strings.push(s);
        mark_string_lease_live();
        Some(aux)
    })
}

fn boa_lease_string_get(aux: u32) -> Option<JsString> {
    BOA_LEASE_STRINGS.with(|cell| cell.borrow().get(aux as usize).cloned())
}

fn boa_lease_string_replace(aux: u32, s: JsString) -> bool {
    BOA_LEASE_STRINGS.with(|cell| {
        let mut strings = cell.borrow_mut();
        let Some(slot) = strings.get_mut(aux as usize) else {
            return false;
        };
        *slot = s;
        true
    })
}

fn reset_lease_epochs(state: u16) {
    proto_method_pack_cache_clear();
    if state & (BOA_STATE_VALUE | BOA_STATE_IDX | BOA_STATE_STRINGS) != 0 {
        BOA_TO_V8_EPOCH.with(bump_epoch);
        bump_v8_ctor_cache_epoch();
        if state & BOA_STATE_STRINGS != 0 {
            BOA_LEASE_STRINGS.with(|cell| cell.borrow_mut().clear());
        }
        if state & BOA_STATE_IDX != 0 {
            super::index_lease::invalidate_all();
        }
    }
    if state & BOA_STATE_PROTO != 0 {
        BOA_TO_V8_PROTO_EPOCH.with(bump_epoch);
    }
    if state & BOA_STATE_ENUM != 0 {
        BOA_TO_V8_ENUM_EPOCH.with(bump_epoch);
    }
    if state & BOA_STATE_HAS != 0 {
        BOA_TO_V8_HAS_EPOCH.with(bump_epoch);
    }
}

// Callers must flush dirty writes before invalidating their epoch.
pub(crate) fn invalidate_value_leases() {
    bump_for_in_epoch();
    bump_v8_ctor_cache_epoch();
    clear_v8_plan_str_slice_ok();
    clear_v8_pure_ctor_cache();
    let state = boa_state();
    debug_assert_eq!(state & BOA_STATE_DIRTY, 0);
    if state & (BOA_STATE_VALUE | BOA_STATE_STRINGS) != 0 {
        PROP_LEASES.with(|cell| cell.borrow_mut().clear_recorded());
        BOA_TO_V8_EPOCH.with(bump_epoch);
        if state & BOA_STATE_STRINGS != 0 {
            BOA_LEASE_STRINGS.with(|cell| cell.borrow_mut().clear());
        }
        BOA_TO_V8_STATE.with(|c| {
            c.set(c.get() & !(BOA_STATE_VALUE | BOA_STATE_STRINGS | BOA_STATE_INHERITED));
        });
    }
    if state & BOA_STATE_IDX != 0 {
        super::index_lease::invalidate_all();
        BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_IDX));
    }
    if state & BOA_STATE_ENUM != 0 {
        BOA_TO_V8_ENUM_EPOCH.with(bump_epoch);
        BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_ENUM));
    }
    if state & BOA_STATE_HAS != 0 {
        BOA_TO_V8_HAS_EPOCH.with(bump_epoch);
        BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_HAS));
    }
}

fn invalidate_enum_leases() {
    bump_for_in_epoch();
    if boa_state() & BOA_STATE_ENUM == 0 {
        return;
    }
    BOA_TO_V8_ENUM_EPOCH.with(bump_epoch);
    BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_ENUM));
}

fn invalidate_index_leases() {
    if boa_state() & BOA_STATE_IDX == 0 {
        return;
    }
    super::index_lease::invalidate_all();
    BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_IDX));
}

fn invalidate_has_leases() {
    if boa_state() & BOA_STATE_HAS == 0 {
        return;
    }
    BOA_TO_V8_HAS_EPOCH.with(bump_epoch);
    BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_HAS));
}

#[inline]
pub(crate) fn invalidate_proto_cache() {
    bump_v8_ctor_cache_epoch();
    clear_v8_pure_ctor_cache();
    if proto_leases_live() {
        BOA_TO_V8_PROTO_EPOCH.with(bump_epoch);
        BOA_TO_V8_NEG_EPOCH.with(bump_epoch);
        NEG_LEASES_LIVE.with(|c| c.set(false));
        BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_PROTO));
    }
    invalidate_has_leases();
}

const DIRTY_BATCH_CAP: usize = 24;
const _: () = assert!(DIRTY_BATCH_CAP * 5 <= PLAN_BUF_WORDS);

fn pack_dirty_entry(base: usize, slot: u32, key: u32, val: LeaseVal) {
    plan_buf_put(base, slot);
    plan_buf_put(base + 1, key);
    plan_buf_put(base + 2, u32::from(val.tag));
    if val.tag == LV_STR {
        plan_buf_put(base + 3, val.bits as u32);
        plan_buf_put(base + 4, 0);
    } else if val.tag == LV_NUM {
        plan_buf_put(base + 3, val.bits as u32);
        plan_buf_put(base + 4, (val.bits >> 32) as u32);
    } else {
        plan_buf_put(base + 3, 0);
        plan_buf_put(base + 4, 0);
    }
}

fn pack_dirty_batch(batch: &[(u32, u32, LeaseVal)]) {
    for (i, &(slot, key, val)) in batch.iter().enumerate() {
        pack_dirty_entry(i * 5, slot, key, val);
    }
}

fn try_pack_dirty_batch_with_strings(batch: &[(u32, u32, LeaseVal)]) -> bool {
    const STR_BUF_START: usize = 2048;
    const STR_BUF_END: usize = 4096;
    const STR_MAX_LEN: usize = 1024;
    let mut str_byte_off = STR_BUF_START;
    for (i, &(slot, key, val)) in batch.iter().enumerate() {
        if val.tag != LV_BOA_STR {
            pack_dirty_entry(i * 5, slot, key, val);
            continue;
        }
        let Some(s) = boa_lease_string_get(val.aux) else {
            return false;
        };
        if s.len() > STR_MAX_LEN {
            return false;
        }
        let bytes_needed = match s.as_str().variant() {
            JsStrVariant::Latin1(b) if b.is_ascii() => b.len(),
            _ => s.len() * 2,
        };
        let aligned = (bytes_needed + 3) & !3;
        if str_byte_off + aligned > STR_BUF_END {
            return false;
        }
        let (stag, slen) = write_boa_string_buf(&s, str_byte_off);
        let flag = slen
            | match stag {
                ARG_SCRATCH_UTF16_VALID => 0x1_0000,
                ARG_SCRATCH_UTF16 => 0x8000,
                _ => 0,
            };
        let base = i * 5;
        plan_buf_put(base, slot);
        plan_buf_put(base + 1, key);
        plan_buf_put(base + 2, u32::from(LV_BOA_STR));
        plan_buf_put(base + 3, str_byte_off as u32);
        plan_buf_put(base + 4, flag);
        str_byte_off += aligned;
    }
    true
}

fn flush_dirty_props_individually(dirty: &[(u32, u32, LeaseVal)]) -> bool {
    let pending_props: Vec<_> = dirty
        .iter()
        .map(|&(slot, key, val)| {
            let string = if val.tag == LV_BOA_STR {
                boa_lease_string_get(val.aux)
            } else {
                None
            };
            (slot, key, val, string)
        })
        .collect();
    let mut clean = true;
    for (slot_id, key_id, val, string) in pending_props {
        if let Some(string) = string {
            let (tag, len) = write_boa_string_buf(&string, 2048);
            let flag = len
                | match tag {
                    ARG_SCRATCH_UTF16_VALID => 0x1_0000,
                    ARG_SCRATCH_UTF16 => 0x8000,
                    _ => 0,
                };
            let saved_flags = BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed);
            let res = __ks_v8_set_id_str_buf_direct(slot_id, key_id, flag);
            BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(saved_flags, Ordering::Relaxed);
            if res == 2 {
                let _ = host_throw_stashed();
                clean = false;
            } else if res != 1 || slot_is_proto(slot_id) {
                clean = false;
            }
        } else if val.tag == LV_STR {
            let saved_flags = BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed);
            let res = __ks_v8_set_id_direct(
                slot_id,
                key_id,
                ARG_TAG_CACHED_STR,
                f64::from(val.bits as u32),
            );
            BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(saved_flags, Ordering::Relaxed);
            if res == 2 {
                let _ = host_throw_stashed();
                clean = false;
            } else if res != 1 || slot_is_proto(slot_id) {
                clean = false;
            }
        } else {
            let saved_flags = BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed);
            BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(0, Ordering::Relaxed);
            let (tag, num) = lease_val_set_args(val);
            let res = __ks_v8_set_id(slot_id, key_id, tag, num);
            let ran = BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed);
            let extra = BRIDGE_RET_META[V8_LEASE_EXTRA_WORD].load(Ordering::Relaxed);
            BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(saved_flags, Ordering::Relaxed);
            if res == 2 {
                let _ = host_throw_stashed();
                clean = false;
            } else if res != 1 || ran != 0 || (extra & V8_EXTRA_IS_PROTO) != 0 {
                clean = false;
            }
        }
    }
    clean
}

// Packs dirty scalar writes for a direct get to flush in the same V8 crossing.
fn try_pack_dirty_batch_for_direct() -> Option<u32> {
    let state = boa_state();
    if state & BOA_STATE_DIRTY == 0
        || state & (BOA_STATE_STRINGS | BOA_STATE_IDX) != 0
        || lease_state() != 0
    {
        return None;
    }
    let mut batch = [(
        0u32,
        0u32,
        LeaseVal {
            tag: 0,
            aux: 0,
            bits: 0,
        },
    ); DIRTY_BATCH_CAP];
    let count =
        PROP_LEASES.with(|cell| cell.borrow_mut().take_dirty_batch(&mut batch, false))?;
    BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_DIRTY));
    if count == 0 {
        return None;
    }
    pack_dirty_batch(&batch[..count]);
    Some(count as u32)
}

#[cold]
#[inline(never)]
fn flush_boa_to_v8_leases_slow(invalidate: bool) {
    let mut batch = [(
        0u32,
        0u32,
        LeaseVal {
            tag: 0,
            aux: 0,
            bits: 0,
        },
    ); DIRTY_BATCH_CAP];
    let batch_len =
        PROP_LEASES.with(|cell| cell.borrow_mut().take_dirty_batch(&mut batch, true));
    BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_DIRTY));
    // Clean writebacks without user JS leave every other lease valid; skip the epoch clear.
    let mut clean = true;
    if let Some(count) = batch_len {
        if count > 0 {
            let any_proto = batch[..count]
                .iter()
                .any(|&(slot, _, _)| slot_is_proto(slot));
            if try_pack_dirty_batch_with_strings(&batch[..count]) {
                let saved_flags = BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed);
                let res = __ks_v8_flush_dirty_batch(count as u32);
                BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(saved_flags, Ordering::Relaxed);
                if res == 2 {
                    let _ = host_throw_stashed();
                    clean = false;
                } else if res != 1 || any_proto {
                    clean = false;
                }
            } else {
                clean = flush_dirty_props_individually(&batch[..count]);
            }
        }
    } else {
        let dirty = PROP_LEASES.with(|cell| cell.borrow_mut().take_dirty());
        clean = flush_dirty_props_individually(&dirty);
    }
    let wrote_index = super::index_lease::flush_dirty();
    let state = boa_state();
    if state & BOA_STATE_VALUE != 0 {
        PROP_LEASES.with(|cell| cell.borrow_mut().clear_recorded());
    }
    if !invalidate && !wrote_index && clean && state & BOA_STATE_DIRTY == 0 {
        return;
    }
    BOA_TO_V8_STATE.with(|c| c.set(0));
    reset_lease_epochs(state);
}

#[inline]
fn prop_lease_lookup(slot: u32, key_id: u32) -> Option<(LeaseVal, u8)> {
    if !value_leases_live() {
        return None;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    let hit = PROP_LEASES.with(|cell| cell.borrow_mut().lookup(slot, key_id, epoch))?;
    if hit.flags & PROP_FLAG_INHERITED != 0 {
        let proto_epoch = BOA_TO_V8_PROTO_EPOCH.with(Cell::get);
        if proto_epoch == 0
            || hit.proto_epoch != proto_epoch
            || hit.key_gen != proto_key_gen(key_id)
        {
            return None;
        }
    }
    Some((hit.val, hit.flags))
}

#[inline]
fn prop_lease_lookup_negative(slot: u32, key_id: u32) -> bool {
    if !neg_leases_live() {
        return false;
    }
    let epoch = BOA_TO_V8_NEG_EPOCH.with(Cell::get);
    NEG_LEASES.with(|cell| cell.borrow().lookup(slot, key_id, epoch))
}

#[inline]
fn prop_lease_lookup_negative_state(slot: u32, key_id: u32) -> u8 {
    if !neg_leases_live() {
        return 0;
    }
    let epoch = BOA_TO_V8_NEG_EPOCH.with(Cell::get);
    NEG_LEASES.with(|cell| cell.borrow().lookup_negative_state(slot, key_id, epoch))
}

fn prop_lease_mark_negative_plan_rejected(slot: u32, key_id: u32) {
    if !neg_leases_live() {
        return;
    }
    let epoch = BOA_TO_V8_NEG_EPOCH.with(Cell::get);
    NEG_LEASES.with(|cell| {
        cell.borrow_mut()
            .mark_negative_plan_rejected(slot, key_id, epoch)
    });
}

fn prop_lease_record_negative(slot: u32, key_id: u32, obj_ineligible: bool) {
    let epoch = BOA_TO_V8_NEG_EPOCH.with(Cell::get);
    if epoch == 0 {
        return;
    }
    NEG_LEASES.with(|cell| {
        cell.borrow_mut()
            .record(slot, key_id, epoch, obj_ineligible)
    });
    NEG_LEASES_LIVE.with(|c| c.set(true));
}

fn prop_lease_clear_negative(slot: u32, key_id: u32) {
    if !neg_leases_live() {
        return;
    }
    NEG_LEASES.with(|cell| cell.borrow_mut().clear_key(slot, key_id));
}

fn prop_lease_clear_negative_slot(slot: u32) {
    v8_plan_clear_slot(slot);
    if !neg_leases_live() {
        return;
    }
    NEG_LEASES.with(|cell| cell.borrow_mut().clear_slot(slot));
}

fn has_lease_lookup(slot: u32, key_id: u32) -> Option<(bool, bool)> {
    if boa_state() & BOA_STATE_HAS == 0 {
        return None;
    }
    let epoch = BOA_TO_V8_HAS_EPOCH.with(Cell::get);
    if epoch == 0 || key_id == 0 {
        return None;
    }
    let gen = has_key_gen(key_id);
    let bi = (slot as usize) & (HAS_LEASE_SLOTS - 1);
    HAS_LEASES.with(|cell| {
        let table = cell.borrow();
        let bucket = table[bi].as_ref()?;
        if bucket.slot != slot || bucket.epoch != epoch {
            return None;
        }
        bucket
            .entries
            .iter()
            .find(|e| e.key_id == key_id && e.key_gen == gen)
            .map(|e| (e.present, e.creatable))
    })
}

fn has_lease_record(slot: u32, key_id: u32, present: bool, creatable: bool) {
    if !HAS_TRAP_SEEN.with(Cell::get) {
        return;
    }
    let epoch = BOA_TO_V8_HAS_EPOCH.with(Cell::get);
    if epoch == 0 || key_id == 0 {
        return;
    }
    let gen = has_key_gen(key_id);
    let bi = (slot as usize) & (HAS_LEASE_SLOTS - 1);
    HAS_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        let bucket = table[bi].get_or_insert_with(|| {
            Box::new(HasLeaseSlot {
                slot,
                epoch,
                entries: Vec::new(),
            })
        });
        if bucket.slot != slot || bucket.epoch != epoch {
            bucket.slot = slot;
            bucket.epoch = epoch;
            bucket.entries.clear();
        }
        if let Some(e) = bucket.entries.iter_mut().find(|e| e.key_id == key_id) {
            e.key_gen = gen;
            e.present = present;
            e.creatable = creatable;
            mark_has_lease_live();
            return;
        }
        if bucket.entries.len() < HAS_LEASE_KEYS {
            bucket.entries.push(HasLeaseEntry {
                key_id,
                key_gen: gen,
                present,
                creatable,
            });
            mark_has_lease_live();
        }
    });
}

fn has_lease_remove(slot: u32, key_id: u32) {
    if boa_state() & BOA_STATE_HAS == 0 {
        return;
    }
    let epoch = BOA_TO_V8_HAS_EPOCH.with(Cell::get);
    if epoch == 0 {
        return;
    }
    let bi = (slot as usize) & (HAS_LEASE_SLOTS - 1);
    HAS_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        let Some(bucket) = table[bi].as_mut() else {
            return;
        };
        if bucket.slot != slot || bucket.epoch != epoch {
            return;
        }
        bucket.entries.retain(|e| e.key_id != key_id);
    });
}

fn prop_lease_prepare(slot: u32, key_id: u32) {
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return;
    }
    let needs_flush = PROP_LEASES.with(|cell| cell.borrow().needs_flush_for(slot, key_id, epoch));
    if needs_flush {
        flush_boa_to_v8_leases();
    }
}

fn prop_lease_record_table(
    table: &PropLeaseTable,
    epoch: u32,
    slot: u32,
    key_id: u32,
    flags: u8,
    holder_slot: u32,
    val: LeaseVal,
) -> bool {
    const SEED_MARK: u32 = 0x8000_0000;
    const SEED_SLOT_WORD: usize = 1 + 7 * CONSTRUCT_ENTRY_WORDS;
    const SEED_KEY_WORD: usize = SEED_SLOT_WORD + 1;
    const SEED_MAX: u32 = CONSTRUCT_MAX_PROPS as u32 - 1;
    let packed = BRIDGE_CONSTRUCT_PACK[0].load(Ordering::Relaxed);
    let seed_count = if packed & SEED_MARK != 0 {
        BRIDGE_CONSTRUCT_PACK[0].store(0, Ordering::Relaxed);
        let slot_ok = BRIDGE_CONSTRUCT_PACK[SEED_SLOT_WORD].load(Ordering::Relaxed) == slot;
        let key_ok = BRIDGE_CONSTRUCT_PACK[SEED_KEY_WORD].load(Ordering::Relaxed) == key_id;
        if slot_ok && key_ok {
            Some((packed & !SEED_MARK).min(SEED_MAX) as usize)
        } else {
            None
        }
    } else {
        None
    };
    if epoch == 0 {
        return false;
    }
    let proto_epoch = if flags & PROP_FLAG_INHERITED != 0 {
        let current = BOA_TO_V8_PROTO_EPOCH.with(Cell::get);
        if current == 0 {
            return false;
        }
        current
    } else {
        0
    };
    let key_gen = if flags & PROP_FLAG_INHERITED != 0 {
        proto_key_gen(key_id)
    } else {
        0
    };
    let stored = table.record(
        slot,
        key_id,
        flags,
        val,
        epoch,
        proto_epoch,
        key_gen,
        holder_slot,
    );
    if stored {
        if flags & PROP_FLAG_INHERITED != 0 {
            mark_proto_cache_live();
            BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_INHERITED));
        }
        if let Some(count) = seed_count {
            for i in 0..count {
                let base = 1 + i * CONSTRUCT_ENTRY_WORDS;
                let seed_key = BRIDGE_CONSTRUCT_PACK[base].load(Ordering::Relaxed);
                if seed_key == 0 || seed_key == key_id {
                    continue;
                }
                let w1 = BRIDGE_CONSTRUCT_PACK[base + 1].load(Ordering::Relaxed);
                let lo = BRIDGE_CONSTRUCT_PACK[base + 2].load(Ordering::Relaxed);
                let hi = BRIDGE_CONSTRUCT_PACK[base + 3].load(Ordering::Relaxed);
                let seed_val = match w1 & 0xf {
                    0 => LeaseVal {
                        tag: LV_UNDEF,
                        aux: 0,
                        bits: 0,
                    },
                    1 => LeaseVal {
                        tag: LV_NULL,
                        aux: 0,
                        bits: 0,
                    },
                    2 => LeaseVal {
                        tag: LV_FALSE,
                        aux: 0,
                        bits: 0,
                    },
                    3 => LeaseVal {
                        tag: LV_TRUE,
                        aux: 0,
                        bits: 0,
                    },
                    4 => LeaseVal {
                        tag: LV_NUM,
                        aux: 0,
                        bits: u64::from(lo) | (u64::from(hi) << 32),
                    },
                    5 => LeaseVal {
                        tag: LV_STR,
                        aux: 0,
                        bits: u64::from(lo),
                    },
                    _ => continue,
                };
                let ready = !table.contains(slot, seed_key, epoch)
                    && !table.needs_flush_for(slot, seed_key, epoch);
                if !ready {
                    continue;
                }
                let mut seed_flags = 16u32;
                if w1 & 16 != 0 {
                    seed_flags |= BOA_LEASE_WRITABLE;
                }
                if w1 & 32 != 0 {
                    seed_flags |= BOA_LEASE_ENUMERABLE;
                }
                if w1 & 64 != 0 {
                    seed_flags |= BOA_LEASE_CONFIGURABLE;
                }
                if prop_lease_record_table(
                    table,
                    epoch,
                    slot,
                    seed_key,
                    prop_flags_from_lease(seed_flags),
                    slot,
                    seed_val,
                ) {
                    table.mark_entry_hit(slot, seed_key, epoch);
                }
            }
        }
    }
    stored
}

fn prop_lease_record(slot: u32, key_id: u32, flags: u8, holder_slot: u32, val: LeaseVal) -> bool {
    let epoch = boa_to_v8_epoch();
    let stored = PROP_LEASES.with(|cell| {
        prop_lease_record_table(cell.borrow(), epoch, slot, key_id, flags, holder_slot, val)
    });
    if stored {
        mark_positive_lease_live();
    }
    stored
}

fn prop_lease_mark_hit(slot: u32, key_id: u32) {
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return;
    }
    PROP_LEASES.with(|cell| cell.borrow().mark_entry_hit(slot, key_id, epoch));
}

#[inline]
fn prop_lease_update(slot: u32, key_id: u32, val: LeaseVal) -> Option<bool> {
    if !value_leases_live() {
        return None;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    let result = PROP_LEASES.with(|cell| cell.borrow_mut().update(slot, key_id, val, epoch));
    if result == Some(true) {
        boa_lease_mark_dirty();
        // A leased object can be another leased object's prototype.
        bump_proto_key_gen(key_id);
    }
    result
}

fn prop_lease_remove(slot: u32, key_id: u32) {
    if !value_leases_live() {
        return;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return;
    }
    PROP_LEASES.with(|cell| cell.borrow_mut().remove(slot, key_id, epoch));
}

fn prop_lease_take_new(slot: u32, key_id: u32) -> Option<bool> {
    if !value_leases_live() {
        return None;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    let taken = PROP_LEASES.with(|cell| cell.borrow_mut().take_new(slot, key_id, epoch));
    if !taken {
        return None;
    }
    Some(has_lease_lookup(slot, key_id).is_some_and(|(_, c)| c))
}

fn weak_boa_slot_for_v8_handle(handle: u64) -> Option<u64> {
    PIN_WEAK_BOA.with(|m| m.borrow().get(&handle).copied())
}

#[inline]
fn scalar_lease_val(v: &BoaValue) -> Option<LeaseVal> {
    match v.variant() {
        JsVariant::Undefined => Some(LeaseVal {
            tag: LV_UNDEF,
            aux: 0,
            bits: 0,
        }),
        JsVariant::Null => Some(LeaseVal {
            tag: LV_NULL,
            aux: 0,
            bits: 0,
        }),
        JsVariant::Boolean(b) => Some(LeaseVal {
            tag: if b { LV_TRUE } else { LV_FALSE },
            aux: 0,
            bits: 0,
        }),
        JsVariant::Integer32(i) => Some(LeaseVal {
            tag: LV_NUM,
            aux: 0,
            bits: f64::from(i).to_bits(),
        }),
        JsVariant::Float64(r) => Some(LeaseVal {
            tag: LV_NUM,
            aux: 0,
            bits: r.to_bits(),
        }),
        _ => None,
    }
}

fn lease_val_from_boa(v: &BoaValue, ctx: &mut Context) -> Option<LeaseVal> {
    if let Some(lv) = scalar_lease_val(v) {
        return Some(lv);
    }
    match v.variant() {
        JsVariant::String(s) => {
            if let Some(id) = boa_string_intern_id(&s) {
                return Some(LeaseVal {
                    tag: LV_STR,
                    aux: 0,
                    bits: u64::from(id),
                });
            }
            if s.len() > PROP_LEASE_STRING_MAX || boa_to_v8_epoch() == 0 {
                return None;
            }
            let aux = boa_lease_string_push(s)?;
            Some(LeaseVal {
                tag: LV_BOA_STR,
                aux,
                bits: 0,
            })
        }
        JsVariant::Object(o) => {
            let n = bridged_v8_handle(&o, ctx)?;
            let aux = fast_v8_slot(n)?;
            let weak = weak_boa_slot_for_v8_handle(n)?;
            Some(LeaseVal {
                tag: LV_OBJ,
                aux,
                bits: weak,
            })
        }
        _ => None,
    }
}

fn lease_val_to_boa(v: LeaseVal, ctx: &mut Context) -> Option<BoaValue> {
    match v.tag {
        LV_UNDEF => Some(BoaValue::undefined()),
        LV_NULL => Some(BoaValue::null()),
        LV_FALSE => Some(BoaValue::from(false)),
        LV_TRUE => Some(BoaValue::from(true)),
        LV_NUM => Some(BoaValue::from(f64::from_bits(v.bits))),
        LV_STR => cached_boa_string(v.bits as u32).map(BoaValue::from),
        LV_BOA_STR => boa_lease_string_get(v.aux).map(BoaValue::from),
        LV_OBJ => {
            let o = weak_boa_get(v.bits)?;
            if CC_ACTIVE.with(Cell::get) {
                if let Some(n) = bridged_v8_handle(&o, ctx) {
                    cc_touch_v8(n);
                }
            }
            Some(o.into())
        }
        _ => None,
    }
}

fn prop_flags_from_lease(flags: u32) -> u8 {
    let mut out = 0;
    if flags & BOA_LEASE_WRITABLE != 0 {
        out |= PROP_FLAG_WRITABLE;
    }
    if flags & BOA_LEASE_ENUMERABLE != 0 {
        out |= PROP_FLAG_ENUMERABLE;
    }
    if flags & BOA_LEASE_CONFIGURABLE != 0 {
        out |= PROP_FLAG_CONFIGURABLE;
    }
    if flags & BOA_LEASE_VIRTUAL != 0 {
        out |= PROP_FLAG_VIRTUAL;
    }
    if flags & BOA_LEASE_INHERITED != 0 {
        out |= PROP_FLAG_INHERITED;
    }
    out
}

fn prop_lease_try_negative(
    slot: u32,
    key_id: u32,
    key_js: &JsString,
    handle: u64,
    target: &JsObject,
    ctx: &mut Context,
) -> JsResult<Option<BoaValue>> {
    let neg_state = prop_lease_lookup_negative_state(slot, key_id);
    if neg_state == 0 {
        return Ok(None);
    }
    if neg_state == 1 {
        if let Some(res) = try_exec_v8_scalar_plan(slot, key_id, 1, handle, target, &[], ctx) {
            return res.map(Some);
        }
        if v8_plan_state_is_rejected(slot, key_id, 1) {
            prop_lease_mark_negative_plan_rejected(slot, key_id);
        }
    }
    let r = if let Some(dirty_count) = try_pack_dirty_batch_for_direct() {
        with_v8(ctx, || {
            __ks_v8_get_id_direct_flush(slot, key_id, dirty_count)
        })
    } else {
        with_v8(ctx, || __ks_v8_get_id_direct(slot, key_id))
    };
    if !r.is_nan() {
        maybe_drain_v8_releases();
        return Ok(Some(BoaValue::from(r)));
    }
    let (tag, meta_handle) = load_host_ret_meta();
    let value = match tag {
        HOST_TAG_UNDEFINED => Some(BoaValue::undefined()),
        HOST_TAG_NULL => Some(BoaValue::null()),
        HOST_TAG_FALSE => Some(BoaValue::from(false)),
        HOST_TAG_TRUE => Some(BoaValue::from(true)),
        HOST_TAG_CACHED_STR => {
            let id = meta_handle as u32;
            Some(
                cached_boa_string(id)
                    .map(BoaValue::from)
                    .unwrap_or_else(|| host_take_cached_string(id)),
            )
        }
        HOST_TAG_WEAK_BOA if !CC_ACTIVE.with(Cell::get) => Some(
            weak_boa_get(meta_handle)
                .map(Into::into)
                .unwrap_or_else(|| host_take_weak_boa(meta_handle, ctx)),
        ),
        _ => None,
    };
    if let Some(value) = value {
        maybe_drain_v8_releases();
        return Ok(Some(value));
    }
    host_call_finish_get(r, Some(key_js), handle, target, ctx).map(Some)
}

#[inline]
fn lease_val_to_boa_hit(
    slot: u32,
    key_id: u32,
    val: LeaseVal,
    handle: u64,
    target: &JsObject,
    ctx: &mut Context,
) -> Option<BoaValue> {
    if val.tag == LV_V8_FN {
        let fn_handle = validate_pinned_v8_fn(val.bits)?;
        return Some(v8_fn_to_boa_proxy_with_handle(fn_handle, Some((handle, target)), ctx).into());
    }
    if let Some(v) = lease_val_to_boa(val, ctx) {
        if val.tag == LV_OBJ {
            maybe_drain_v8_releases();
        }
        return Some(v);
    }
    if val.tag == LV_OBJ {
        flush_boa_to_v8_leases();
    } else {
        prop_lease_remove(slot, key_id);
    }
    None
}

fn prop_lease_read_hit(
    slot: u32,
    key_id: u32,
    handle: u64,
    target: &JsObject,
    ctx: &mut Context,
) -> Option<BoaValue> {
    let (val, _flags) = prop_lease_lookup(slot, key_id)?;
    lease_val_to_boa_hit(slot, key_id, val, handle, target, ctx)
}

fn prop_lease_has_dirty_key(key_id: u32) -> bool {
    if !value_leases_live() {
        return false;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return false;
    }
    PROP_LEASES.with(|cell| cell.borrow().has_dirty_key(key_id, epoch))
}

fn prop_lease_fill(
    slot: u32,
    key_id: u32,
    key_js: Option<&JsString>,
    handle: u64,
    target: &JsObject,
    allow_fallback: bool,
    ctx: &mut Context,
) -> JsResult<Option<BoaValue>> {
    let can_fallback = u32::from(allow_fallback && boa_state() & BOA_STATE_DIRTY == 0);
    let saved = BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed);
    let r = with_v8_lease(ctx, || __ks_v8_get_id_lease(slot, key_id, can_fallback));
    let flags = BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed);
    let holder_word = BRIDGE_RET_META[V8_LEASE_EXTRA_WORD].load(Ordering::Relaxed);
    BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(saved, Ordering::Relaxed);
    if flags & BOA_LEASE_INHERITED != 0 && holder_word > 0 {
        mark_proto_slot(holder_word - 1);
    }
    if flags & BOA_LEASE_INHERITED != 0
        && boa_state() & BOA_STATE_DIRTY != 0
        && prop_lease_has_dirty_key(key_id)
    {
        // The prototype may have a deferred write for this key that V8 has not seen yet.
        flush_boa_to_v8_leases();
        return prop_lease_fill(slot, key_id, key_js, handle, target, allow_fallback, ctx);
    }
    if flags & (BOA_LEASE_OBJ_INELIGIBLE | BOA_LEASE_KEY_INELIGIBLE) != 0 {
        let obj_ineligible = flags & BOA_LEASE_OBJ_INELIGIBLE != 0;
        prop_lease_record_negative(slot, key_id, obj_ineligible);
        let value = host_call_finish_get(r, key_js, handle, target, ctx);
        if boa_state() & !(BOA_STATE_LIVE | BOA_STATE_NEG) != 0 {
            flush_dirty_boa_to_v8_if_any();
            invalidate_value_leases();
            invalidate_proto_cache();
        } else {
            bump_for_in_epoch();
        }
        return value.map(Some);
    }
    if flags & BOA_LEASE_FALLBACK_RAN != 0 {
        let value = host_call_finish_get(r, key_js, handle, target, ctx);
        if boa_state() & !(BOA_STATE_LIVE | BOA_STATE_NEG) != 0 {
            flush_dirty_boa_to_v8_if_any();
            invalidate_value_leases();
            invalidate_proto_cache();
        } else {
            bump_for_in_epoch();
        }
        return value.map(Some);
    }
    if flags & BOA_LEASE_ABSENT_CREATABLE != 0 {
        HAS_TRAP_SEEN.with(|c| c.set(true));
        has_lease_record(slot, key_id, false, true);
        return Ok(None);
    }
    if flags & BOA_LEASE_READ == 0 {
        return Ok(None);
    }
    let fn_handle = if flags & BOA_LEASE_V8_FN != 0 {
        let (tag, h) = load_host_ret_meta();
        (tag == HOST_TAG_FN_HANDLE).then_some(h)
    } else {
        None
    };
    let value = host_call_finish_get(r, key_js, handle, target, ctx)?;
    prop_lease_prepare(slot, key_id);
    let lease_val = fn_handle
        .and_then(validate_pinned_v8_fn)
        .map(|h| LeaseVal {
            tag: LV_V8_FN,
            aux: 0,
            bits: h,
        })
        .or_else(|| lease_val_from_boa(&value, ctx));
    if let Some(lv) = lease_val {
        let holder_slot = if flags & BOA_LEASE_INHERITED != 0 && holder_word > 0 {
            holder_word - 1
        } else if flags & BOA_LEASE_INHERITED != 0 {
            0
        } else {
            slot
        };
        prop_lease_record(slot, key_id, prop_flags_from_lease(flags), holder_slot, lv);
    }
    Ok(Some(value))
}

fn try_prop_lease_set(
    slot: u32,
    key_id: u32,
    value: &BoaValue,
    ctx: &mut Context,
) -> Option<JsResult<bool>> {
    if !value_leases_live() && boa_state() & BOA_STATE_HAS == 0 {
        return None;
    }
    if let Some(lv) = scalar_lease_val(value) {
        let epoch = boa_to_v8_epoch();
        if epoch == 0 {
            return None;
        }
        let outcome = PROP_LEASES.with(|cell| {
            cell.borrow_mut()
                .try_set_scalar(slot, key_id, lv, epoch, || {
                    has_lease_lookup(slot, key_id).is_some_and(|(present, c)| !present && c)
                })
        });
        match outcome? {
            0 => return Some(Ok(false)),
            1 => {
                boa_lease_mark_dirty();
                bump_proto_key_gen(key_id);
                v8_plan_clear_key(key_id);
                return Some(Ok(true));
            }
            2 => {
                mark_positive_lease_live();
                boa_lease_mark_dirty();
                invalidate_enum_leases();
                bump_proto_key_gen(key_id);
                bump_has_key_gen(key_id);
                has_lease_record(slot, key_id, true, true);
                v8_plan_clear_key(key_id);
                return Some(Ok(true));
            }
            _ => unreachable!("scalar lease set outcome"),
        }
    }
    let Some((prev_val, flags)) = prop_lease_lookup(slot, key_id) else {
        if !has_lease_lookup(slot, key_id).is_some_and(|(present, c)| !present && c) {
            return None;
        }
        let JsVariant::String(s) = value.variant() else {
            return None;
        };
        let epoch = boa_to_v8_epoch();
        if epoch == 0 {
            return None;
        }
        let lv = if let Some(id) = boa_string_intern_id(&s) {
            LeaseVal {
                tag: LV_STR,
                aux: 0,
                bits: u64::from(id),
            }
        } else if s.len() <= PROP_LEASE_STRING_MAX {
            let aux = boa_lease_string_push(s.clone())?;
            LeaseVal {
                tag: LV_BOA_STR,
                aux,
                bits: 0,
            }
        } else {
            return None;
        };
        prop_lease_prepare(slot, key_id);
        if boa_to_v8_epoch() != epoch {
            return None;
        }
        let created = PROP_LEASES.with(|cell| {
            cell.borrow_mut()
                .create_scalar(slot, key_id, lv.tag, lv.aux, lv.bits, epoch)
        });
        if created == Some(2) {
            mark_positive_lease_live();
            boa_lease_mark_dirty();
            invalidate_enum_leases();
            bump_proto_key_gen(key_id);
            bump_has_key_gen(key_id);
            has_lease_record(slot, key_id, true, true);
            v8_plan_clear_key(key_id);
            return Some(Ok(true));
        }
        return None;
    };
    if flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) != 0 {
        return None;
    }
    if flags & PROP_FLAG_WRITABLE == 0 {
        return Some(Ok(false));
    }
    if let JsVariant::String(s) = value.variant() {
        if let Some(id) = boa_string_intern_id(&s) {
            let res = prop_lease_update(
                slot,
                key_id,
                LeaseVal {
                    tag: LV_STR,
                    aux: 0,
                    bits: u64::from(id),
                },
            );
            if res == Some(true) {
                v8_plan_clear_key(key_id);
            }
            return res.map(Ok);
        }
        if s.len() <= PROP_LEASE_STRING_MAX {
            if prev_val.tag == LV_BOA_STR && boa_lease_string_replace(prev_val.aux, s.clone()) {
                let res = prop_lease_update(slot, key_id, prev_val);
                if res == Some(true) {
                    v8_plan_clear_key(key_id);
                }
                return res.map(Ok);
            }
            if let Some(aux) = boa_lease_string_push(s.clone()) {
                let res = prop_lease_update(
                    slot,
                    key_id,
                    LeaseVal {
                        tag: LV_BOA_STR,
                        aux,
                        bits: 0,
                    },
                );
                if res == Some(true) {
                    v8_plan_clear_key(key_id);
                }
                return res.map(Ok);
            }
        }
    }
    let lv = lease_val_from_boa(value, ctx)?;
    let res = prop_lease_update(slot, key_id, lv);
    if res == Some(true) {
        v8_plan_clear_key(key_id);
    }
    res.map(Ok)
}

const V8_PLAN_MAX: usize = 255;
const V8_BIND_SETS: usize = 128;
const V8_BIND_WAYS: usize = 4;
const V8_BIND_CAP: usize = V8_BIND_SETS * V8_BIND_WAYS;

const V8_PLAN_STATE_EMPTY: u8 = 0;
const V8_PLAN_STATE_SEEN: u8 = 1;
const V8_PLAN_STATE_BOUND: u8 = 2;
const V8_PLAN_STATE_REJECTED: u8 = 3;

#[inline]
fn v8_plan_set(slot: u32, key_id: u32, mode: u8) -> usize {
    let h = slot.wrapping_mul(0x9e37_79b1) ^ key_id.wrapping_mul(0x85eb_ca6b) ^ u32::from(mode);
    ((h ^ (h >> 16)) as usize) & (V8_BIND_SETS - 1)
}

struct CompiledV8Plan {
    plan: crate::js::v8_scalar_plan::V8ScalarPlan,
    this_key_ids: [u32; 4],
    obj_key_ids: [u32; 8],
    brand_key_id: u32,
}

#[derive(Clone, Copy, Default)]
struct V8PlanBinding {
    slot: u32,
    key_id: u32,
    mode: u8,
    plan_id: u8,
    state: u8,
    epoch: u32,
    hits: u16,
    zero_hit_epochs: u8,
}

impl V8PlanBinding {
    const EMPTY: Self = Self {
        slot: 0,
        key_id: 0,
        mode: 0,
        plan_id: 0,
        state: 0,
        epoch: 0,
        hits: 0,
        zero_hit_epochs: 0,
    };
}

const V8_KNOWN_PLAN_KEYS_CAP: usize = 32;

thread_local! {
    static V8_SCALAR_PLANS: RefCell<[Option<Option<Rc<CompiledV8Plan>>>; V8_PLAN_MAX + 1]> =
        const { RefCell::new([const { None }; V8_PLAN_MAX + 1]) };
    static V8_PLAN_BINDINGS: RefCell<[V8PlanBinding; V8_BIND_CAP]> =
        const { RefCell::new([V8PlanBinding::EMPTY; V8_BIND_CAP]) };
    static V8_PLAN_BIND_NEXT: Cell<usize> = const { Cell::new(0) };
    static V8_PLAN_ANY_BOUND: Cell<bool> = const { Cell::new(false) };
    static V8_BOUND_KEY_BLOOM: Cell<u64> = const { Cell::new(0) };
    static V8_ACTIVE_BOUND: RefCell<Vec<u16>> = const { RefCell::new(Vec::new()) };
    static V8_PLAN_USES_STR_SLICE: Cell<bool> = const { Cell::new(false) };
    static V8_PLAN_USES_MATH_IMUL: Cell<bool> = const { Cell::new(false) };
    static V8_PLAN_USES_STRING_CTOR: Cell<bool> = const { Cell::new(false) };
    static V8_PLAN_USES_BRAND: Cell<bool> = const { Cell::new(false) };
    static V8_KNOWN_PLAN_KEYS: RefCell<[(u32, u8); V8_KNOWN_PLAN_KEYS_CAP]> =
        const { RefCell::new([(0, 0); V8_KNOWN_PLAN_KEYS_CAP]) };
    static V8_KNOWN_PLAN_KEYS_LEN: Cell<usize> = const { Cell::new(0) };
    static V8_KNOWN_PLAN_KEY_BLOOM: Cell<u64> = const { Cell::new(0) };
}

#[derive(Clone, Copy)]
struct ConstructMethodHint {
    slot: u32,
    ctor_slot: u32,
    key_id: u32,
    plan_id: u8,
    probe_first: bool,
    epoch: u32,
}

impl ConstructMethodHint {
    const EMPTY: Self = Self {
        slot: 0,
        ctor_slot: 0,
        key_id: 0,
        plan_id: 0,
        probe_first: false,
        epoch: 0,
    };
}

thread_local! {
    static V8_CONSTRUCT_HINT: Cell<ConstructMethodHint> =
        const { Cell::new(ConstructMethodHint::EMPTY) };
    static V8_CTOR_METHOD_REJECTED: RefCell<[(u32, u32); 16]> =
        const { RefCell::new([(0, 0); 16]) };
    static V8_CTOR_METHOD_REJECTED_LIVE: Cell<bool> = const { Cell::new(false) };
}

const LAZY_V8_HANDLE_BIT: u64 = 1u64 << 62;
const LAZY_TA_HANDLE_BIT: u64 = 1u64 << 61;
const LAZY_ANY_HANDLE_MASK: u64 = LAZY_V8_HANDLE_BIT | LAZY_TA_HANDLE_BIT;
const PURE_CTOR_CACHE_SLOTS: usize = 4;
const MAX_PURE_CTOR_SRC: usize = 592;
const PURE_CTOR_SRC_WORD: usize = 20;
const PURE_CTOR_SRC_BASE: usize = 21;

struct PureCtorCacheEntry {
    ctor_slot: u32,
    epoch: u32,
    plan: PureCtorPlan,
    field_key_ids: [u32; MAX_THIS_PROPS],
    hint_key_id: u32,
    hint_plan_id: u8,
}

struct LazyV8Inst {
    ctor_slot: u32,
    epoch: u32,
    field_count: u8,
    hint_plan_id: u8,
    hint_key_id: u32,
    keys: [u32; MAX_THIS_PROPS],
    vals: [f64; MAX_THIS_PROPS],
    self_weak: boa_engine::object::WeakJsObject,
}

struct LazyV8Table {
    entries: Vec<Option<LazyV8Inst>>,
    free: Vec<u32>,
}

impl LazyV8Table {
    const fn new() -> Self {
        Self {
            entries: Vec::new(),
            free: Vec::new(),
        }
    }

    fn alloc(&mut self) -> u32 {
        if let Some(idx) = self.free.pop() {
            return idx + 1;
        }
        self.entries.push(None);
        self.entries.len() as u32
    }

    fn fill(&mut self, id: u32, inst: LazyV8Inst) -> bool {
        let Some(idx) = id.checked_sub(1).map(|i| i as usize) else {
            return false;
        };
        let Some(slot) = self.entries.get_mut(idx) else {
            return false;
        };
        *slot = Some(inst);
        true
    }

    fn remove(&mut self, id: u32) -> Option<LazyV8Inst> {
        let idx = usize::try_from(id.checked_sub(1)?).ok()?;
        let inst = self.entries.get_mut(idx)?.take()?;
        self.free.push(idx as u32);
        Some(inst)
    }

    fn get(&self, id: u32) -> Option<&LazyV8Inst> {
        let idx = usize::try_from(id.checked_sub(1)?).ok()?;
        self.entries.get(idx)?.as_ref()
    }

    fn get_mut(&mut self, id: u32) -> Option<&mut LazyV8Inst> {
        let idx = usize::try_from(id.checked_sub(1)?).ok()?;
        self.entries.get_mut(idx)?.as_mut()
    }
}

thread_local! {
    static V8_PURE_CTOR_CACHE: RefCell<[Option<PureCtorCacheEntry>; PURE_CTOR_CACHE_SLOTS]> =
        const { RefCell::new([const { None }; PURE_CTOR_CACHE_SLOTS]) };
    static V8_PURE_CTOR_NEXT: Cell<usize> = const { Cell::new(0) };
    static LAZY_V8_INSTANCES: RefCell<LazyV8Table> =
        const { RefCell::new(LazyV8Table::new()) };
}

fn lazy_v8_remove(lazy_id: u32) -> Option<LazyV8Inst> {
    LAZY_V8_INSTANCES.with(|cell| cell.borrow_mut().remove(lazy_id))
}

fn clear_v8_pure_ctor_cache() {
    V8_PURE_CTOR_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        for entry in cache.iter_mut() {
            *entry = None;
        }
    });
    BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_PURE_CTOR));
}

fn clear_v8_pure_ctor_slot(ctor_slot: u32) {
    let empty = V8_PURE_CTOR_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        for entry in cache.iter_mut() {
            if entry.as_ref().is_some_and(|e| e.ctor_slot == ctor_slot) {
                *entry = None;
            }
        }
        !cache.iter().any(Option::is_some)
    });
    if empty {
        BOA_TO_V8_STATE.with(|c| c.set(c.get() & !BOA_STATE_PURE_CTOR));
    }
}

fn store_v8_pure_ctor_entry(entry: PureCtorCacheEntry) {
    V8_PURE_CTOR_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        for slot in cache.iter_mut() {
            if slot
                .as_ref()
                .is_some_and(|e| e.ctor_slot == entry.ctor_slot)
            {
                *slot = Some(entry);
                return;
            }
        }
        for slot in cache.iter_mut() {
            if slot.is_none() {
                *slot = Some(entry);
                return;
            }
        }
        let idx = V8_PURE_CTOR_NEXT.with(|c| {
            let idx = c.get() & (PURE_CTOR_CACHE_SLOTS - 1);
            c.set(idx + 1);
            idx
        });
        cache[idx] = Some(entry);
    });
    BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_PURE_CTOR));
}

fn update_pure_ctor_cache_hint(ctor_slot: u32, key_id: u32, plan_id: u8) {
    if plan_id == 0 || key_id == 0 || boa_state() & BOA_STATE_PURE_CTOR == 0 {
        return;
    }
    V8_PURE_CTOR_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        for entry in cache.iter_mut().flatten() {
            if entry.ctor_slot != ctor_slot || entry.hint_plan_id != 0 {
                continue;
            }
            let count = entry.plan.fields.len().min(MAX_THIS_PROPS);
            if entry.field_key_ids[..count].contains(&key_id) {
                continue;
            }
            entry.hint_key_id = key_id;
            entry.hint_plan_id = plan_id;
        }
    });
}

fn v8_scalar_plan_usable(id: usize) -> bool {
    V8_SCALAR_PLANS.with(|cell| cell.borrow().get(id).cloned().flatten().flatten().is_some())
}

fn v8_ctor_method_rejected(ctor_slot: u32, key_id: u32) -> bool {
    if key_id == 0 {
        return true;
    }
    if !V8_CTOR_METHOD_REJECTED_LIVE.with(Cell::get) {
        return false;
    }
    V8_CTOR_METHOD_REJECTED.with(|cell| {
        cell.borrow()
            .iter()
            .any(|&(ctor, key)| ctor == ctor_slot && key == key_id)
    })
}

fn record_v8_ctor_method_rejected(ctor_slot: u32, key_id: u32) {
    if ctor_slot == 0 || key_id == 0 {
        return;
    }
    V8_CTOR_METHOD_REJECTED.with(|cell| {
        let mut rejected = cell.borrow_mut();
        let mut free = usize::MAX;
        for (i, &(ctor, key)) in rejected.iter().enumerate() {
            if ctor == ctor_slot && key == key_id {
                return;
            }
            if ctor == 0 && free == usize::MAX {
                free = i;
            }
        }
        let idx = if free != usize::MAX {
            free
        } else {
            let h = ctor_slot.wrapping_mul(0x9e37_79b1) ^ key_id.wrapping_mul(0x85eb_ca6b);
            ((h ^ (h >> 16)) as usize) & 15
        };
        rejected[idx] = (ctor_slot, key_id);
    });
    V8_CTOR_METHOD_REJECTED_LIVE.with(|c| c.set(true));
}

#[inline]
fn clear_v8_plan_str_slice_ok() {
    let mut mask = 0u32;
    if V8_PLAN_USES_STR_SLICE.with(Cell::get) {
        mask |= 1;
    }
    if V8_PLAN_USES_STRING_CTOR.with(Cell::get) {
        mask |= 2;
    }
    if V8_PLAN_USES_BRAND.with(Cell::get) {
        mask |= 4 | 8;
    }
    if mask != 0 {
        let word = &BRIDGE_PLAN_BUF[PLAN_WORD_STR_SLICE_OK];
        word.store(word.load(Ordering::Relaxed) & !mask, Ordering::Relaxed);
    }
    if V8_PLAN_USES_MATH_IMUL.with(Cell::get) {
        BRIDGE_PLAN_BUF[PLAN_WORD_V8_MATH_IMUL_OK].store(0, Ordering::Relaxed);
    }
}

fn v8_plan_clear_slot(slot: u32) {
    V8_CONSTRUCT_HINT.with(|c| {
        let mut h = c.get();
        if h.slot == slot {
            h.epoch = 0;
            c.set(h);
        }
    });
    if V8_CTOR_METHOD_REJECTED_LIVE.with(Cell::get) {
        let mut any = false;
        V8_CTOR_METHOD_REJECTED.with(|cell| {
            let mut rejected = cell.borrow_mut();
            for entry in rejected.iter_mut() {
                if entry.0 == slot {
                    *entry = (0, 0);
                } else if entry.0 != 0 {
                    any = true;
                }
            }
        });
        if !any {
            V8_CTOR_METHOD_REJECTED_LIVE.with(|c| c.set(false));
        }
    }
    clear_instanceof_cache_slot(slot);
    if !V8_PLAN_ANY_BOUND.with(Cell::get) {
        return;
    }
    V8_PLAN_BINDINGS.with(|cell| {
        let mut binds = cell.borrow_mut();
        for entry in binds.iter_mut() {
            if entry.slot == slot {
                *entry = V8PlanBinding::EMPTY;
            }
        }
        V8_ACTIVE_BOUND.with(|act| {
            act.borrow_mut().retain(|&idx| {
                let e = &binds[idx as usize];
                e.state == V8_PLAN_STATE_BOUND && e.plan_id != 0
            });
        });
    });
}

fn v8_plan_clear_key(key_id: u32) {
    if key_id == 0 {
        return;
    }
    V8_CONSTRUCT_HINT.with(|c| {
        let mut h = c.get();
        if h.key_id == key_id || h.probe_first {
            h.epoch = 0;
            c.set(h);
        }
    });
    if V8_CTOR_METHOD_REJECTED_LIVE.with(Cell::get) {
        let mut any = false;
        V8_CTOR_METHOD_REJECTED.with(|cell| {
            let mut rejected = cell.borrow_mut();
            for entry in rejected.iter_mut() {
                if entry.1 == key_id {
                    *entry = (0, 0);
                } else if entry.0 != 0 {
                    any = true;
                }
            }
        });
        if !any {
            V8_CTOR_METHOD_REJECTED_LIVE.with(|c| c.set(false));
        }
    }
    if key_id == SPECIAL_PROTOTYPE_KEY_ID.with(Cell::get) {
        invalidate_proto_cache();
    }
    let bit = 1u64 << (key_id & 63);
    if V8_BOUND_KEY_BLOOM.with(Cell::get) & bit == 0 {
        return;
    }
    V8_ACTIVE_BOUND.with(|act| {
        let active = act.borrow();
        if active.is_empty() {
            return;
        }
        V8_PLAN_BINDINGS.with(|cell| {
            let mut binds = cell.borrow_mut();
            for &idx in active.iter() {
                let entry = &mut binds[idx as usize];
                if entry.key_id == key_id {
                    entry.epoch = 0;
                }
            }
        });
    });
}

fn v8_plan_state_is_rejected(slot: u32, key_id: u32, mode: u8) -> bool {
    let base = v8_plan_set(slot, key_id, mode) * V8_BIND_WAYS;
    V8_PLAN_BINDINGS.with(|cell| {
        let binds = cell.borrow();
        for i in base..base + V8_BIND_WAYS {
            let entry = &binds[i];
            if entry.state != V8_PLAN_STATE_EMPTY
                && entry.slot == slot
                && entry.key_id == key_id
                && entry.mode == mode
            {
                return entry.state == V8_PLAN_STATE_REJECTED;
            }
        }
        false
    })
}

fn v8_plan_entry_age(entry_epoch: u32, epoch: u32) -> u32 {
    if entry_epoch == 0 {
        1
    } else {
        epoch.wrapping_sub(entry_epoch).max(1)
    }
}

fn v8_plan_evict_way(binds: &[V8PlanBinding; V8_BIND_CAP], base: usize, epoch: u32) -> usize {
    for i in base..base + V8_BIND_WAYS {
        if binds[i].state == V8_PLAN_STATE_EMPTY {
            return i;
        }
    }
    let mut best_idx = None;
    let mut best_age = 0u32;
    for i in base..base + V8_BIND_WAYS {
        let entry = &binds[i];
        if entry.state != V8_PLAN_STATE_REJECTED && entry.epoch != epoch {
            let age = v8_plan_entry_age(entry.epoch, epoch);
            if age > best_age {
                best_age = age;
                best_idx = Some(i);
            }
        }
    }
    if let Some(i) = best_idx {
        return i;
    }
    for i in base..base + V8_BIND_WAYS {
        let entry = &binds[i];
        if entry.epoch != epoch {
            let age = v8_plan_entry_age(entry.epoch, epoch);
            if age > best_age {
                best_age = age;
                best_idx = Some(i);
            }
        }
    }
    best_idx.unwrap_or_else(|| base + (V8_PLAN_BIND_NEXT.with(Cell::get) & (V8_BIND_WAYS - 1)))
}

fn v8_known_plan_key_record(key_id: u32, mode: u8) {
    if key_id == 0 {
        return;
    }
    V8_KNOWN_PLAN_KEYS.with(|cell| {
        let mut entries = cell.borrow_mut();
        let len = V8_KNOWN_PLAN_KEYS_LEN.with(Cell::get);
        let entry = (key_id, mode);
        if len >= V8_KNOWN_PLAN_KEYS_CAP || entries[..len].contains(&entry) {
            return;
        }
        entries[len] = entry;
        V8_KNOWN_PLAN_KEYS_LEN.with(|c| c.set(len + 1));
    });
    let bit = 1u64 << ((key_id ^ u32::from(mode)) & 63);
    V8_KNOWN_PLAN_KEY_BLOOM.with(|c| c.set(c.get() | bit));
}

fn v8_known_plan_key(key_id: u32, mode: u8) -> bool {
    if key_id == 0 {
        return false;
    }
    let bit = 1u64 << ((key_id ^ u32::from(mode)) & 63);
    if V8_KNOWN_PLAN_KEY_BLOOM.with(Cell::get) & bit == 0 {
        return false;
    }
    let len = V8_KNOWN_PLAN_KEYS_LEN.with(Cell::get).min(V8_KNOWN_PLAN_KEYS_CAP);
    if len == 0 {
        return false;
    }
    V8_KNOWN_PLAN_KEYS.with(|cell| cell.borrow()[..len].contains(&(key_id, mode)))
}

fn v8_plan_upsert(
    slot: u32,
    key_id: u32,
    mode: u8,
    plan_id: u8,
    state: u8,
    epoch: u32,
    zero_hit_epochs: u8,
) {
    let base = v8_plan_set(slot, key_id, mode) * V8_BIND_WAYS;
    let mut inserted = false;
    let mut written_idx = 0usize;
    V8_PLAN_BINDINGS.with(|cell| {
        let mut binds = cell.borrow_mut();
        for i in base..base + V8_BIND_WAYS {
            let entry = &mut binds[i];
            if entry.state != V8_PLAN_STATE_EMPTY
                && entry.slot == slot
                && entry.key_id == key_id
                && entry.mode == mode
            {
                entry.plan_id = plan_id;
                entry.state = state;
                entry.epoch = epoch;
                entry.hits = 0;
                entry.zero_hit_epochs = zero_hit_epochs;
                written_idx = i;
                return;
            }
        }
        let idx = v8_plan_evict_way(&binds, base, epoch);
        binds[idx] = V8PlanBinding {
            slot,
            key_id,
            mode,
            plan_id,
            state,
            epoch,
            hits: 0,
            zero_hit_epochs,
        };
        written_idx = idx;
        inserted = true;
    });
    if inserted {
        V8_PLAN_BIND_NEXT.with(|c| c.set(c.get().wrapping_add(1)));
    }
    V8_PLAN_ANY_BOUND.with(|c| c.set(true));
    if state == V8_PLAN_STATE_BOUND && plan_id != 0 {
        v8_known_plan_key_record(key_id, mode);
        V8_BOUND_KEY_BLOOM.with(|c| c.set(c.get() | (1u64 << (key_id & 63))));
        V8_ACTIVE_BOUND.with(|act| {
            let mut active = act.borrow_mut();
            let pos = written_idx as u16;
            if !active.contains(&pos) {
                active.push(pos);
            }
        });
        BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_LIVE | BOA_STATE_VALUE));
    }
}

fn decode_probed_v8_src() -> Option<String> {
    let flag = BRIDGE_RET_META[4].load(Ordering::Relaxed);
    let len = (flag & 0x7fff) as usize;
    if len == 0 || len > 512 {
        return None;
    }
    if flag & 0x8000 == 0 {
        let mut out = String::with_capacity(len);
        for i in 0..len {
            let word = BRIDGE_STR_BUF[i >> 2].load(Ordering::Relaxed);
            let byte = ((word >> ((i & 3) * 8)) & 0xff) as u8;
            if byte >= 0x80 {
                return None;
            }
            out.push(byte as char);
        }
        Some(out)
    } else {
        let mut units = Vec::with_capacity(len);
        for i in 0..len {
            let word = BRIDGE_STR_BUF[i >> 1].load(Ordering::Relaxed);
            units.push(((word >> ((i & 1) * 16)) & 0xffff) as u16);
        }
        String::from_utf16(&units).ok()
    }
}

fn compile_probed_v8_plan() -> Option<Rc<CompiledV8Plan>> {
    let src = decode_probed_v8_src()?;
    let plan = compile_v8_scalar_plan(&src)?;
    let mut this_key_ids = [0u32; 4];
    for (i, name) in plan.this_props.iter().enumerate() {
        let slot = this_key_ids.get_mut(i)?;
        let key = JsString::from(name.as_ref());
        *slot = resolve_boa_key_id(&key)?;
    }
    let mut obj_key_ids = [0u32; 8];
    for (i, name) in plan.obj_props.iter().enumerate() {
        let slot = obj_key_ids.get_mut(i)?;
        let key = JsString::from(name.as_ref());
        *slot = resolve_boa_key_id(&key)?;
    }
    let brand_key_id = match plan.brand_method.as_ref() {
        Some(name) => {
            let key = JsString::from(name.as_ref());
            resolve_boa_key_id(&key)?
        }
        None => 0,
    };
    if plan.uses_str_slice {
        V8_PLAN_USES_STR_SLICE.with(|c| c.set(true));
    }
    if plan.uses_math_imul {
        V8_PLAN_USES_MATH_IMUL.with(|c| c.set(true));
    }
    if plan.uses_string_ctor {
        V8_PLAN_USES_STRING_CTOR.with(|c| c.set(true));
    }
    if plan.brand_method.is_some() {
        V8_PLAN_USES_BRAND.with(|c| c.set(true));
    }
    Some(Rc::new(CompiledV8Plan {
        plan,
        this_key_ids,
        obj_key_ids,
        brand_key_id,
    }))
}

fn try_batch_revalidate_slot(target_idx: usize, slot: u32, epoch: u32) -> bool {
    let mut binds = [(0u32, 0u8, 0u8); 8];
    let mut bind_idx = [usize::MAX; 8];
    let mut bind_count = 0usize;
    let mut total_hits = 0u32;
    V8_ACTIVE_BOUND.with(|act| {
        let active = act.borrow();
        V8_PLAN_BINDINGS.with(|cell| {
            let table = cell.borrow();
            if let Some(target) = table.get(target_idx) {
                if target.slot == slot && target.state == V8_PLAN_STATE_BOUND && target.plan_id != 0
                {
                    bind_idx[0] = target_idx;
                    binds[0] = (target.key_id, target.mode, target.plan_id);
                    total_hits = total_hits.saturating_add(u32::from(target.hits));
                    bind_count = 1;
                }
            }
            for &raw_idx in active.iter() {
                let idx = raw_idx as usize;
                if idx == target_idx {
                    continue;
                }
                let entry = &table[idx];
                if entry.slot == slot && entry.state == V8_PLAN_STATE_BOUND && entry.plan_id != 0 {
                    if bind_count >= 8 {
                        break;
                    }
                    bind_idx[bind_count] = idx;
                    binds[bind_count] = (entry.key_id, entry.mode, entry.plan_id);
                    total_hits = total_hits.saturating_add(u32::from(entry.hits));
                    bind_count += 1;
                }
            }
        });
    });
    if bind_count < 2 {
        return false;
    }
    let low_reuse = total_hits == 0;
    let mut target_zero = 0u8;
    V8_PLAN_BINDINGS.with(|cell| {
        let mut table = cell.borrow_mut();
        for i in 0..bind_count {
            let idx = bind_idx[i];
            if idx >= table.len() {
                continue;
            }
            let entry = &mut table[idx];
            entry.zero_hit_epochs = if low_reuse {
                entry.zero_hit_epochs.saturating_add(1)
            } else {
                0
            };
            entry.hits = 0;
            if idx == target_idx {
                target_zero = entry.zero_hit_epochs;
            }
        }
    });
    if target_zero >= 3 {
        return false;
    }
    // Same-key get/set bindings become adjacent so the glue reads one descriptor.
    for i in 1..bind_count {
        let mut j = i;
        while j > 0 && binds[j - 1].0 > binds[j].0 {
            binds.swap(j - 1, j);
            bind_idx.swap(j - 1, j);
            j -= 1;
        }
    }
    let mut prop_keys = [0u32; 4];
    let mut prop_count = 0usize;
    let mut brand_key_id = 0u32;
    let mut brand_conflict = false;
    V8_SCALAR_PLANS.with(|cell| {
        let plans = cell.borrow();
        for &(_key_id, _mode, plan_id) in binds[..bind_count].iter() {
            let Some(Some(compiled)) = plans.get(plan_id as usize).and_then(|p| p.as_ref()) else {
                continue;
            };
            if compiled.plan.brand_method.is_some() {
                if compiled.brand_key_id == 0 {
                    brand_conflict = true;
                } else if brand_key_id == 0 {
                    brand_key_id = compiled.brand_key_id;
                } else if brand_key_id != compiled.brand_key_id {
                    brand_conflict = true;
                }
            }
            for &key_id in compiled.this_key_ids.iter() {
                if key_id == 0 || prop_keys[..prop_count].contains(&key_id) {
                    continue;
                }
                if prop_count >= 4 {
                    break;
                }
                prop_keys[prop_count] = key_id;
                prop_count += 1;
            }
        }
    });
    if brand_conflict {
        return false;
    }
    if boa_state() & BOA_STATE_DIRTY != 0 {
        let mut dirty_here = false;
        for &(key_id, _mode, _plan_id) in binds[..bind_count].iter() {
            if prop_lease_has_dirty_key(key_id) {
                dirty_here = true;
                break;
            }
        }
        if !dirty_here {
            for &key_id in prop_keys[..prop_count].iter() {
                if prop_lease_has_dirty_key(key_id) {
                    dirty_here = true;
                    break;
                }
            }
        }
        if dirty_here {
            flush_dirty_boa_to_v8_if_any();
        }
    }
    let now = boa_to_v8_epoch();
    let cur_epoch = if now == epoch { epoch } else { now };
    if cur_epoch == 0 {
        return false;
    }
    let bind_word = (bind_count as u32)
        | if V8_PLAN_USES_STR_SLICE.with(Cell::get) {
            0x100
        } else {
            0
        }
        | if V8_PLAN_USES_MATH_IMUL.with(Cell::get) {
            0x200
        } else {
            0
        }
        | if V8_PLAN_USES_STRING_CTOR.with(Cell::get) {
            0x400
        } else {
            0
        }
        | if brand_key_id != 0 { 0x800 } else { 0 };
    plan_buf_put(0, bind_word);
    plan_buf_put(1, prop_count as u32);
    for (i, &(key_id, mode, plan_id)) in binds[..bind_count].iter().enumerate() {
        let base = 2 + i * 3;
        plan_buf_put(base, key_id);
        plan_buf_put(base + 1, u32::from(mode));
        plan_buf_put(base + 2, u32::from(plan_id));
    }
    for j in 0..prop_count {
        plan_buf_put(26 + j, prop_keys[j]);
    }
    plan_buf_put(46, brand_key_id);
    let mask = __ks_v8_revalidate_slot(slot);
    let mut any = false;
    if mask & 0xff != 0 {
        V8_PLAN_BINDINGS.with(|cell| {
            let mut table = cell.borrow_mut();
            for i in 0..bind_count {
                if (mask & (1 << i)) == 0 {
                    continue;
                }
                let idx = bind_idx[i];
                if idx < table.len() {
                    table[idx].epoch = cur_epoch;
                    any = true;
                }
            }
        });
    }
    for j in 0..prop_count {
        if (mask & (1 << (8 + j))) == 0 {
            continue;
        }
        let packed = BRIDGE_PLAN_BUF[30 + j * 4].load(Ordering::Relaxed);
        let tag = (packed & 0xff) as u8;
        let flags = ((packed >> 8) & 0xff) as u8;
        let val = match tag {
            LV_UNDEF | LV_NULL | LV_FALSE | LV_TRUE => LeaseVal {
                tag,
                aux: 0,
                bits: 0,
            },
            LV_NUM => {
                let lo = BRIDGE_PLAN_BUF[31 + j * 4].load(Ordering::Relaxed);
                let hi = BRIDGE_PLAN_BUF[32 + j * 4].load(Ordering::Relaxed);
                LeaseVal {
                    tag: LV_NUM,
                    aux: 0,
                    bits: u64::from(lo) | (u64::from(hi) << 32),
                }
            }
            LV_STR => {
                let id = BRIDGE_PLAN_BUF[31 + j * 4].load(Ordering::Relaxed);
                if id == 0 || id > STR_ID_TOTAL_CAP || cached_boa_string(id).is_none() {
                    continue;
                }
                LeaseVal {
                    tag: LV_STR,
                    aux: 0,
                    bits: u64::from(id),
                }
            }
            LV_OBJ => {
                let lo = BRIDGE_PLAN_BUF[31 + j * 4].load(Ordering::Relaxed);
                let hi = BRIDGE_PLAN_BUF[32 + j * 4].load(Ordering::Relaxed);
                let aux = BRIDGE_PLAN_BUF[33 + j * 4].load(Ordering::Relaxed);
                let weak = u64::from(lo) | (u64::from(hi) << 32);
                let Some(o) = weak_boa_get(weak) else {
                    continue;
                };
                if plan_proxy_raw_handle(&o).and_then(|(h, _)| fast_v8_slot(h)) != Some(aux) {
                    continue;
                }
                LeaseVal {
                    tag: LV_OBJ,
                    aux,
                    bits: weak,
                }
            }
            _ => continue,
        };
        prop_lease_prepare(slot, prop_keys[j]);
        if prop_lease_record(slot, prop_keys[j], flags, slot, val) {
            prop_lease_mark_hit(slot, prop_keys[j]);
            any = true;
        }
    }
    if any {
        BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_LIVE | BOA_STATE_VALUE));
    }
    true
}

enum V8PlanLookup {
    Missing,
    Rejected,
    Hit(u8),
    Seen,
    Probe,
    Stale {
        idx: usize,
        hits: u16,
        zero_hit_epochs: u8,
    },
}

fn probe_construct_method_plan(slot: u32, key_id: u32, ctor_slot: u32) -> u8 {
    if boa_state() & BOA_STATE_DIRTY != 0 && prop_lease_has_dirty_key(key_id) {
        flush_dirty_boa_to_v8_if_any();
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return 0;
    }
    let raw = __ks_v8_probe_fn_plan(slot, key_id, 0);
    if raw == 0 {
        record_v8_ctor_method_rejected(ctor_slot, key_id);
        return 0;
    }
    let id = raw.unsigned_abs() as usize;
    if id == 0 || id > V8_PLAN_MAX {
        record_v8_ctor_method_rejected(ctor_slot, key_id);
        return 0;
    }
    if raw < 0 {
        let compiled = compile_probed_v8_plan();
        V8_SCALAR_PLANS.with(|cell| {
            cell.borrow_mut()[id] = Some(compiled);
        });
    }
    if !v8_scalar_plan_usable(id) {
        record_v8_ctor_method_rejected(ctor_slot, key_id);
        return 0;
    }
    let brand_required = V8_SCALAR_PLANS.with(|cell| {
        cell.borrow()
            .get(id)
            .and_then(|p| p.as_ref())
            .and_then(|p| p.as_ref())
            .is_some_and(|c| c.plan.brand_method.is_some())
    });
    if brand_required && !v8_brand_ok_flag() {
        record_v8_ctor_method_rejected(ctor_slot, key_id);
        return 0;
    }
    let plan_id = id as u8;
    let hint_ctor = V8_CONSTRUCT_HINT.with(|c| {
        let mut h = c.get();
        if h.slot == slot {
            h.key_id = key_id;
            h.plan_id = plan_id;
            h.probe_first = false;
            h.epoch = epoch;
            c.set(h);
            Some(h.ctor_slot)
        } else {
            None
        }
    });
    if let Some(ctor_slot) = hint_ctor {
        update_pure_ctor_cache_hint(ctor_slot, key_id, plan_id);
    }
    plan_id
}

fn resolve_v8_plan_id(slot: u32, key_id: u32, mode: u8) -> u8 {
    if key_id == 0 {
        return 0;
    }
    let mut epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return 0;
    }
    if mode == 0 {
        let h = V8_CONSTRUCT_HINT.with(Cell::get);
        if h.epoch == epoch && h.slot == slot {
            if h.plan_id != 0 && h.key_id == key_id {
                return h.plan_id;
            }
            if h.probe_first {
                if v8_ctor_method_rejected(h.ctor_slot, key_id) {
                    return 0;
                }
                V8_CONSTRUCT_HINT.with(|c| {
                    let mut cur = c.get();
                    cur.probe_first = false;
                    c.set(cur);
                });
                return probe_construct_method_plan(slot, key_id, h.ctor_slot);
            }
        }
    }
    let base = v8_plan_set(slot, key_id, mode) * V8_BIND_WAYS;
    let lookup = V8_PLAN_BINDINGS.with(|cell| {
        let mut binds = cell.borrow_mut();
        let mut found = usize::MAX;
        for i in base..base + V8_BIND_WAYS {
            let entry = &binds[i];
            if entry.state != V8_PLAN_STATE_EMPTY
                && entry.slot == slot
                && entry.key_id == key_id
                && entry.mode == mode
            {
                found = i;
                break;
            }
        }
        if found == usize::MAX {
            return V8PlanLookup::Missing;
        }
        let entry = &mut binds[found];
        match entry.state {
            V8_PLAN_STATE_REJECTED => V8PlanLookup::Rejected,
            V8_PLAN_STATE_BOUND if entry.plan_id != 0 => {
                if entry.epoch == epoch {
                    entry.hits = entry.hits.saturating_add(1);
                    V8PlanLookup::Hit(entry.plan_id)
                } else {
                    V8PlanLookup::Stale {
                        idx: found,
                        hits: entry.hits,
                        zero_hit_epochs: entry.zero_hit_epochs,
                    }
                }
            }
            V8_PLAN_STATE_BOUND | V8_PLAN_STATE_SEEN => V8PlanLookup::Probe,
            _ => V8PlanLookup::Seen,
        }
    });
    let mut zero_hit_epochs = 0u8;
    match lookup {
        V8PlanLookup::Missing => {
            if !v8_known_plan_key(key_id, mode) {
                v8_plan_upsert(slot, key_id, mode, 0, V8_PLAN_STATE_SEEN, epoch, 0);
                return 0;
            }
        }
        V8PlanLookup::Rejected => return 0,
        V8PlanLookup::Hit(plan_id) => return plan_id,
        V8PlanLookup::Seen => {
            v8_plan_upsert(slot, key_id, mode, 0, V8_PLAN_STATE_SEEN, epoch, 0);
            return 0;
        }
        V8PlanLookup::Probe => {}
        V8PlanLookup::Stale {
            idx,
            hits,
            zero_hit_epochs: entry_zero,
        } => {
            if try_batch_revalidate_slot(idx, slot, epoch) {
                epoch = boa_to_v8_epoch();
                if epoch == 0 {
                    return 0;
                }
                let refreshed = V8_PLAN_BINDINGS.with(|cell| cell.borrow()[idx]);
                if refreshed.state == V8_PLAN_STATE_BOUND
                    && refreshed.plan_id != 0
                    && refreshed.epoch == epoch
                {
                    V8_PLAN_BINDINGS.with(|cell| {
                        let mut binds = cell.borrow_mut();
                        binds[idx].hits = binds[idx].hits.saturating_add(1);
                    });
                    return refreshed.plan_id;
                }
                zero_hit_epochs = refreshed.zero_hit_epochs;
            } else {
                let (table_hits, table_zero) = V8_PLAN_BINDINGS.with(|cell| {
                    let binds = cell.borrow();
                    match binds.get(idx) {
                        Some(entry) => (entry.hits, entry.zero_hit_epochs),
                        None => (hits, entry_zero),
                    }
                });
                if table_zero >= 3 {
                    return 0;
                }
                let next_zero = if table_hits == 0 {
                    table_zero.saturating_add(1)
                } else {
                    0
                };
                zero_hit_epochs = next_zero;
                V8_PLAN_BINDINGS.with(|cell| {
                    let mut binds = cell.borrow_mut();
                    if let Some(entry) = binds.get_mut(idx) {
                        entry.hits = 0;
                        entry.zero_hit_epochs = next_zero;
                    }
                });
                if zero_hit_epochs >= 2 {
                    return 0;
                }
            }
        }
    }
    if boa_state() & BOA_STATE_DIRTY != 0 && prop_lease_has_dirty_key(key_id) {
        flush_dirty_boa_to_v8_if_any();
    }
    epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return 0;
    }
    let raw = __ks_v8_probe_fn_plan(slot, key_id, u32::from(mode));
    if raw == 0 {
        v8_plan_upsert(slot, key_id, mode, 0, V8_PLAN_STATE_REJECTED, epoch, 0);
        return 0;
    }
    let id = raw.unsigned_abs() as usize;
    if id == 0 || id > V8_PLAN_MAX {
        v8_plan_upsert(slot, key_id, mode, 0, V8_PLAN_STATE_REJECTED, epoch, 0);
        return 0;
    }
    if raw < 0 {
        let compiled = compile_probed_v8_plan();
        V8_SCALAR_PLANS.with(|cell| {
            cell.borrow_mut()[id] = Some(compiled);
        });
    }
    let brand_required = V8_SCALAR_PLANS.with(|cell| {
        cell.borrow()
            .get(id)
            .and_then(|p| p.as_ref())
            .and_then(|p| p.as_ref())
            .map(|c| c.plan.brand_method.is_some())
    });
    let usable = brand_required.is_some();
    if usable && (brand_required != Some(true) || v8_brand_ok_flag()) {
        v8_plan_upsert(
            slot,
            key_id,
            mode,
            id as u8,
            V8_PLAN_STATE_BOUND,
            epoch,
            zero_hit_epochs,
        );
        id as u8
    } else {
        v8_plan_upsert(slot, key_id, mode, 0, V8_PLAN_STATE_REJECTED, epoch, 0);
        0
    }
}

fn v8_plan_write_this(slot: u32, key_id: u32, value: &BoaValue) -> bool {
    use crate::js::lease_table::ScalarUpdate;
    if let Some(lv) = scalar_lease_val(value) {
        let epoch = boa_to_v8_epoch();
        if epoch == 0 {
            return false;
        }
        let outcome = PROP_LEASES.with(|cell| {
            cell.borrow()
                .try_update_scalar(slot, key_id, lv.tag, 0, lv.bits, epoch)
        });
        if !matches!(outcome, ScalarUpdate::Updated) {
            return false;
        }
        boa_lease_mark_dirty();
        bump_proto_key_gen(key_id);
        true
    } else if let JsVariant::String(s) = value.variant() {
        if s.len() > PROP_LEASE_STRING_MAX {
            return false;
        }
        let updated = if let Some(id) = boa_string_intern_id(&s) {
            prop_lease_update(
                slot,
                key_id,
                LeaseVal {
                    tag: LV_STR,
                    aux: 0,
                    bits: u64::from(id),
                },
            ) == Some(true)
        } else {
            let replaced = prop_lease_lookup(slot, key_id).and_then(|(prev, _flags)| {
                if prev.tag == LV_BOA_STR && boa_lease_string_replace(prev.aux, s.clone()) {
                    Some(prev)
                } else {
                    boa_lease_string_push(s.clone()).map(|aux| LeaseVal {
                        tag: LV_BOA_STR,
                        aux,
                        bits: 0,
                    })
                }
            });
            replaced.is_some_and(|lv| prop_lease_update(slot, key_id, lv) == Some(true))
        };
        if updated {
            mark_string_lease_live();
        }
        updated
    } else {
        false
    }
}

struct BridgeV8PlanHost {
    slot: u32,
    this_key_ids: [u32; 4],
    obj_key_ids: [u32; 8],
    brand_ok: bool,
}

fn plan_proxy_raw_handle(obj: &JsObject) -> Option<(u64, JsObject)> {
    let Some(proxy) = obj.downcast_ref::<boa_engine::builtins::proxy::Proxy>() else {
        return None;
    };
    let (target, handler) = proxy.target_and_handler_ref()?;
    if !handler.is::<HostProxyTraps>() {
        return None;
    }
    let raw = read_v8_handle_raw_slots(target).or_else(|| read_v8_handle_sentinel(target))?;
    let inner = target.clone();
    drop(proxy);
    if raw & LAZY_ANY_HANDLE_MASK != 0 {
        return None;
    }
    Some((raw, inner))
}

fn plan_read_child_prop(
    obj: &JsObject,
    key_id: u32,
    key: Option<&JsString>,
    ctx: &mut Context,
) -> Option<BoaValue> {
    let (handle, target) = plan_proxy_raw_handle(obj)?;
    let child_slot = lease_slot(handle)?;
    if let Some((val, _flags)) = prop_lease_lookup(child_slot, key_id) {
        return lease_val_to_boa(val, ctx);
    }
    if has_lease_lookup(child_slot, key_id).is_some_and(|(present, _)| !present) {
        return Some(BoaValue::undefined());
    }
    match prop_lease_fill(child_slot, key_id, key, handle, &target, false, ctx) {
        Ok(Some(value)) => Some(value),
        _ => None,
    }
}

impl V8PlanHost for BridgeV8PlanHost {
    fn read_this_prop(&mut self, prop_idx: usize, _prop_name: &str) -> Option<BoaValue> {
        let key_id = *self.this_key_ids.get(prop_idx)?;
        let (val, _flags) = prop_lease_lookup(self.slot, key_id)?;
        match val.tag {
            LV_UNDEF => Some(BoaValue::undefined()),
            LV_NULL => Some(BoaValue::null()),
            LV_FALSE => Some(BoaValue::from(false)),
            LV_TRUE => Some(BoaValue::from(true)),
            LV_NUM => Some(BoaValue::from(f64::from_bits(val.bits))),
            LV_STR => cached_boa_string(val.bits as u32).map(BoaValue::from),
            LV_BOA_STR => boa_lease_string_get(val.aux).map(BoaValue::from),
            LV_OBJ => {
                let o = weak_boa_get(val.bits)?;
                if CC_ACTIVE.with(Cell::get) {
                    if let Some(n) = bridged_v8_handle_slots(&o) {
                        cc_touch_v8(n);
                    }
                }
                Some(o.into())
            }
            _ => None,
        }
    }

    fn can_write_this_prop(&mut self, prop_idx: usize, _prop_name: &str) -> bool {
        let Some(&key_id) = self.this_key_ids.get(prop_idx) else {
            return false;
        };
        let Some((_val, flags)) = prop_lease_lookup(self.slot, key_id) else {
            return false;
        };
        flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) == 0 && flags & PROP_FLAG_WRITABLE != 0
    }

    fn write_this_prop(&mut self, prop_idx: usize, _prop_name: &str, val: BoaValue) -> bool {
        let Some(&key_id) = self.this_key_ids.get(prop_idx) else {
            return false;
        };
        if !v8_plan_write_this(self.slot, key_id, &val) {
            return false;
        }
        v8_plan_clear_key(key_id);
        true
    }

    fn is_host_proxy(&self, obj: &JsObject) -> bool {
        bridged_v8_handle_slots(obj).is_some()
            || bridged_lazy_v8_id(obj).is_some()
            || bridged_lazy_ta_id(obj).is_some()
    }

    fn str_slice_pristine(&self) -> bool {
        v8_str_slice_pristine()
    }

    fn math_imul_pristine(&self) -> bool {
        plan_v8_math_imul_ok()
    }

    fn read_proxy_prop(
        &mut self,
        obj: &JsObject,
        prop_idx: usize,
        _prop_name: &str,
        ctx: &mut Context,
    ) -> Option<BoaValue> {
        let prop_key = *self.obj_key_ids.get(prop_idx)?;
        if prop_key == 0 {
            return None;
        }
        plan_read_child_prop(obj, prop_key, None, ctx)
    }

    fn read_proxy_dyn_prop(
        &mut self,
        obj: &JsObject,
        key: &JsString,
        ctx: &mut Context,
    ) -> Option<BoaValue> {
        let key_id = resolve_boa_key_id(key)?;
        plan_read_child_prop(obj, key_id, Some(key), ctx)
    }

    fn write_proxy_dyn_prop(
        &mut self,
        obj: &JsObject,
        key: &JsString,
        val: BoaValue,
        ctx: &mut Context,
    ) -> bool {
        let Some((handle, target)) = plan_proxy_raw_handle(obj) else {
            return false;
        };
        let Some(child_slot) = lease_slot(handle) else {
            return false;
        };
        let Some(key_id) = resolve_boa_key_id(key) else {
            return false;
        };
        match try_prop_lease_set(child_slot, key_id, &val, ctx) {
            Some(Ok(true)) => return true,
            Some(Ok(false)) | Some(Err(_)) => return false,
            None => {}
        }
        match prop_lease_fill(child_slot, key_id, Some(key), handle, &target, false, ctx) {
            Ok(Some(_)) => {
                matches!(
                    try_prop_lease_set(child_slot, key_id, &val, ctx),
                    Some(Ok(true))
                )
            }
            Ok(None) if has_lease_lookup(child_slot, key_id).is_some_and(|(p, c)| !p && c) => {
                matches!(
                    try_prop_lease_set(child_slot, key_id, &val, ctx),
                    Some(Ok(true))
                )
            }
            _ => false,
        }
    }

    fn string_ctor_pristine(&self) -> bool {
        v8_string_ctor_pristine()
    }

    fn brand_pristine(&self) -> bool {
        self.brand_ok
    }
}

fn v8_set_attr_plan_shape(ops: &[V8PlanOp]) -> bool {
    matches!(
        ops,
        [
            V8PlanOp::LoadThisProp { dst: d0, prop: 0 },
            V8PlanOp::LoadArg { dst: d1, arg: p0 },
            V8PlanOp::LoadArg { dst: d2, arg: p1 },
            V8PlanOp::ToStringPrim { dst: d3, src: s_val },
            V8PlanOp::SetDynProp { obj: s_obj, key: s_key, val: s_str },
            V8PlanOp::ReturnUndefined,
        ] if s_obj == d0
            && s_str == d3
            && ((*p0 == 0 && *p1 == 1 && s_key == d1 && s_val == d2)
                || (*p0 == 1 && *p1 == 0 && s_key == d2 && s_val == d1))
    )
}

fn fast_v8_get_attr_plan(
    slot: u32,
    compiled: &CompiledV8Plan,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Option<BoaValue> {
    match compiled.plan.ops.as_slice() {
        [
            V8PlanOp::LoadThisProp { dst: d0, prop: 0 },
            V8PlanOp::LoadArg { dst: d1, arg: 0 },
            V8PlanOp::LoadDynProp { dst: d2, obj: s0, key: s1 },
            V8PlanOp::LoadReg { dst: d3, src: r0 },
            V8PlanOp::LoadNull { dst: d4 },
            V8PlanOp::LoadReg { dst: d5, src: r1 },
            V8PlanOp::SelectUndef {
                dst: d6,
                cond: s2,
                when_undef: s3,
                otherwise: s4,
            },
            V8PlanOp::Return { src: s5 },
        ] if d0 == s0
            && d1 == s1
            && d2 == r0
            && d3 == s2
            && d4 == s3
            && d5 == s4
            && d2 == r1
            && d6 == s5 =>
        {
            let prop_key = *compiled.this_key_ids.first()?;
            if prop_key == 0 {
                return None;
            }
            let key_js = args.first()?.as_string()?;
            let key_id = resolve_boa_key_id(&key_js)?;
            let (lv, _) = prop_lease_lookup(slot, prop_key)?;
            if lv.tag != LV_OBJ {
                return None;
            }
            let (child_lv, _) = prop_lease_lookup(lv.aux, key_id)?;
            if child_lv.tag == LV_UNDEF {
                return Some(BoaValue::null());
            }
            lease_val_to_boa(child_lv, ctx)
        }
        _ => None,
    }
}

fn fast_v8_set_attr_plan(
    slot: u32,
    compiled: &CompiledV8Plan,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Option<BoaValue> {
    if !v8_string_ctor_pristine() {
        return None;
    }
    let prop_key = *compiled.this_key_ids.first()?;
    if prop_key == 0 {
        return None;
    }
    let key_js = args.first()?.as_string()?;
    let val_arg = args.get(1)?;
    let str_val = match val_arg.variant() {
        JsVariant::String(s) => BoaValue::from(s),
        JsVariant::Integer32(n) => BoaValue::from(JsString::from(n)),
        _ => return None,
    };
    let key_id = resolve_boa_key_id(&key_js)?;
    let (lv, _) = prop_lease_lookup(slot, prop_key)?;
    if lv.tag != LV_OBJ {
        return None;
    }
    match try_prop_lease_set(lv.aux, key_id, &str_val, ctx) {
        Some(Ok(true)) => Some(BoaValue::undefined()),
        _ => None,
    }
}

fn try_exec_v8_scalar_plan(
    slot: u32,
    key_id: u32,
    mode: u8,
    handle: u64,
    target: &JsObject,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Option<JsResult<BoaValue>> {
    let plan_id = resolve_v8_plan_id(slot, key_id, mode);
    if plan_id == 0 {
        return None;
    }
    let mut pending_set_plan: Option<Rc<CompiledV8Plan>> = None;
    let fast: Option<BoaValue> = V8_SCALAR_PLANS.with(|cell| -> Option<BoaValue> {
        let plans = cell.borrow();
        let compiled = plans
            .get(plan_id as usize)
            .and_then(|p| p.as_ref())
            .and_then(|p| p.as_ref())?;
        if !compiled.plan.is_pure_num {
            match compiled.plan.ops.as_slice() {
                [V8PlanOp::LoadThisProp { dst, prop: 0 }, V8PlanOp::Return { src }]
                    if dst == src =>
                {
                    let prop_key = compiled.this_key_ids[0];
                    if prop_key == 0 {
                        return None;
                    }
                    let (lv, _) = prop_lease_lookup(slot, prop_key)?;
                    return lease_val_to_boa(lv, ctx);
                }
                [V8PlanOp::LoadThisProp { dst: d0, prop: 0 }, V8PlanOp::LoadObjProp {
                    dst: d1,
                    src: s0,
                    prop: 0,
                }, V8PlanOp::LogicalOrStr {
                    dst: d2,
                    src: s1,
                    lit: 0,
                }, V8PlanOp::Return { src: s2 }]
                    if d0 == s0 && d1 == s1 && d2 == s2 =>
                {
                    let prop_key = compiled.this_key_ids[0];
                    let obj_key = compiled.obj_key_ids[0];
                    if prop_key == 0 || obj_key == 0 {
                        return None;
                    }
                    let (lv, _) = prop_lease_lookup(slot, prop_key)?;
                    if lv.tag != LV_OBJ {
                        return None;
                    }
                    let (child_lv, _) = prop_lease_lookup(lv.aux, obj_key)?;
                    let s = match child_lv.tag {
                        LV_STR => cached_boa_string(child_lv.bits as u32)?,
                        LV_BOA_STR => boa_lease_string_get(child_lv.aux)?,
                        _ => return None,
                    };
                    return if s.is_empty() {
                        compiled.plan.str_lit_js.first().cloned().map(BoaValue::from)
                    } else {
                        Some(BoaValue::from(s))
                    };
                }
                _ if v8_set_attr_plan_shape(&compiled.plan.ops) => {
                    pending_set_plan = Some(Rc::clone(compiled));
                    return None;
                }
                _ => return fast_v8_get_attr_plan(slot, compiled, args, ctx),
            }
        }
        let prop_count = compiled.plan.this_props.len();
        if prop_count == 0 {
            let mut this_vals = [0.0f64; MAX_THIS_PROPS];
            let (val, _) = exec_v8_pure_num_plan(
                &compiled.plan,
                args,
                &mut this_vals,
                0,
                plan_v8_math_imul_ok(),
            )?;
            return Some(val);
        }
        if prop_count > MAX_THIS_PROPS || !value_leases_live() {
            return None;
        }
        let epoch = boa_to_v8_epoch();
        if epoch == 0 {
            return None;
        }
        PROP_LEASES.with(|cell| -> Option<BoaValue> {
            let table = cell.borrow();
            let mut entry_idx = [0usize; MAX_THIS_PROPS];
            let mut this_vals = [0.0f64; MAX_THIS_PROPS];
            let mut this_writable = 0u8;
            for i in 0..prop_count {
                let prop_key = *compiled.this_key_ids.get(i)?;
                if prop_key == 0 {
                    return None;
                }
                let (idx, val, writable) = table.read_own_num(slot, prop_key, epoch)?;
                entry_idx[i] = idx;
                this_vals[i] = val;
                if writable {
                    this_writable |= 1u8 << i;
                }
            }
            let (val, dirty_mask) = exec_v8_pure_num_plan(
                &compiled.plan,
                args,
                &mut this_vals,
                this_writable,
                plan_v8_math_imul_ok(),
            )?;
            if dirty_mask != 0 {
                let mut all_written = true;
                let mut wrote_any = false;
                for i in 0..prop_count {
                    if (dirty_mask & (1u8 << i)) == 0 {
                        continue;
                    }
                    let prop_key = compiled.this_key_ids[i];
                    if !table.write_num_at(entry_idx[i], slot, prop_key, epoch, this_vals[i]) {
                        all_written = false;
                        continue;
                    }
                    wrote_any = true;
                    bump_proto_key_gen(prop_key);
                    v8_plan_clear_key(prop_key);
                }
                if wrote_any {
                    boa_lease_mark_dirty();
                }
                if !all_written {
                    return None;
                }
            }
            Some(val)
        })
    });
    if let Some(val) = fast {
        return Some(Ok(val));
    }
    if let Some(compiled) = pending_set_plan {
        if let Some(val) = fast_v8_set_attr_plan(slot, &compiled, args, ctx) {
            return Some(Ok(val));
        }
    }
    let compiled = V8_SCALAR_PLANS.with(|cell| {
        cell.borrow()
            .get(plan_id as usize)
            .cloned()
            .flatten()
            .flatten()
    })?;
    for i in 0..compiled.plan.this_props.len() {
        let Some(&prop_key) = compiled.this_key_ids.get(i) else {
            return None;
        };
        if prop_key == 0 {
            return None;
        }
        if prop_lease_lookup(slot, prop_key).is_some() {
            continue;
        }
        match prop_lease_fill(slot, prop_key, None, handle, target, false, ctx) {
            Ok(_) => {}
            Err(error) => return Some(Err(error)),
        }
        if prop_lease_lookup(slot, prop_key).is_none() {
            return None;
        }
    }
    // A brand plan reaches here only after this epoch's probe or revalidation
    // passed the brand check; restore the bit after later probes overwrote it.
    let has_brand = compiled.plan.brand_method.is_some();
    if has_brand && !v8_brand_ok_flag() {
        mark_v8_brand_ok();
    }
    let mut host = BridgeV8PlanHost {
        slot,
        this_key_ids: compiled.this_key_ids,
        obj_key_ids: compiled.obj_key_ids,
        brand_ok: !has_brand || v8_brand_ok_flag(),
    };
    match exec_v8_scalar_plan(&compiled.plan, args, &mut host, ctx) {
        V8PlanExec::Value(value) => Some(Ok(value)),
        V8PlanExec::Throw(error) => Some(Err(error)),
        V8PlanExec::Bail => None,
    }
}

fn enum_lease_lookup(handle: u64) -> Option<(u8, Rc<[JsString]>)> {
    if boa_state() & BOA_STATE_ENUM == 0 {
        return None;
    }
    let epoch = BOA_TO_V8_ENUM_EPOCH.with(Cell::get);
    if epoch == 0 {
        return None;
    }
    ENUM_LEASES.with(|cell| cell.borrow().lookup(handle, epoch))
}

fn enum_lease_record(handle: u64, proto_kind: u8, keys: Rc<[JsString]>) {
    let epoch = BOA_TO_V8_ENUM_EPOCH.with(Cell::get);
    if epoch == 0 {
        return;
    }
    ENUM_LEASES.with(|cell| cell.borrow_mut().record(handle, epoch, proto_kind, keys));
    mark_enum_lease_live();
}

fn enum_keys_to_boa(keys: &[u32]) -> Option<Vec<JsString>> {
    let mut out = Vec::with_capacity(keys.len());
    for &id in keys {
        out.push(boa_key_string_by_id(id)?);
    }
    Some(out)
}

fn build_prop_descriptor(value: &BoaValue, flags: u8) -> PropertyDescriptor {
    PropertyDescriptor::builder()
        .enumerable(flags & PROP_FLAG_ENUMERABLE != 0)
        .configurable(flags & PROP_FLAG_CONFIGURABLE != 0)
        .value(value.clone())
        .writable(flags & PROP_FLAG_WRITABLE != 0)
        .build()
}

fn prop_lease_descriptor(
    slot: u32,
    key_id: u32,
    key_js: Option<&JsString>,
    handle: u64,
    target: &JsObject,
    ctx: &mut Context,
) -> JsResult<Option<PropertyDescriptor>> {
    if prop_lease_lookup_negative(slot, key_id) {
        return Ok(None);
    }
    let (val, flags) = if let Some((val, flags)) = prop_lease_lookup(slot, key_id) {
        (val, flags)
    } else {
        let Some(value) = prop_lease_fill(slot, key_id, key_js, handle, target, false, ctx)? else {
            return Ok(None);
        };
        let Some((_val, flags)) = prop_lease_lookup(slot, key_id) else {
            return Ok(None);
        };
        if flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) != 0 {
            return Ok(None);
        }
        return Ok(Some(build_prop_descriptor(&value, flags)));
    };
    if flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) != 0 {
        return Ok(None);
    }
    let Some(value) = lease_val_to_boa_hit(slot, key_id, val, handle, target, ctx) else {
        return Ok(None);
    };
    Ok(Some(build_prop_descriptor(&value, flags)))
}

// Prototype cache for Boa objects bridged as V8 proxies: maps a V8 object slot to the Boa
// proxy of its V8 prototype, held weakly and guarded by the lease epoch.
fn proto_cache_lookup(slot: u32) -> Option<Option<JsObject>> {
    if !proto_leases_live() {
        return None;
    }
    let epoch = BOA_TO_V8_PROTO_EPOCH.with(Cell::get);
    if epoch == 0 {
        return None;
    }
    let entry = PROTO_CACHE.with(|cell| {
        let cache = cell.borrow();
        cache.entries[(slot as usize) & (PROTO_CACHE_SLOTS - 1)]
    });
    if entry.kind == PROTO_KIND_EMPTY || entry.slot != slot || entry.epoch != epoch {
        return None;
    }
    match entry.kind {
        PROTO_KIND_NULL => Some(None),
        PROTO_KIND_WEAK => {
            let upgraded =
                WEAK_BOA.with(|t| t.borrow().get_ref(entry.weak).and_then(|w| w.upgrade()));
            if let Some(o) = upgraded {
                return Some(Some(o));
            }
            PROTO_CACHE.with(|cell| {
                let mut cache = cell.borrow_mut();
                let e = &mut cache.entries[(slot as usize) & (PROTO_CACHE_SLOTS - 1)];
                if e.kind == PROTO_KIND_WEAK && e.weak == entry.weak {
                    *e = ProtoCacheEntry::EMPTY;
                }
            });
            WEAK_BOA.with(|t| {
                t.borrow_mut().release(entry.weak);
            });
            None
        }
        _ => None,
    }
}

fn proto_cache_record(slot: u32, proto: Option<&JsObject>) {
    let epoch = BOA_TO_V8_PROTO_EPOCH.with(Cell::get);
    if epoch == 0 {
        return;
    }
    if let Some(o) = proto {
        if let Some(h) = bridged_v8_handle_slots(o) {
            if let Some(ps) = fast_v8_slot(h) {
                mark_proto_slot(ps);
            }
        }
    }
    let entry = match proto {
        None => ProtoCacheEntry {
            slot,
            epoch,
            kind: PROTO_KIND_NULL,
            weak: 0,
        },
        Some(o) => ProtoCacheEntry {
            slot,
            epoch,
            kind: PROTO_KIND_WEAK,
            weak: weak_boa_insert(o),
        },
    };
    PROTO_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.entries[(slot as usize) & (PROTO_CACHE_SLOTS - 1)] = entry;
    });
    mark_proto_cache_live();
}

fn try_enum_lease_keys(handle: u64, ctx: &mut Context) -> Option<(u8, Rc<[JsString]>)> {
    if let Some((proto_kind, keys)) = enum_lease_lookup(handle) {
        return Some((proto_kind, keys));
    }
    let slot = fast_v8_slot(handle)?;
    let r = with_v8_lease(ctx, || __ks_v8_enum_snapshot(slot));
    if r != 1.0 && r != 2.0 {
        return None;
    }
    let proto_kind = r as u8;
    let count = KEY_BUF[0].load(Ordering::Relaxed) as usize;
    if count > ENUM_LEASE_KEYS {
        return None;
    }
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        ids.push(KEY_BUF[1 + i].load(Ordering::Relaxed));
    }
    let keys: Rc<[JsString]> = enum_keys_to_boa(&ids)?.into();
    enum_lease_record(handle, proto_kind, Rc::clone(&keys));
    Some((proto_kind, keys))
}

const RET_TAG_MASK: u32 = 0xf;

// Tags span the low nibble; PinSlab's 20-bit generation rides in the high bits of
// the tag word, keeping the full u64 handle exact without a 64-bit atomic pair.
#[inline]
fn store_ret_meta(base: usize, tag: u32, handle: u64) {
    let hi = (handle >> 32) as u32;
    BRIDGE_RET_META[base].store((hi << 4) | (tag & RET_TAG_MASK), Ordering::Relaxed);
    BRIDGE_RET_META[base + 1].store(handle as u32, Ordering::Relaxed);
}

#[inline]
fn store_v8_ret_meta(tag: u32, handle: u64) -> f64 {
    store_ret_meta(2, tag, handle);
    f64::NAN
}

#[inline]
fn load_host_ret_meta() -> (u32, u64) {
    let w0 = BRIDGE_RET_META[0].load(Ordering::Relaxed);
    let lo = BRIDGE_RET_META[1].load(Ordering::Relaxed);
    (
        w0 & RET_TAG_MASK,
        (u64::from(w0 >> 4) << 32) | u64::from(lo),
    )
}

pub(crate) fn context_ptr() -> *mut Context {
    ENTRY.with(|c| c.get().ctx)
}

pub(crate) fn with_context<R>(f: impl FnOnce(&mut Context) -> R) -> Option<R> {
    with_context_inner::<false, R>(f)
}

fn with_context_keep_lease<R>(f: impl FnOnce(&mut Context) -> R) -> Option<R> {
    with_context_inner::<true, R>(f)
}

fn with_context_inner<const KEEP_LEASE: bool, R>(f: impl FnOnce(&mut Context) -> R) -> Option<R> {
    let mut prev_pub = 0u32;
    let mut prev_frame_pub = 0u32;
    let mut for_in_live = false;
    let mut unchaperoned = false;
    let ptr = ENTRY.with(|cell| {
        let mut state = cell.get();
        let ptr = state.ctx;
        if ptr.is_null() {
            return ptr;
        }
        prev_pub = state.pub_depth;
        prev_frame_pub = state.frame_pub;
        for_in_live = state.flags & FLAG_FOR_IN_LIVE != 0;
        let depth = state.depth.saturating_add(1);
        state.depth = depth;
        if depth > state.max_depth {
            state.max_depth = depth;
        }
        // A nested entry without a new publication means a V8 call skipped
        // `with_v8`, which would alias a live `&mut Context`.
        unchaperoned = depth > 1 && state.pub_depth == state.frame_pub;
        let next_pub = state.pub_depth.wrapping_add(1);
        state.pub_depth = next_pub;
        state.frame_pub = next_pub;
        cell.set(state);
        ptr
    });
    if ptr.is_null() {
        return None;
    }
    if unchaperoned {
        UNCHAPERONED.with(|u| u.set(u.get() + 1));
    }
    crate::js::dom_fastpath::arm_v8_ran();
    let mut guard = EntryGuard {
        prev_pub,
        prev_frame_pub,
        for_in_live,
        flushed: false,
    };
    let ctx: &mut Context =
        // SAFETY: single-threaded wasm, and ENTRY.ctx always holds a pointer
        // whose provenance covers the whole Context allocation (the
        // persistent context is `Box::into_raw`'d, never re-boxed).
        //
        // Exclusivity — the property the old comment omitted, and the
        // one this bridge cannot get by simply refusing to nest, since
        // re-entry is a capability it DEPENDS on: `host_trap_get` holds boa's
        // `&mut Context` while it calls `Reflect::get` on a V8 value
        // that may be a boa-backed V8 Proxy, whose `shim_get` lands
        // back here. So the nested borrow must be a REBORROW of the
        // live one rather than a second sibling derived off the same
        // stale pointer, which is what made this UB.
        //
        // The discipline that buys that: every boa->V8 call that can
        // run page-reachable JS goes through `with_v8`, which publishes
        // a pointer DERIVED FROM the `&mut Context` it is handed and
        // restores the previous one on the way out (panic-safe; panics unwind
        // here). Its signature also mutably
        // borrows that reference for the span of the excursion, so the
        // borrow checker — not a comment — is what stops the outer
        // frame touching the Context while a nested borrow is alive.
        //
        // Result: reads of ENTRY.ctx only ever see a pointer derived from the
        // innermost live reference, so every `&mut Context` on the
        // stack is an ancestor of the ones below it. Properly nested
        // reborrows, and `noalias` on each of them holds.
        unsafe { &mut *ptr };
    if KEEP_LEASE {
        if lease_dirty_pending() {
            flush_dirty_only_chaperoned(ctx);
        }
    } else {
        flush_pending_and_bump_epoch_chaperoned(ctx);
    }
    let result = f(ctx);
    sync_plan_math_ok(ctx);
    let exiting_to_v8 = ENTRY.with(|cell| cell.get().depth == 1);
    if exiting_to_v8 {
        bump_v8_ctor_cache_epoch();
    }
    if KEEP_LEASE && !exiting_to_v8 {
        let state = boa_state();
        if guard.for_in_live || state & BOA_STATE_ENUM != 0 {
            bump_for_in_epoch();
        }
        flush_dirty_boa_to_v8_if_any();
    } else {
        flush_boa_to_v8_leases();
    }
    guard.mark_flushed();
    Some(result)
}

#[inline]
fn flush_dirty_only_chaperoned(ctx: &mut Context) {
    let _g = set_context_ptr(ctx as *mut Context);
    __ks_boa_lease_flush_dirty();
}

#[inline]
fn flush_lease_dirty_chaperoned(ctx: &mut Context) {
    let _g = set_context_ptr(ctx as *mut Context);
    v8_boa_lease_flush_all();
}

#[inline]
fn flush_pending_and_bump_epoch_chaperoned(ctx: &mut Context) {
    let state = lease_state();
    if state == 0 {
        return;
    }
    if state & V8_LEASE_DIRTY != 0 {
        flush_lease_dirty_chaperoned(ctx);
    } else {
        debug_assert!(state & V8_LEASE_LIVE != 0);
        BRIDGE_RET_META[V8_LEASE_STATE_WORD].store(0, Ordering::Relaxed);
        bump_lease_epoch();
    }
}

fn with_v8_lease_core<R>(ctx: &mut Context, f: impl FnOnce() -> R) -> R {
    let _g = set_context_ptr(ctx as *mut Context);
    // Clean V8->Boa leases stay flushed here: V8 proxy traps can mutate a
    // Boa prototype without invalidating other handles' inherited leases.
    flush_pending_and_bump_epoch();
    let r = f();
    flush_pending_and_bump_epoch();
    if crate::js::dom_fastpath::has_brands() {
        crate::js::dom_fastpath::arm_v8_ran();
    }
    r
}

// A clean single writeback leaves every other lease and the negative cache valid.
fn flush_dirty_boa_to_v8_if_any() {
    if boa_state() & BOA_STATE_DIRTY != 0 {
        flush_boa_to_v8_leases_slow(false);
    }
}

// The caller invalidates value leases and the proto cache right after this flush.
#[inline]
fn flush_dirty_boa_to_v8_before_invalidate() {
    if boa_state() & BOA_STATE_DIRTY != 0 {
        flush_boa_to_v8_leases_slow(false);
    }
}

// HAS-only leases skip value/proto invalidation work: only their epoch must advance.
#[cold]
#[inline(never)]
fn post_v8_lease_invalidate(non_live: u16) {
    if non_live == BOA_STATE_HAS {
        invalidate_has_leases();
        return;
    }
    flush_dirty_boa_to_v8_before_invalidate();
    invalidate_value_leases();
    invalidate_proto_cache();
}

pub(crate) fn with_v8<R>(ctx: &mut Context, f: impl FnOnce() -> R) -> R {
    let state = boa_state();
    let bump_for_in = |state: u16| {
        let for_in_live = ENTRY.with(|c| c.get().flags & FLAG_FOR_IN_LIVE != 0);
        if for_in_live || state & BOA_STATE_ENUM != 0 {
            bump_for_in_epoch();
        }
    };
    if (state & !(BOA_STATE_LIVE | BOA_STATE_NEG)) == 0 && lease_state() == 0 {
        let (guard, for_in_live) = set_context_ptr_and_for_in(ctx as *mut Context);
        if for_in_live {
            bump_for_in_epoch();
        }
        sync_plan_math_ok(ctx);
        let r = f();
        if lease_state() != 0 {
            flush_pending_and_bump_epoch();
        }
        if crate::js::dom_fastpath::has_brands() {
            crate::js::dom_fastpath::arm_v8_ran();
        }
        let for_in_after = guard.finish_check_for_in();
        let post = boa_state();
        let non_live = post & !(BOA_STATE_LIVE | BOA_STATE_NEG);
        if non_live != 0 {
            post_v8_lease_invalidate(non_live);
        } else if for_in_after || (post & BOA_STATE_ENUM != 0) {
            bump_for_in_epoch();
        }
        return r;
    }
    let non_live = state & !(BOA_STATE_LIVE | BOA_STATE_NEG);
    if non_live != 0 {
        post_v8_lease_invalidate(non_live);
    } else {
        bump_for_in(state);
    }
    sync_plan_math_ok(ctx);
    let r = with_v8_lease_core(ctx, f);
    let post = boa_state();
    let non_live = post & !(BOA_STATE_LIVE | BOA_STATE_NEG);
    if non_live != 0 {
        post_v8_lease_invalidate(non_live);
    } else {
        bump_for_in(post);
    }
    if boa_state() & BOA_STATE_PURE_CTOR != 0 {
        bump_v8_ctor_cache_epoch();
    }
    r
}

// Runs one direct V8 helper; the glue writes V8_LEASE_FLAGS_WORD != 0 when JS could have run.
fn with_v8_flag<R>(ctx: &mut Context, f: impl FnOnce() -> R) -> (R, bool) {
    flush_dirty_boa_to_v8_if_any();
    let _g = set_context_ptr(ctx as *mut Context);
    if lease_dirty_pending() {
        flush_pending_and_bump_epoch();
    }
    let saved = BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed);
    BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(0, Ordering::Relaxed);
    let r = f();
    flush_dirty_boa_to_v8_if_any();
    if crate::js::dom_fastpath::has_brands() {
        crate::js::dom_fastpath::arm_v8_ran();
    }
    let ran = BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed) != 0;
    BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(saved, Ordering::Relaxed);
    if ran && boa_state() & BOA_STATE_PURE_CTOR != 0 {
        bump_v8_ctor_cache_epoch();
    }
    let lease = lease_state();
    if (ran && lease != 0) || lease & V8_LEASE_DIRTY != 0 {
        flush_pending_and_bump_epoch();
    }
    (r, ran)
}

pub(crate) fn with_v8_lease<R>(ctx: &mut Context, f: impl FnOnce() -> R) -> R {
    with_v8_lease_core(ctx, f)
}

pub(crate) fn with_v8_quiet<R>(ctx: &mut Context, f: impl FnOnce() -> R) -> R {
    flush_boa_to_v8_leases();
    let _g = set_context_ptr(ctx as *mut Context);
    flush_pending_and_bump_epoch();
    let r = f();
    flush_pending_and_bump_epoch();
    r
}

// Tracks live Context borrows; Drop restores the state during unwind.
struct EntryGuard {
    prev_pub: u32,
    prev_frame_pub: u32,
    for_in_live: bool,
    flushed: bool,
}

impl EntryGuard {
    fn mark_flushed(&mut self) {
        self.flushed = true;
    }
}

impl Drop for EntryGuard {
    fn drop(&mut self) {
        if !self.flushed {
            ENTRY.with(|cell| {
                let mut s = cell.get();
                s.pub_depth = self.prev_pub;
                s.frame_pub = self.prev_frame_pub;
                s.flags |= FLAG_NEEDS_HEAL;
                cell.set(s);
            });
            flush_boa_to_v8_leases();
            let depth = ENTRY.with(|cell| {
                let mut s = cell.get();
                s.depth = s.depth.saturating_sub(1);
                cell.set(s);
                s.depth
            });
            if depth == 0 {
                clear_v8_plan_str_slice_ok();
            }
            return;
        }
        let depth = ENTRY.with(|cell| {
            let mut s = cell.get();
            s.pub_depth = self.prev_pub;
            s.frame_pub = self.prev_frame_pub;
            s.depth = s.depth.saturating_sub(1);
            cell.set(s);
            s.depth
        });
        if depth == 0 {
            clear_v8_plan_str_slice_ok();
        }
    }
}

// `heal_at_entry` only reclaims residual values on the outermost entry.
pub(crate) struct DepthGuard;

impl DepthGuard {
    pub(crate) fn enter() -> Self {
        ENTRY.with(|cell| {
            let mut s = cell.get();
            let depth = s.depth.saturating_add(1);
            s.depth = depth;
            if depth > s.max_depth {
                s.max_depth = depth;
            }
            cell.set(s);
        });
        DepthGuard
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        flush_boa_to_v8_leases();
        ENTRY.with(|cell| {
            let mut s = cell.get();
            s.depth = s.depth.saturating_sub(1);
            s.flags |= FLAG_NEEDS_HEAL;
            cell.set(s);
        });
    }
}

pub(crate) fn reentry_depth() -> (u32, u32, u64) {
    let (depth, max_depth) = ENTRY.with(|c| {
        let s = c.get();
        (s.depth, s.max_depth)
    });
    (depth, max_depth, UNCHAPERONED.with(Cell::get))
}

thread_local! {
    static BOA_STRICT: Cell<bool> = const { Cell::new(true) };
}

pub(crate) fn set_boa_strict(v: bool) {
    BOA_STRICT.with(|c| c.set(v));
}

fn boa_strict() -> bool {
    BOA_STRICT.with(|c| c.get())
}

// A feature-detection loop can swallow one throw per call, so only the first
// few are named; the rest would bury the console without saying more.
const SWALLOWED_CTOR_WARN_LIMIT: u32 = 16;

thread_local! {
    static SWALLOWED_CTOR_WARNS: Cell<u32> = const { Cell::new(0) };
}

fn warn_swallowed_ctor_throw(e: &impl std::fmt::Display) {
    let n = SWALLOWED_CTOR_WARNS.with(|c| {
        let n = c.get().saturating_add(1);
        c.set(n);
        n
    });
    if n <= SWALLOWED_CTOR_WARN_LIMIT {
        crate::console_warn_str(&format!("[ks-bridge] boa ctor threw (swallowed): {e}"));
    }
    if n == SWALLOWED_CTOR_WARN_LIMIT {
        crate::console_warn_str("[ks-bridge] further swallowed ctor throws are not logged");
    }
}

struct PinSlab<T> {
    entries: Vec<(u32, Option<T>)>,
    free: Vec<u32>,
    released: u64,
}

const PIN_GEN_MASK: u32 = 0xf_ffff;

impl<T> PinSlab<T> {
    fn get_ref(&self, h: u64) -> Option<&T> {
        let e = self.entries.get((h & 0xffff_ffff) as usize)?;
        if e.0 & PIN_GEN_MASK != (h >> 32) as u32 {
            return None;
        }
        e.1.as_ref()
    }
    // Borrows the stored value in place so a weak-handle upgrade never clones it first.
    fn with_upgraded<R>(&self, h: u64, f: impl FnOnce(&T) -> R) -> Option<R> {
        let e = self.entries.get((h & 0xffff_ffff) as usize)?;
        if e.0 & PIN_GEN_MASK != (h >> 32) as u32 {
            return None;
        }
        e.1.as_ref().map(f)
    }
}

impl<T: Clone> PinSlab<T> {
    const fn new() -> Self {
        PinSlab {
            entries: Vec::new(),
            free: Vec::new(),
            released: 0,
        }
    }
    fn insert(&mut self, v: T) -> u64 {
        if let Some(i) = self.free.pop() {
            let e = &mut self.entries[i as usize];
            e.1 = Some(v);
            return (((e.0 & PIN_GEN_MASK) as u64) << 32) | i as u64;
        }
        let i = self.entries.len() as u32;
        self.entries.push((0, Some(v)));
        i as u64
    }
    fn reserve(&mut self) -> u64 {
        if let Some(i) = self.free.pop() {
            let e = &self.entries[i as usize];
            return (((e.0 & PIN_GEN_MASK) as u64) << 32) | i as u64;
        }
        let i = self.entries.len() as u32;
        self.entries.push((0, None));
        i as u64
    }
    fn fill(&mut self, h: u64, v: T) -> bool {
        let Some(e) = self.entries.get_mut((h & 0xffff_ffff) as usize) else {
            return false;
        };
        if e.0 & PIN_GEN_MASK != (h >> 32) as u32 || e.1.is_some() {
            return false;
        }
        e.1 = Some(v);
        true
    }
    fn cancel(&mut self, h: u64) -> bool {
        let i = (h & 0xffff_ffff) as usize;
        let Some(e) = self.entries.get(i) else {
            return false;
        };
        if e.0 & PIN_GEN_MASK != (h >> 32) as u32 || e.1.is_some() {
            return false;
        }
        self.free.push(i as u32);
        true
    }
    fn get(&self, h: u64) -> Option<T> {
        let e = self.entries.get((h & 0xffff_ffff) as usize)?;
        if e.0 & PIN_GEN_MASK != (h >> 32) as u32 {
            return None;
        }
        e.1.clone()
    }
    // Existence only: `get` clones the value, which a caller that discards it
    // pays for on every probe (pin_v8_fn revalidates a handle per method read).
    fn contains(&self, h: u64) -> bool {
        let Some(e) = self.entries.get((h & 0xffff_ffff) as usize) else {
            return false;
        };
        e.0 & PIN_GEN_MASK == (h >> 32) as u32 && e.1.is_some()
    }
    fn release(&mut self, h: u64) -> Option<T> {
        let i = (h & 0xffff_ffff) as usize;
        let e = self.entries.get_mut(i)?;
        if e.0 & PIN_GEN_MASK != (h >> 32) as u32 || e.1.is_none() {
            return None;
        }
        let v = e.1.take();
        e.0 = e.0.wrapping_add(1);
        self.free.push(i as u32);
        self.released += 1;
        v
    }
    fn replace(&mut self, h: u64, v: T) -> Option<T> {
        let i = (h & 0xffff_ffff) as usize;
        let e = self.entries.get_mut(i)?;
        if e.0 & PIN_GEN_MASK != (h >> 32) as u32 {
            return None;
        }
        let current = e.1.as_mut()?;
        Some(std::mem::replace(current, v))
    }
    fn live(&self) -> usize {
        self.entries.len() - self.free.len()
    }
}

thread_local! {
    static V8: RefCell<PinSlab<JsValue>> = const { RefCell::new(PinSlab::new()) };
}

pub(crate) fn ever_minted() -> bool {
    BOA.with(|t| {
        let t = t.borrow();
        t.live() > 0 || t.released > 0
    })
}

pub(crate) fn bridge_pin_stats() -> (usize, usize, usize, u64, u64) {
    __ks_host_clear_val();
    (
        V8.with(|t| t.borrow().live()),
        BOA.with(|t| t.borrow().live()),
        BOA_V8.with(|t| t.borrow().live()),
        V8.with(|t| t.borrow().released),
        BOA.with(|t| t.borrow().released),
    )
}

// WeakRef and FinalizationRegistry are optional. Without them, pins remain
// alive until the isolate is destroyed.
struct WeakRt {
    weakref_ctor: Function,
    weakref_deref: Function,
    registry: JsValue,
    register: Function,
}

thread_local! {
    static WEAK_RT: RefCell<Option<Option<WeakRt>>> = const { RefCell::new(None) };
    static JS_FACTORY_READY: Cell<bool> = const { Cell::new(false) };
}

#[inline(never)]
fn weak_rt_init() -> Option<WeakRt> {
    let g: JsValue = js_sys::global().into();
    let wr = Reflect::get(&g, &JsValue::from_str("WeakRef"))
        .ok()?
        .dyn_into::<Function>()
        .ok()?;
    let proto = Reflect::get(&wr, &JsValue::from_str("prototype")).ok()?;
    let deref = Reflect::get(&proto, &JsValue::from_str("deref"))
        .ok()?
        .dyn_into::<Function>()
        .ok()?;
    let frc = Reflect::get(&g, &JsValue::from_str("FinalizationRegistry"))
        .ok()?
        .dyn_into::<Function>()
        .ok()?;
    // One registry per isolate; its Rust callback is a deliberate,
    // bounded leak (a single Closure for the isolate's lifetime).
    let cb = Closure::<dyn FnMut(JsValue)>::new(finalize_held);
    let registry = Reflect::construct(&frc, &Array::of1(cb.as_ref())).ok()?;
    cb.forget();
    let register = Reflect::get(&registry, &JsValue::from_str("register"))
        .ok()?
        .dyn_into::<Function>()
        .ok()?;
    JS_FACTORY_READY.with(|ready| ready.set(__ks_bridge_set_fr(&registry)));
    Some(WeakRt {
        weakref_ctor: wr,
        weakref_deref: deref,
        registry,
        register,
    })
}

fn log_missing_weak_runtime() {
    let g: JsValue = js_sys::global().into();
    let Ok(console) = Reflect::get(&g, &JsValue::from_str("console")) else {
        return;
    };
    let Ok(err) = Reflect::get(&console, &JsValue::from_str("error")) else {
        return;
    };
    let Some(f) = err.dyn_ref::<Function>() else {
        return;
    };
    let _ = f.call1(
        &console,
        &JsValue::from_str(
            "[kitesurf] FinalizationRegistry/WeakRef missing — bridge \
             pin eviction DISABLED; long-dwelling boa pages will leak \
             to the isolate memory cap",
        ),
    );
}

fn with_weak_rt<R>(f: impl FnOnce(&WeakRt) -> R) -> Option<R> {
    WEAK_RT.with(|c| {
        let mut b = c.borrow_mut();
        if b.is_none() {
            let rt = weak_rt_init();
            // Loud, once: without the weak machinery every crossing is
            // immortal again and boa-heavy pages OOM the isolate cap.
            if rt.is_none() {
                log_missing_weak_runtime();
            }
            *b = Some(rt);
        }
        b.as_ref().unwrap().as_ref().map(f)
    })
}

thread_local! {
    static WEAK_READY: Cell<u8> = const { Cell::new(0) };
}

#[inline]
fn weak_available() -> bool {
    match WEAK_READY.with(Cell::get) {
        1 => true,
        2 => false,
        _ => {
            let ok = with_weak_rt(|_| ()).is_some();
            WEAK_READY.with(|c| c.set(if ok { 1 } else { 2 }));
            ok
        }
    }
}

#[inline(never)]
fn make_weak(v: &JsValue) -> Option<JsValue> {
    with_weak_rt(|rt| Reflect::construct(&rt.weakref_ctor, &Array::of1(v)).ok()).flatten()
}

fn weak_deref(w: &JsValue) -> JsValue {
    with_weak_rt(|rt| rt.weakref_deref.call0(w).unwrap_or(JsValue::UNDEFINED))
        .unwrap_or(JsValue::UNDEFINED)
}

// Watch a minted wrapper: when V8 collects it, release the boa pin
// (+ its wrapper-cache slot) so boa GC can reclaim the object graph.
fn fr_register(wrapper: &JsValue, boa_pin: u64, wrapper_slot: Option<u64>) {
    if let Some(slot) = wrapper_slot {
        BOA_V8_PIN.with(|m| m.borrow_mut().insert(slot, boa_pin));
        invalidate_boa_v8_slot_cache();
    }
    let watched = match wrapper_slot {
        // boa_v8_store already holds this wrapper in a WeakRef.
        Some(slot) if weak_available() => Some(PinWrapper::Slot(slot)),
        _ => make_weak(wrapper).map(PinWrapper::Weak),
    };
    if let Some(w) = watched {
        PIN_WRAPPER.with(|m| m.borrow_mut().insert(boa_pin, w));
        CC.with(|s| s.borrow_mut().wrapper_gen += 1);
    }
    let _ = with_weak_rt(|rt| {
        let held = Array::of2(
            &JsValue::from_f64(boa_pin as f64),
            &JsValue::from_f64(wrapper_slot.map(|h| h as f64).unwrap_or(-1.0)),
        );
        let _ = rt.register.call2(&rt.registry, wrapper, &held);
    });
}

// Release a boa_v8_store slot when its V8 value dies, for a value with no boa pin of its own.
fn fr_register_slot(value: &JsValue, slot: u64) {
    let _ = with_weak_rt(|rt| {
        let held = Array::of2(&JsValue::from_f64(-1.0), &JsValue::from_f64(slot as f64));
        let _ = rt.register.call2(&rt.registry, value, &held);
    });
}

fn finalize_boa_pin(pin: u64) {
    BOA.with(|t| {
        t.borrow_mut().release(pin);
    });
    SLOTTED.with(|s| s.borrow_mut().remove(&pin));
    let watched = PIN_WRAPPER.with(|m| m.borrow_mut().remove(&pin)).is_some();
    CC.with(|s| {
        let mut s = s.borrow_mut();
        s.pin_comp.remove(&pin);
        if watched {
            s.wrapper_gen += 1;
        }
    });
    let tramp_key = METHOD_TRAMP_BY_PIN.with(|m| m.borrow_mut().remove(&pin));
    if let Some(key) = tramp_key {
        METHOD_TRAMP_CACHE.with(|m| {
            let mut map = m.borrow_mut();
            if map.get(&key).is_some_and(|&(p, _)| p == pin) {
                map.remove(&key);
            }
        });
    }
}

fn finalize_v8_slot(slot: u64) {
    BOA_V8_PIN.with(|m| m.borrow_mut().remove(&slot));
    BOA_V8.with(|t| {
        t.borrow_mut().release(slot);
    });
    invalidate_boa_v8_slot_cache();
}

// Runs as its own V8 job, never inside a synchronous bridge call, so
// the slab borrows here can't collide with an in-flight crossing.
fn finalize_held(held: JsValue) {
    drain_v8_releases();
    if let Some(arr) = held.dyn_ref::<Array>() {
        let boa_pin = arr.get(0).as_f64().unwrap_or(-1.0);
        let slot = arr.get(1).as_f64().unwrap_or(-1.0);
        if boa_pin >= 0.0 {
            finalize_boa_pin(boa_pin as u64);
        }
        if slot >= 0.0 {
            finalize_v8_slot(slot as u64);
        }
        return;
    }
    // New Boa objects register their BOA_V8 slot alone; the pin rides BOA_V8_PIN.
    // Method wrappers encode bit 52 above a shared function pin handle.
    if let Some(slot) = held.as_f64().filter(|s| *s >= 0.0) {
        let n = slot as u64;
        if n >= (1u64 << 52) {
            release_method_fn(n - (1u64 << 52));
            return;
        }
        let pin = BOA_V8_PIN.with(|m| m.borrow().get(&n).copied());
        if let Some(pin) = pin {
            finalize_boa_pin(pin);
        }
        finalize_v8_slot(n);
    }
}

// A V8 pin releases when Boa collects its proxy. Drop only queues the handle
// because JS cannot run during a GC sweep; the next bridge entry drains it.
thread_local! {
    static V8_RELEASE_QUEUE: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    static LAZY_TA_WEAK_RELEASE_QUEUE: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    static V8_RELEASE_PENDING: Cell<bool> = const { Cell::new(false) };
}

struct KsV8Release {
    handle: Cell<u64>,
    // A method proxy's receiver pin rides the same sentinel, so its call trap reads both
    // handles from one own-data read and Drop queues both releases.
    this_handle: Option<u64>,
    // The receiver's boa target rides here too, so a live method keeps its receiver (and the
    // pin its own sentinel holds) alive without a second hidden property on the target.
    receiver: Cell<Option<JsObject>>,
}
impl boa_engine::gc::Finalize for KsV8Release {}
// SAFETY: `receiver` is a GC handle this object owns, so it is traced; recording the
// handles touches no heap and only feeds the cycle collector's census.
unsafe impl boa_engine::gc::Trace for KsV8Release {
    unsafe fn trace(&self, tracer: &mut boa_engine::gc::Tracer) {
        let handle = self.handle.get();
        if handle & LAZY_ANY_HANDLE_MASK == 0 {
            CENSUS_SINK.with(|s| {
                if let Some(v) = s.borrow_mut().as_mut() {
                    v.push(handle);
                    if let Some(t) = self.this_handle {
                        v.push(t);
                    }
                }
            });
        }
        // SAFETY: `receiver` is owned by this object, so it stays live for the whole mark.
        unsafe { boa_engine::gc::Trace::trace(&self.receiver, tracer) };
    }
    unsafe fn trace_non_roots(&self) {
        // SAFETY: same contract as `trace`, on the non-root pass the collector walks.
        unsafe { boa_engine::gc::Trace::trace_non_roots(&self.receiver) };
    }
    fn run_finalizer(&self) {
        boa_engine::gc::Finalize::finalize(self);
        boa_engine::gc::Trace::run_finalizer(&self.receiver);
    }
}

thread_local! {
    static CENSUS_SINK: RefCell<Option<Vec<u64>>> = const { RefCell::new(None) };
}

#[inline(never)]
fn census_sink_reset() {
    CENSUS_SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
}

#[inline(never)]
fn census_sink_take() -> Vec<u64> {
    CENSUS_SINK
        .with(|s| s.borrow_mut().take())
        .unwrap_or_default()
}

#[inline(never)]
fn census_sink_clear() {
    CENSUS_SINK.with(|s| *s.borrow_mut() = None);
}

// Each heap pins what it hands the other, so a cycle through the seam is invisible to both GCs.
// The collector hands V8 the boa-unreachable ("gray") graph as keeper ephemerons on the gray pins'
// wrappers and weakens those V8 pins, turning the cycle V8-only. Any re-entry (get_boa, get_v8,
// an identity-cache hit) makes its component strong again first.
struct CycleState {
    comps: Vec<Vec<u64>>,
    pin_comp: rustc_hash::FxHashMap<u64, usize>,
    // V8 handles whose slab entry holds a WeakRef. None: the object is gone.
    weak: rustc_hash::FxHashMap<u64, Option<usize>>,
    keepers: Option<WeakMap>,
    runs: u64,
    weakened: u64,
    revoked: u64,
    dead_reads: u64,
    last_gray_pins: usize,
    last_ms: f64,
    idle_sig: Option<[u64; 9]>,
    skipped: u64,
    gray_sig: Option<u64>,
    idle_streak: u32,
    backoff_ticks: u32,
    // Bumped whenever a pin's watched wrapper is added or dropped.
    wrapper_gen: u64,
    epoch_wrapper_gen: u64,
    epoch_revoked: u64,
    carried: u64,
}

impl CycleState {
    // Const so the cell lives in a static: a lazy thread-local init shim built the whole
    // `CycleState` on the stack (256 B of shadow stack) the first time it ran.
    const fn new() -> Self {
        CycleState {
            comps: Vec::new(),
            pin_comp: std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher),
            weak: std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher),
            keepers: None,
            runs: 0,
            weakened: 0,
            revoked: 0,
            dead_reads: 0,
            last_gray_pins: 0,
            last_ms: 0.0,
            idle_sig: None,
            skipped: 0,
            gray_sig: None,
            idle_streak: 0,
            backoff_ticks: 0,
            wrapper_gen: 0,
            epoch_wrapper_gen: 0,
            epoch_revoked: 0,
            carried: 0,
        }
    }
}

// Each epoch that rebuilds the previous gray graph doubles the wait before the next, up to 2^4
// ticks; a different graph resets it. Skipping only keeps pins strong longer, so a cycle formed
// meanwhile is collected late, not leaked.
const CC_MAX_IDLE_SHIFT: u32 = 4;

#[inline(never)]
fn gray_graph_sig(g: &GrayGraph) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = rustc_hash::FxHasher::default();
    g.pins.hash(&mut h);
    g.handles.hash(&mut h);
    g.children.hash(&mut h);
    h.finish()
}

thread_local! {
    static CC: RefCell<CycleState> = const { RefCell::new(CycleState::new()) };
    static CC_ACTIVE: Cell<bool> = const { Cell::new(false) };
    // Mirrors `!CC.weak.is_empty()` so the hot slot read skips borrowing CC.
    static HAS_WEAK_V8: Cell<bool> = const { Cell::new(false) };
    // Mirrors a non-empty `CC.pin_comp` so `get_boa` skips the pin check while strong.
    static HAS_WEAK_BOA: Cell<bool> = const { Cell::new(false) };
    // Boa pin -> the V8 wrapper whose death releases it, held weakly.
    static PIN_WRAPPER: RefCell<rustc_hash::FxHashMap<u64, PinWrapper>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
}

enum PinWrapper {
    // The wrapper's BOA_V8 identity-cache slot, released together with the pin.
    Slot(u64),
    Weak(JsValue),
}

#[inline(never)]
fn pin_wrapper(pin: u64) -> Option<JsValue> {
    let (weak, slot) = PIN_WRAPPER.with(|m| match m.borrow().get(&pin)? {
        PinWrapper::Slot(slot) => BOA_V8
            .with(|t| t.borrow().get(*slot))
            .map(|v| (v, Some(*slot))),
        PinWrapper::Weak(w) => Some((w.clone(), None)),
    })?;
    if weak.is_undefined() {
        return slot.map(|s| __ks_v8_boa_slot_deref(s as f64));
    }
    Some(weak_deref(&weak))
}

fn cc_weak_state(h: u64) -> Option<Option<usize>> {
    if !HAS_WEAK_V8.with(Cell::get) {
        return None;
    }
    CC.with(|s| s.borrow().weak.get(&h).copied())
}

fn cc_sync_active() {
    let (active, weak_boa) = CC.with(|s| {
        let s = s.borrow();
        (!s.weak.is_empty(), !s.pin_comp.is_empty())
    });
    CC_ACTIVE.with(|a| a.set(active));
    HAS_WEAK_V8.with(|a| a.set(active));
    HAS_WEAK_BOA.with(|a| a.set(weak_boa));
}

// Make a component strong again. A pin whose object V8 already collected
// stays weak (and dead) until its sentinel releases the slot.
fn cc_revoke(c: usize) {
    let hs = CC.with(|s| {
        s.borrow_mut()
            .comps
            .get_mut(c)
            .map(std::mem::take)
            .unwrap_or_default()
    });
    if hs.is_empty() {
        return;
    }
    for h in hs {
        if !CC.with(|s| s.borrow().weak.contains_key(&h)) {
            continue;
        }
        let target = V8
            .with(|t| t.borrow().get(h))
            .map(|w| weak_deref(&w))
            .filter(|v| !v.is_undefined());
        CC.with(|s| {
            let mut s = s.borrow_mut();
            match target {
                Some(v) => {
                    V8.with(|t| {
                        let mut t = t.borrow_mut();
                        let restored = t.replace(h, v).is_some();
                        if restored {
                            if let Some(vref) = t.get_ref(h) {
                                __ks_v8_mirror_set(h as u32, vref);
                            }
                        }
                    });
                    s.weak.remove(&h);
                }
                None => {
                    s.weak.insert(h, None);
                }
            }
        });
    }
    CC.with(|s| s.borrow_mut().revoked += 1);
    cc_sync_active();
}

fn cc_touch_v8(h: u64) {
    if let Some(Some(c)) = cc_weak_state(h) {
        cc_revoke(c);
    }
}

#[inline(never)]
fn cc_touch_pin(pin: u64) {
    if !CC_ACTIVE.with(Cell::get) {
        return;
    }
    if let Some(c) = CC.with(|s| s.borrow().pin_comp.get(&pin).copied()) {
        cc_revoke(c);
    }
}

use crate::js::boa_cc_graph::{condense, GrayGraph};

#[inline(never)]
fn gray_graph_census(pins: &[u64], keys: &[boa_engine::gc::CensusKey]) -> GrayGraph {
    use std::collections::HashSet;
    census_sink_reset();
    // SAFETY: every key is the census key of a live pin box in the caller's borrowed entries.
    // The borrow lasts for the whole census, so nothing is swept or freed.
    let graph = unsafe {
        boa_engine::gc::census(keys, |c| {
            let rooted: HashSet<u64> = census_sink_take().into_iter().collect();
            let cell = std::cell::RefCell::new(c);
            let mut is_marked = |key| cell.borrow().is_marked(key);
            let mut children = |key| cell.borrow_mut().children(key);
            build_gray_graph(pins, keys, rooted, &mut is_marked, &mut children)
        })
    };
    census_sink_clear();
    graph
}

#[inline(never)]
fn gray_graph() -> GrayGraph {
    use std::collections::HashSet;
    let registered: HashSet<u64> = PIN_WRAPPER.with(|m| m.borrow().keys().copied().collect());
    BOA.with(|t| {
        let t = t.borrow();
        // Only pins a wrapper's death can release are discounted; any other
        // pin is permanent, so it stays a root.
        let mut pins = Vec::new();
        let mut keys = Vec::new();
        for (i, (gen, o)) in t.entries.iter().enumerate() {
            let Some(o) = o else { continue };
            let h = ((u64::from(*gen & PIN_GEN_MASK)) << 32) | i as u64;
            if registered.contains(&h) {
                pins.push(h);
                keys.push(o.census_key());
            }
        }
        gray_graph_census(&pins, &keys)
    })
}

// Intermediate adjacency of the gray census walk.
struct GrayBuilder {
    index: std::collections::HashMap<boa_engine::gc::CensusKey, usize>,
    nodes: Vec<boa_engine::gc::CensusKey>,
    edges: Vec<Vec<usize>>,
    owned: Vec<Vec<u64>>,
    stack: Vec<usize>,
    gray_pins: Vec<(u64, usize)>,
}

impl GrayBuilder {
    #[inline(never)]
    fn new() -> Self {
        Self {
            index: std::collections::HashMap::new(),
            nodes: Vec::new(),
            edges: Vec::new(),
            owned: Vec::new(),
            stack: Vec::new(),
            gray_pins: Vec::new(),
        }
    }

    #[inline(never)]
    fn intern(&mut self, key: boa_engine::gc::CensusKey) -> (usize, bool) {
        if let Some(n) = self.lookup(key) {
            return (n, false);
        }
        let n = self.nodes.len();
        self.insert_index(key, n);
        self.push_node(key);
        (n, true)
    }

    #[inline(never)]
    fn lookup(&self, key: boa_engine::gc::CensusKey) -> Option<usize> {
        self.index.get(&key).copied()
    }

    #[inline(never)]
    fn insert_index(&mut self, key: boa_engine::gc::CensusKey, n: usize) {
        self.index.insert(key, n);
    }

    #[inline(never)]
    fn push_node(&mut self, key: boa_engine::gc::CensusKey) {
        self.nodes.push(key);
        self.edges.push(Vec::new());
        self.owned.push(Vec::new());
    }
}

#[inline(never)]
fn gray_scan_children(
    key: boa_engine::gc::CensusKey,
    rooted: &std::collections::HashSet<u64>,
    children: &mut dyn FnMut(boa_engine::gc::CensusKey) -> Vec<boa_engine::gc::CensusKey>,
) -> (Vec<boa_engine::gc::CensusKey>, Vec<u64>) {
    census_sink_reset();
    // `nodes` only holds keys of live boxes reached from `keys`.
    let kids = children(key);
    let hs = census_sink_take();
    let owned = hs.into_iter().filter(|h| !rooted.contains(h)).collect();
    (kids, owned)
}

#[inline(never)]
fn gray_link_child(
    b: &mut GrayBuilder,
    x: usize,
    kid: boa_engine::gc::CensusKey,
    is_marked: &mut dyn FnMut(boa_engine::gc::CensusKey) -> bool,
) {
    // A child of a live box is live.
    if is_marked(kid) {
        return;
    }
    let (y, is_new) = b.intern(kid);
    if is_new {
        b.stack.push(y);
    }
    b.edges[x].push(y);
}

#[inline(never)]
fn gray_drain_reachable(
    b: &mut GrayBuilder,
    rooted: &std::collections::HashSet<u64>,
    is_marked: &mut dyn FnMut(boa_engine::gc::CensusKey) -> bool,
    children: &mut dyn FnMut(boa_engine::gc::CensusKey) -> Vec<boa_engine::gc::CensusKey>,
) {
    while let Some(x) = b.stack.pop() {
        let key = b.nodes[x];
        let (kids, owned) = gray_scan_children(key, rooted, children);
        b.owned[x] = owned;
        for kid in kids {
            gray_link_child(b, x, kid, is_marked);
        }
    }
}

#[inline(never)]
fn gray_scan_pin(
    b: &mut GrayBuilder,
    pin: u64,
    key: boa_engine::gc::CensusKey,
    rooted: &std::collections::HashSet<u64>,
    is_marked: &mut dyn FnMut(boa_engine::gc::CensusKey) -> bool,
    children: &mut dyn FnMut(boa_engine::gc::CensusKey) -> Vec<boa_engine::gc::CensusKey>,
) {
    if is_marked(key) {
        return;
    }
    let (start, is_new) = b.intern(key);
    if is_new {
        b.stack.push(start);
    }
    b.gray_pins.push((pin, start));
    gray_drain_reachable(b, rooted, is_marked, children);
}

#[inline(never)]
fn gray_scan_pins(
    b: &mut GrayBuilder,
    pins: &[u64],
    keys: &[boa_engine::gc::CensusKey],
    rooted: &std::collections::HashSet<u64>,
    is_marked: &mut dyn FnMut(boa_engine::gc::CensusKey) -> bool,
    children: &mut dyn FnMut(boa_engine::gc::CensusKey) -> Vec<boa_engine::gc::CensusKey>,
) {
    // `keys` keeps each pin handle live for the census.
    for (pin, key) in pins.iter().zip(keys) {
        gray_scan_pin(b, *pin, *key, rooted, is_marked, children);
    }
}

// The census walk runs out of line so its graph bookkeeping stays out of the collector
// epoch's frame. The unsafe census reads are supplied by the caller's closures, passed as
// `dyn` so each phase has one non-generic body.
#[inline(never)]
fn build_gray_graph(
    pins: &[u64],
    keys: &[boa_engine::gc::CensusKey],
    rooted: std::collections::HashSet<u64>,
    is_marked: &mut dyn FnMut(boa_engine::gc::CensusKey) -> bool,
    children: &mut dyn FnMut(boa_engine::gc::CensusKey) -> Vec<boa_engine::gc::CensusKey>,
) -> GrayGraph {
    let mut b = GrayBuilder::new();
    gray_scan_pins(&mut b, pins, keys, &rooted, is_marked, children);
    finish_gray_graph(&mut b)
}

type CondenseFn = fn(Vec<(u64, usize)>, &[Vec<usize>], Vec<Vec<u64>>) -> GrayGraph;

#[inline(never)]
fn finish_gray_graph(b: &mut GrayBuilder) -> GrayGraph {
    let gray_pins = std::mem::take(&mut b.gray_pins);
    let edges = std::mem::take(&mut b.edges);
    let owned = std::mem::take(&mut b.owned);
    // Keep Tarjan's single-use body out of this frame.
    let condense_fn: CondenseFn = condense;
    let condense_fn = std::hint::black_box(condense_fn);
    condense_fn(gray_pins, &edges, owned)
}

// Everything an epoch's result depends on. New gray garbage needs a boa
// allocation (heap bytes), a pin or wrapper change, a release, or a
// revocation, so an unchanged signature means the last epoch's weakening
// still stands and a rerun would only redo it.
#[inline(never)]
fn cc_idle_sig() -> [u64; 9] {
    let (v8, boa, wrappers, rel_v8, rel_boa) = bridge_pin_stats();
    let heap = boa_engine::gc::heap_stats().0 as u64;
    [
        v8 as u64,
        boa as u64,
        wrappers as u64,
        rel_v8,
        rel_boa,
        heap,
        CC.with(|s| s.borrow().revoked),
        V8_RELEASE_QUEUE.with(|q| q.borrow().len() as u64),
        PIN_WRAPPER.with(|m| m.borrow().len() as u64),
    ]
}

#[inline(never)]
fn cc_idle_matches() -> bool {
    let sig = cc_idle_sig();
    CC.with(|s| s.borrow().idle_sig.as_ref() == Some(&sig))
}

#[inline(never)]
fn cc_should_skip(idle_skip: bool) -> bool {
    if idle_skip {
        let backing_off = CC.with(|s| {
            let mut s = s.borrow_mut();
            let wait = s.backoff_ticks > 0;
            if wait {
                s.backoff_ticks -= 1;
                s.skipped += 1;
            }
            wait
        });
        if backing_off {
            return true;
        }
    }
    if idle_skip && cc_idle_matches() {
        CC.with(|s| s.borrow_mut().skipped += 1);
        return true;
    }
    false
}

#[inline(never)]
fn cc_carry_epoch(gray_sig: u64) -> bool {
    CC.with(|s| {
        let mut st = s.borrow_mut();
        let carry = st.keepers.is_some()
            && st.gray_sig == Some(gray_sig)
            && st.revoked == st.epoch_revoked
            && st.wrapper_gen == st.epoch_wrapper_gen;
        if carry {
            st.carried += 1;
        }
        carry
    })
}

#[inline(never)]
fn cc_retire_previous_epoch() {
    let epochs = CC.with(|s| s.borrow().comps.len());
    for c in 0..epochs {
        cc_revoke(c);
    }
    CC.with(|s| {
        let mut s = s.borrow_mut();
        s.comps.clear();
        s.pin_comp.clear();
        s.keepers = None;
    });
}

#[inline(never)]
fn cc_keeper_v8(h: u64) -> Option<JsValue> {
    V8.with(|t| t.borrow().get(h))
}

#[inline(never)]
fn cc_keeper_own_one(h: u64) -> Option<(u64, JsValue)> {
    if cc_weak_state(h).is_some() {
        return None;
    }
    let v = cc_keeper_v8(h)?;
    if v.is_object() || v.is_function() {
        Some((h, v))
    } else {
        None
    }
}

#[inline(never)]
fn cc_keeper_own(handles: &[u64]) -> Vec<(u64, JsValue)> {
    let mut own = Vec::new();
    for &h in handles {
        if let Some(entry) = cc_keeper_own_one(h) {
            own.push(entry);
        }
    }
    own
}

#[inline(never)]
fn cc_keeper_kid(c: usize, keeper: &[Option<JsValue>]) -> Option<&JsValue> {
    keeper[c].as_ref()
}

#[inline(never)]
fn cc_keeper_kids<'a>(children: &[usize], keeper: &'a [Option<JsValue>]) -> Vec<&'a JsValue> {
    let mut kids = Vec::new();
    for &c in children {
        if let Some(k) = cc_keeper_kid(c, keeper) {
            kids.push(k);
        }
    }
    kids
}

#[inline(never)]
fn cc_keeper_push_own(arr: &Array, own: &[(u64, JsValue)]) {
    for (_, v) in own {
        arr.push(v);
    }
}

#[inline(never)]
fn cc_keeper_push_kids(arr: &Array, kids: &[&JsValue]) {
    for &k in kids {
        arr.push(k);
    }
}

#[inline(never)]
fn cc_keeper_array(own: &[(u64, JsValue)], kids: &[&JsValue]) -> JsValue {
    let arr = Array::new();
    cc_keeper_push_own(&arr, own);
    cc_keeper_push_kids(&arr, kids);
    arr.into()
}

#[inline(never)]
fn cc_keeper_combine(own: &[(u64, JsValue)], kids: &[&JsValue]) -> Option<JsValue> {
    match (own.len(), kids.len()) {
        (0, 0) => None,
        (0, 1) => Some(kids[0].clone()),
        _ => Some(cc_keeper_array(own, kids)),
    }
}

type SccOwnValues = Vec<Vec<(u64, JsValue)>>;

#[inline(never)]
fn cc_keeper_lists(g: &GrayGraph) -> (Vec<Option<JsValue>>, SccOwnValues) {
    let mut keeper: Vec<Option<JsValue>> = Vec::with_capacity(g.handles.len());
    let mut values: SccOwnValues = Vec::with_capacity(g.handles.len());
    for s in 0..g.handles.len() {
        let own = cc_keeper_own(&g.handles[s]);
        let entry = {
            let kids = cc_keeper_kids(&g.children[s], &keeper);
            cc_keeper_combine(&own, &kids)
        };
        keeper.push(entry);
        values.push(own);
    }
    (keeper, values)
}

#[inline(never)]
fn cc_keeper_set(keepers: &WeakMap, pin: u64, k: &JsValue) {
    let Some(w) = pin_wrapper(pin) else {
        return;
    };
    if !w.is_object() && !w.is_function() {
        return;
    }
    keepers.set(w.unchecked_ref(), k);
}

#[inline(never)]
fn cc_keeper_bind(g: &GrayGraph, keeper: &[Option<JsValue>]) -> WeakMap {
    // The ephemerons must be in place before any slab entry turns weak: a
    // V8 GC can run at any allocation below.
    let keepers = WeakMap::new();
    for &(pin, s) in &g.pins {
        let Some(k) = keeper[s].as_ref() else {
            continue;
        };
        cc_keeper_set(&keepers, pin, k);
    }
    keepers
}

// A keeper per SCC holds its own V8 values plus its children's keepers, so a wrapper keeps
// alive exactly what its boa object reaches.
#[inline(never)]
fn cc_build_keepers(g: &GrayGraph) -> (SccOwnValues, WeakMap) {
    let (keeper, values) = cc_keeper_lists(g);
    let keepers = cc_keeper_bind(g, &keeper);
    (values, keepers)
}

struct CcWeakenState {
    comp_of: std::collections::HashMap<usize, usize>,
    comps: Vec<Vec<u64>>,
    done: std::collections::HashSet<u64>,
}

#[inline(never)]
fn cc_weaken_replace(h: u64, v: &JsValue) -> bool {
    let Some(w) = make_weak(v) else {
        return false;
    };
    flush_boa_to_v8_leases();
    let replaced = V8.with(|t| t.borrow_mut().replace(h, w)).is_some();
    if replaced {
        __ks_v8_mirror_del(h as u32);
    }
    true
}

#[inline(never)]
fn cc_weaken_comp(
    comp_of: &mut std::collections::HashMap<usize, usize>,
    comps: &mut Vec<Vec<u64>>,
    group: usize,
    h: u64,
) {
    let c = *comp_of.entry(group).or_insert_with(|| {
        comps.push(Vec::new());
        comps.len() - 1
    });
    comps[c].push(h);
}

#[inline(never)]
fn cc_weaken_one(g: &GrayGraph, s: usize, h: u64, v: &JsValue, st: &mut CcWeakenState) {
    if !st.done.insert(h) {
        return;
    }
    if !cc_weaken_replace(h, v) {
        return;
    }
    cc_weaken_comp(&mut st.comp_of, &mut st.comps, g.group[s], h);
}

#[inline(never)]
fn cc_weaken_take(
    st: &mut CcWeakenState,
) -> (std::collections::HashMap<usize, usize>, Vec<Vec<u64>>) {
    let comp_of = std::mem::take(&mut st.comp_of);
    let comps = std::mem::take(&mut st.comps);
    (comp_of, comps)
}

#[inline(never)]
fn cc_weaken_values(
    g: &GrayGraph,
    values: SccOwnValues,
) -> (std::collections::HashMap<usize, usize>, Vec<Vec<u64>>) {
    // A handle shared by several SCCs is weakened once; condense put its owners in one group.
    let mut st = Box::new(CcWeakenState {
        comp_of: std::collections::HashMap::new(),
        comps: Vec::new(),
        done: std::collections::HashSet::new(),
    });
    for (s, own) in values.into_iter().enumerate() {
        for (h, v) in own {
            cc_weaken_one(g, s, h, &v, &mut st);
        }
    }
    cc_weaken_take(&mut st)
}

#[inline(never)]
fn cc_install_epoch(
    g: &GrayGraph,
    keepers: WeakMap,
    comp_of: std::collections::HashMap<usize, usize>,
    comps: Vec<Vec<u64>>,
) {
    CC.with(|st| {
        let mut st = st.borrow_mut();
        for (c, hs) in comps.iter().enumerate() {
            st.weakened += hs.len() as u64;
            for &h in hs {
                st.weak.insert(h, Some(c));
            }
        }
        for &(pin, s) in &g.pins {
            if let Some(&c) = comp_of.get(&g.group[s]) {
                st.pin_comp.insert(pin, c);
            }
        }
        st.comps = comps;
        st.keepers = Some(keepers);
    });
    cc_sync_active();
}

/// One collector epoch: retire the previous epoch's weak pins, then weaken the gray graph's V8
/// pins behind their keepers. With `idle_skip`, an epoch whose inputs are unchanged is skipped.
/// Returns the epoch's wall time in ms (0 when nothing ran).
#[inline(never)]
pub(crate) fn cycle_collect(idle_skip: bool) -> f64 {
    if !weak_available()
        || (PIN_WRAPPER.with(|m| m.borrow().is_empty()) && !CC_ACTIVE.with(Cell::get))
    {
        return 0.0;
    }
    if cc_should_skip(idle_skip) {
        return 0.0;
    }
    __ks_host_clear_val();
    let started = js_sys::Date::now();
    drain_v8_releases();
    // The census reads only the boa heap and which pins have wrappers, never
    // the V8 slab, so it can run before the last epoch's state is retired.
    let g = gray_graph();
    let gray_sig = gray_graph_sig(&g);
    // The last epoch's keepers still stand if the graph is unchanged, nothing revoked them and no
    // watched wrapper came or went.
    if cc_carry_epoch(gray_sig) {
        return cc_finish_epoch(started, gray_sig, g.pins.len());
    }
    cc_run_epoch(&g, started, gray_sig)
}

#[inline(never)]
fn cc_run_epoch(g: &GrayGraph, started: f64, gray_sig: u64) -> f64 {
    cc_retire_previous_epoch();
    let (values, keepers) = cc_build_keepers(g);
    let (comp_of, comps) = cc_weaken_values(g, values);
    cc_install_epoch(g, keepers, comp_of, comps);
    cc_finish_epoch(started, gray_sig, g.pins.len())
}

#[inline(never)]
fn cc_finish_epoch(started: f64, gray_sig: u64, gray_pins: usize) -> f64 {
    CC.with(|st| {
        let mut st = st.borrow_mut();
        st.runs += 1;
        st.last_gray_pins = gray_pins;
        if st.gray_sig == Some(gray_sig) {
            st.idle_streak = (st.idle_streak + 1).min(CC_MAX_IDLE_SHIFT);
            st.backoff_ticks = (1 << st.idle_streak) - 1;
        } else {
            st.gray_sig = Some(gray_sig);
            st.idle_streak = 0;
            st.backoff_ticks = 0;
        }
        st.epoch_revoked = st.revoked;
        st.epoch_wrapper_gen = st.wrapper_gen;
        st.last_ms = js_sys::Date::now() - started;
    });
    let sig = cc_idle_sig();
    CC.with(|s| {
        let mut s = s.borrow_mut();
        s.idle_sig = Some(sig);
        s.last_ms
    })
}

pub(crate) fn cycle_stats() -> String {
    CC.with(|s| {
        let s = s.borrow();
        let live = s.weak.values().filter(|c| c.is_some()).count();
        format!(
            "{{\"ccRuns\":{},\"ccGrayPins\":{},\"ccWeakV8\":{},\"ccDeadV8\":{},\"ccWeakened\":{},\"ccRevoked\":{},\"ccDeadReads\":{},\"ccLastMs\":{},\"ccSkipped\":{},\"ccCarried\":{}}}",
            s.runs,
            s.last_gray_pins,
            live,
            s.weak.len() - live,
            s.weakened,
            s.revoked,
            s.dead_reads,
            s.last_ms,
            s.skipped,
            s.carried
        )
    })
}
impl boa_engine::JsData for KsV8Release {}
impl Drop for KsV8Release {
    fn drop(&mut self) {
        let handle = self.handle.get();
        if handle & LAZY_TA_HANDLE_BIT != 0 {
            let lazy_id = (handle & !LAZY_TA_HANDLE_BIT) as u32;
            if let Some(weak) = super::index_lease::lazy_ta_remove(lazy_id) {
                LAZY_TA_WEAK_RELEASE_QUEUE.with(|q| q.borrow_mut().push(weak));
                V8_RELEASE_PENDING.with(|p| p.set(true));
            }
            return;
        }
        if handle & LAZY_V8_HANDLE_BIT != 0 {
            lazy_v8_remove((handle & !LAZY_V8_HANDLE_BIT) as u32);
            return;
        }
        V8_RELEASE_QUEUE.with(|q| {
            let mut q = q.borrow_mut();
            q.push(handle);
            if let Some(t) = self.this_handle {
                q.push(t);
            }
        });
        V8_RELEASE_PENDING.with(|p| p.set(true));
    }
}

pub(crate) fn drain_v8_release_queue() {
    __ks_host_clear_val();
    drain_v8_releases();
}

pub(crate) fn is_our_wrapper(v: &JsValue) -> bool {
    our_v8_lookup(v).is_some()
}

// V8 natives take only real buffer sources, never our proxies: hand them a
// copy of the bytes a boa ArrayBuffer, TypedArray or DataView views.
pub(crate) fn boa_buffer_bytes(v: &JsValue) -> Option<js_sys::Uint8Array> {
    let obj = get_boa(our_v8_lookup(v)?)?;
    with_context(|ctx| {
        use boa_engine::object::builtins::{JsArrayBuffer, JsDataView, JsTypedArray};
        let (buffer, offset, len) = if let Ok(ta) = JsTypedArray::from_object(obj.clone()) {
            (
                ta.buffer(ctx).ok()?,
                ta.byte_offset(ctx).ok()?,
                ta.byte_length(ctx).ok()?,
            )
        } else if let Ok(dv) = JsDataView::from_object(obj.clone()) {
            let offset = usize::try_from(dv.byte_offset(ctx).ok()?).ok()?;
            let len = usize::try_from(dv.byte_length(ctx).ok()?).ok()?;
            (dv.buffer(ctx).ok()?, offset, len)
        } else {
            let data = JsArrayBuffer::from_object(obj).ok()?;
            let bytes = data.data()?;
            return Some(js_sys::Uint8Array::from(&bytes[..]));
        };
        let data = JsArrayBuffer::from_object(buffer.as_object()?.clone()).ok()?;
        let bytes = data.data()?;
        bytes
            .get(offset..offset.checked_add(len)?)
            .map(js_sys::Uint8Array::from)
    })?
}

#[inline(never)]
fn drain_fn_pin_refs(pending: &mut Vec<u64>) {
    FN_PIN_REFS.with(|r| {
        let mut refs = r.borrow_mut();
        pending.retain_mut(|&mut h| {
            let Some(n) = refs.get_mut(&h) else {
                return true;
            };
            *n -= 1;
            if *n > 0 {
                return false;
            }
            refs.remove(&h);
            PROXY_FN_PIN_COUNT.with(|c| c.set(c.get().saturating_sub(1)));
            true
        });
    });
}

#[inline(never)]
fn drain_release_pins(pending: &[u64]) {
    if !pending.is_empty() {
        flush_boa_to_v8_leases();
    }
    V8.with(|t| {
        let mut t = t.borrow_mut();
        for &h in pending {
            // Brand verdicts are keyed by pin handle; a released pin's
            // slot will be reused, so the stale verdict must go too.
            crate::js::dom_fastpath::evict_handle(h);
            if t.release(h).is_some() {
                __ks_v8_mirror_del(h as u32);
                prop_lease_clear_negative_slot(h as u32);
            }
        }
    });
}

#[inline(never)]
fn drain_pin_weak_boa(pending: &[u64]) {
    PIN_WEAK_BOA.with(|pins| {
        let mut pins = pins.borrow_mut();
        WEAK_BOA.with(|slab| {
            let mut slab = slab.borrow_mut();
            for &h in pending {
                if let Some(w) = pins.remove(&h) {
                    slab.release(w);
                }
            }
        });
    });
}

#[inline(never)]
fn drain_cc_weak(pending: &[u64]) {
    CC.with(|s| {
        let mut s = s.borrow_mut();
        for &h in pending {
            s.weak.remove(&h);
        }
    });
    cc_sync_active();
}

#[inline(always)]
fn maybe_drain_v8_releases() {
    if V8_RELEASE_PENDING.with(Cell::get) {
        drain_v8_releases();
    }
}

// Out of line: the common empty-queue check is two loads, and inlining the drains put their
// slab borrow and unwind paths in every bridge frame.
#[inline(never)]
fn drain_lazy_ta_weak_releases() {
    let weaks = LAZY_TA_WEAK_RELEASE_QUEUE.with(|q| std::mem::take(&mut *q.borrow_mut()));
    if weaks.is_empty() {
        return;
    }
    WEAK_BOA.with(|slab| {
        let mut slab = slab.borrow_mut();
        for w in weaks {
            let _ = slab.release(w);
        }
    });
}

#[cold]
#[inline(never)]
fn drain_v8_releases() {
    if !V8_RELEASE_PENDING.with(Cell::get) {
        return;
    }
    V8_RELEASE_PENDING.with(|p| p.set(false));
    drain_lazy_ta_weak_releases();
    let mut pending = V8_RELEASE_QUEUE.with(|q| std::mem::take(&mut *q.borrow_mut()));
    if pending.is_empty() {
        return;
    }
    // Each thread_local is borrowed once for the whole batch: per-handle borrows were 2.7% of
    // a bridged call. Nothing below runs page JS or re-enters another of these cells.
    // A function pin is shared by every (fn, receiver) proxy, and a receiver's pin by its
    // method proxies: either goes only when the last holder is collected.
    drain_fn_pin_refs(&mut pending);
    if pending.is_empty() {
        return;
    }
    drain_release_pins(&pending);
    drain_pin_weak_boa(&pending);
    drain_cc_weak(&pending);
}

// Live boa holders per shared V8 pin: functions, and the receivers method proxies keep
// (see drain_v8_releases); a pin with no entry is held by one proxy alone. Keys are
// internal handles, so FxHash keeps SipHash-1-3 off the per-call path.
thread_local! {
    static FN_PIN_REFS: RefCell<rustc_hash::FxHashMap<u64, u32>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
    static PROXY_FN_PIN_COUNT: Cell<u32> = const { Cell::new(0) };
}

// Weak boa-object handles for the identity caches: an entry must find
// its proxy while boa code still can, yet never keep it alive itself.
thread_local! {
    static WEAK_BOA: RefCell<PinSlab<boa_engine::object::WeakJsObject>> =
        const { RefCell::new(PinSlab::new()) };
}

// The WEAK_BOA slot of each cached V8 object proxy, keyed by its V8 pin.
// The proxy's death releases the slot with the pin; a slot that only
// weak_boa_get recycled stayed forever once V8 dropped the cache key,
// together with its boa_gc ephemeron, one per proxy ever minted.
thread_local! {
    static PIN_WEAK_BOA: RefCell<rustc_hash::FxHashMap<u64, u64>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
}

pub(crate) fn weak_boa_live() -> usize {
    WEAK_BOA.with(|t| t.borrow().live())
}

fn weak_boa_insert(o: &JsObject) -> u64 {
    let weak = o.downgrade();
    WEAK_BOA.with(|t| t.borrow_mut().insert(weak))
}

fn weak_boa_get(h: u64) -> Option<JsObject> {
    let up = WEAK_BOA.with(|t| t.borrow().with_upgraded(h, |w| w.upgrade()))?;
    if up.is_none() {
        WEAK_BOA.with(|t| {
            t.borrow_mut().release(h);
        });
    }
    up
}

pub(crate) fn weak_boa_cached_value(h: u64, ctx: &mut Context) -> Option<BoaValue> {
    let o = weak_boa_get(h)?;
    if CC_ACTIVE.with(Cell::get) {
        if let Some(n) = bridged_v8_handle(&o, ctx) {
            cc_touch_v8(n);
        }
    }
    Some(o.into())
}

// Slot-only check for a bridged proxy handle, never touching `&mut Context` so callers
// may invoke it inside `BoaValue::with_object` without cloning the `JsObject`.
#[inline]
fn bridged_v8_handle_slots(o: &JsObject) -> Option<u64> {
    let proxy = o.downcast_ref::<boa_engine::builtins::proxy::Proxy>()?;
    let (target, handler) = proxy.target_and_handler_ref()?;
    if !handler.is::<HostProxyTraps>() {
        return None;
    }
    read_v8_handle_slots(target)
}

#[inline]
fn lazy_v8_id_slots(target: &JsObject) -> Option<u32> {
    let release = target.downcast_ref::<KsV8Release>()?;
    let handle = release.handle.get();
    if handle & LAZY_V8_HANDLE_BIT == 0 {
        return None;
    }
    Some((handle & !LAZY_V8_HANDLE_BIT) as u32)
}

#[inline]
fn lazy_ta_id_slots(target: &JsObject) -> Option<u32> {
    let release = target.downcast_ref::<KsV8Release>()?;
    let handle = release.handle.get();
    if handle & LAZY_TA_HANDLE_BIT == 0 {
        return None;
    }
    Some((handle & !LAZY_TA_HANDLE_BIT) as u32)
}

#[inline]
fn bridged_lazy_ta_id(obj: &JsObject) -> Option<u32> {
    let proxy = obj.downcast_ref::<boa_engine::builtins::proxy::Proxy>()?;
    let (target, handler) = proxy.target_and_handler_ref()?;
    if !handler.is::<HostProxyTraps>() {
        return None;
    }
    lazy_ta_id_slots(target)
}

#[inline]
fn read_v8_handle_raw_slots(target: &JsObject) -> Option<u64> {
    target.downcast_ref::<KsV8Release>().map(|r| r.handle.get())
}

#[inline]
fn bridged_lazy_v8_id(obj: &JsObject) -> Option<u32> {
    let proxy = obj.downcast_ref::<boa_engine::builtins::proxy::Proxy>()?;
    let (target, handler) = proxy.target_and_handler_ref()?;
    if !handler.is::<HostProxyTraps>() {
        return None;
    }
    lazy_v8_id_slots(target)
}

/// The V8 pin behind `o` only if `o` ITSELF is our proxy: it reads proxy slots, never
/// [[Get]], so a boa class inheriting a bridged one cannot cross as its parent.
#[inline(never)]
pub(crate) fn bridged_v8_handle(o: &JsObject, ctx: &mut Context) -> Option<u64> {
    // Borrowed, not `target_and_handler`: both are cloned Gc handles, and this runs on
    // every object crossing and every method call trap.
    let proxy = o.downcast_ref::<boa_engine::builtins::proxy::Proxy>()?;
    let (target, handler) = proxy.target_and_handler_ref()?;
    if !handler.is::<HostProxyTraps>() {
        return None;
    }
    if let Some(handle) = read_v8_handle_slots(target) {
        return Some(handle);
    }
    if let Some(lazy_id) = lazy_v8_id_slots(target) {
        let target = target.clone();
        drop(proxy);
        return materialize_lazy_v8_target(&target, lazy_id, ctx);
    }
    if let Some(lazy_id) = lazy_ta_id_slots(target) {
        let target = target.clone();
        drop(proxy);
        return materialize_lazy_ta_target(&target, lazy_id, ctx);
    }
    // The cold `__ks_h` [[Get]] can run page code, so it takes its own target handle
    // before the proxy borrow drops.
    let target = target.clone();
    drop(proxy);
    read_v8_handle_slow(&target, ctx)
}

fn pin(v: JsValue) -> u64 {
    let h = V8.with(|t| {
        let mut t = t.borrow_mut();
        let h = t.insert(v);
        if let Some(vref) = t.get_ref(h) {
            let is_proto = __ks_v8_mirror_set(h as u32, vref);
            (h, is_proto)
        } else {
            (h, false)
        }
    });
    if h.1 {
        mark_proto_slot(h.0 as u32);
    }
    h.0
}

#[inline]
pub(super) fn fast_v8_slot(handle: u64) -> Option<u32> {
    if HAS_WEAK_V8.with(Cell::get) && cc_weak_state(handle).is_some() {
        return None;
    }
    V8.with(|t| t.borrow().contains(handle))
        .then_some(handle as u32)
}

// Current-epoch leases prove the slot was not released or reused: releases flush and bump
// the epoch. The weak-CC gate still declines while a weakened pin may be collected.
#[inline]
fn lease_slot(handle: u64) -> Option<u32> {
    if HAS_WEAK_V8.with(Cell::get) && cc_weak_state(handle).is_some() {
        return None;
    }
    Some(handle as u32)
}

pub(crate) fn pin_v8_value(v: JsValue) -> u64 {
    pin(v)
}

pub(crate) fn get_v8(handle: u64) -> JsValue {
    if HAS_WEAK_V8.with(Cell::get) && cc_weak_state(handle).is_some() {
        cc_touch_v8(handle);
        if cc_weak_state(handle).is_some() {
            CC.with(|s| s.borrow_mut().dead_reads += 1);
            return JsValue::UNDEFINED;
        }
    }
    V8.with(|t| t.borrow().get(handle))
        .unwrap_or(JsValue::UNDEFINED)
}

pub(crate) fn replace_v8_value(handle: u64, value: JsValue) -> bool {
    flush_boa_to_v8_leases();
    let updated = V8.with(|t| {
        let mut t = t.borrow_mut();
        let updated = t.replace(handle, value).is_some();
        if updated {
            if let Some(vref) = t.get_ref(handle) {
                __ks_v8_mirror_set(handle as u32, vref);
            }
        }
        updated
    });
    if updated {
        prop_lease_clear_negative_slot(handle as u32);
        clear_v8_pure_ctor_slot(handle as u32);
    }
    updated
}

pub(crate) fn release_v8_value(handle: u64) {
    flush_boa_to_v8_leases();
    let released = V8.with(|t| t.borrow_mut().release(handle)).is_some();
    if released {
        __ks_v8_mirror_del(handle as u32);
        prop_lease_clear_negative_slot(handle as u32);
        clear_v8_pure_ctor_slot(handle as u32);
    }
}

thread_local! {
    static BOA: RefCell<PinSlab<JsObject>> = const { RefCell::new(PinSlab::new()) };
}

fn pin_boa(o: JsObject) -> u64 {
    BOA.with(|t| t.borrow_mut().insert(o))
}

// Weak-only handles for a plan's captured env object: a strong pin would hold it for
// the connection, and a later V8 bridge invalidates the weak handle via the lease epoch.
// Bit 52 stays disjoint from PinSlab handles (bits 0..51) and exact in JS f64 (<= 2^53-1).
const PLAN_ENV_HANDLE_BIT: u64 = 1u64 << 52;
const PLAN_ENV_IDX_MASK: u64 = 0xffff;
const PLAN_ENV_WEAKS_CAP: usize = 256;

thread_local! {
    static PLAN_ENV_WEAKS: RefCell<Vec<(u32, Option<boa_engine::object::WeakJsObject>)>> =
        const { RefCell::new(Vec::new()) };
    static HAS_PLAN_ENV_WEAKS: Cell<bool> = const { Cell::new(false) };
}

#[inline]
fn encode_plan_env_handle(idx: usize, gen: u32) -> u64 {
    PLAN_ENV_HANDLE_BIT | (u64::from(gen) << 16) | (idx as u64)
}

#[inline(never)]
fn resolve_or_weak_env_handle(o: &JsObject, ctx: &mut Context) -> Option<u64> {
    if let Some((_, pin)) = boa_v8_slot_pin(o, ctx) {
        if pin != 0 {
            return Some(pin);
        }
    }
    PLAN_ENV_WEAKS.with(|cell| {
        let mut slots = cell.borrow_mut();
        let mut free = None;
        for (idx, (gen, slot)) in slots.iter_mut().enumerate() {
            match slot.as_ref().and_then(|w| w.upgrade()) {
                Some(u) if JsObject::equals(&u, o) => {
                    return Some(encode_plan_env_handle(idx, *gen));
                }
                Some(_) => {}
                None => {
                    *slot = None;
                    if free.is_none() {
                        free = Some(idx);
                    }
                }
            }
        }
        let (idx, gen) = match free {
            Some(idx) => {
                let next_gen = slots[idx].0.wrapping_add(1);
                let next_gen = if next_gen == 0 { 1 } else { next_gen };
                slots[idx] = (next_gen, Some(o.downgrade()));
                (idx, next_gen)
            }
            None => {
                if slots.len() >= PLAN_ENV_WEAKS_CAP {
                    return None;
                }
                slots.push((1, Some(o.downgrade())));
                (slots.len() - 1, 1)
            }
        };
        HAS_PLAN_ENV_WEAKS.with(|c| c.set(true));
        Some(encode_plan_env_handle(idx, gen))
    })
}

fn get_plan_env_weak(handle: u64) -> Option<JsObject> {
    let idx = (handle & PLAN_ENV_IDX_MASK) as usize;
    let gen = ((handle & !PLAN_ENV_HANDLE_BIT) >> 16) as u32;
    PLAN_ENV_WEAKS.with(|cell| {
        let mut slots = cell.borrow_mut();
        let (slot_gen, slot) = slots.get_mut(idx)?;
        if *slot_gen != gen {
            return None;
        }
        let upgraded = slot.as_ref().and_then(|w| w.upgrade());
        if upgraded.is_none() {
            *slot = None;
        }
        upgraded
    })
}

fn invalidate_plan_env_weak(o: &JsObject) {
    if !HAS_PLAN_ENV_WEAKS.with(Cell::get) {
        return;
    }
    let (matched, any_live) = PLAN_ENV_WEAKS.with(|cell| {
        let mut slots = cell.borrow_mut();
        let mut matched = false;
        let mut any_live = false;
        for (_, slot) in slots.iter_mut() {
            match slot.as_ref().and_then(|w| w.upgrade()) {
                Some(u) if JsObject::equals(&u, o) => {
                    *slot = None;
                    matched = true;
                }
                Some(_) => any_live = true,
                None => *slot = None,
            }
        }
        (matched, any_live)
    });
    if !any_live {
        HAS_PLAN_ENV_WEAKS.with(|c| c.set(false));
    }
    if matched {
        bump_plan_epoch();
        bump_lease_epoch();
    }
}

#[inline]
fn get_boa(handle: u64) -> Option<JsObject> {
    if handle & PLAN_ENV_HANDLE_BIT != 0 {
        return get_plan_env_weak(handle);
    }
    if HAS_WEAK_BOA.with(Cell::get) {
        cc_touch_pin(handle);
    }
    BOA.with(|t| t.borrow().get(handle))
}

#[inline]
fn with_boa_ref<R>(handle: u64, f: impl FnOnce(&JsObject) -> R) -> Option<R> {
    if HAS_WEAK_BOA.with(Cell::get) {
        cc_touch_pin(handle);
    }
    BOA.with(|t| t.borrow().get_ref(handle).map(f))
}

// Phase A/B identity interning. A boa->V8 proxy/trampoline answers this
// magic key with its boa pin handle (bridged_v8_handle is the other way).
const BOA_UNWRAP_KEY: &str = "__ks_boa_handle_unwrap_7f2a__";

thread_local! {
    static OUR_V8: RefCell<Option<WeakMap>> = const { RefCell::new(None) };
    static CHAIN_UNSAFE: RefCell<Option<js_sys::WeakSet>> = const { RefCell::new(None) };
    static BRIDGE_MAPS_READY: Cell<bool> = const { Cell::new(false) };
}

// The glue preamble owns the maps; share its instances so the JS traps and Rust
// read and write the same WeakMaps.
#[inline(never)]
fn init_bridge_maps() {
    let maps: Array = __ks_bridge_maps().unchecked_into();
    let target: WeakMap = maps.get(0).unchecked_into();
    let our: WeakMap = maps.get(1).unchecked_into();
    let boa_cache: WeakMap = maps.get(2).unchecked_into();
    let fn_handles: WeakMap = maps.get(3).unchecked_into();
    let chain: js_sys::WeakSet = __ks_bridge_chain_unsafe().unchecked_into();
    TARGET_HANDLES.with(|c| *c.borrow_mut() = Some(target));
    OUR_V8.with(|c| *c.borrow_mut() = Some(our));
    V8_BOA_CACHE.with(|c| *c.borrow_mut() = Some(boa_cache));
    V8_FN_HANDLES.with(|c| *c.borrow_mut() = Some(fn_handles));
    CHAIN_UNSAFE.with(|c| *c.borrow_mut() = Some(chain));
    BRIDGE_MAPS_READY.with(|r| r.set(true));
}

#[inline]
fn ensure_bridge_maps() {
    if !BRIDGE_MAPS_READY.with(Cell::get) {
        init_bridge_maps();
    }
}

#[inline]
fn chain_unsafe_mark(v: &Object) {
    CHAIN_UNSAFE.with(|c| {
        let b = c.borrow();
        if let Some(set) = b.as_ref() {
            let _ = set.add(v);
        }
    });
}

fn our_v8_register(v: &JsValue, handle: u64) {
    if !v.is_object() && !v.is_function() {
        return;
    }
    ensure_bridge_maps();
    let obj = v.unchecked_ref::<Object>();
    OUR_V8.with(|c| {
        let b = c.borrow();
        if let Some(m) = b.as_ref() {
            weakmap_set_u64(m, obj, handle);
        }
    });
    chain_unsafe_mark(obj);
}

fn our_v8_lookup_obj(v: &JsValue) -> Option<u64> {
    ensure_bridge_maps();
    OUR_V8.with(|c| {
        let b = c.borrow();
        let m = b.as_ref()?;
        // The map holds numbers only, so -1 from the helper answers both questions:
        // one read instead of has() then get().
        weakmap_get_u64(m, v.unchecked_ref::<Object>())
    })
}

#[inline(never)]
fn our_v8_lookup(v: &JsValue) -> Option<u64> {
    if !v.is_object() && !v.is_function() {
        return None;
    }
    our_v8_lookup_obj(v)
}

#[inline(never)]
fn v8_builtin_prototype(name: &str) -> Option<JsValue> {
    let global = js_sys::global();
    let ctor = Reflect::get(&global, &JsValue::from_str(name)).ok()?;
    let proto = Reflect::get(&ctor, &JsValue::from_str("prototype")).ok()?;
    if proto.is_object() {
        Some(proto)
    } else {
        None
    }
}

#[inline(never)]
fn boa_builtin_ctor_name(o: &JsObject, ctx: &Context) -> Option<&'static str> {
    let proto = o.prototype()?;
    let c = ctx.intrinsics().constructors();
    if JsObject::equals(&proto, &c.map().prototype()) {
        Some("Map")
    } else if JsObject::equals(&proto, &c.set().prototype()) {
        Some("Set")
    } else if JsObject::equals(&proto, &c.date().prototype()) {
        Some("Date")
    } else if JsObject::equals(&proto, &c.regexp().prototype()) {
        Some("RegExp")
    } else if JsObject::equals(&proto, &c.weak_map().prototype()) {
        Some("WeakMap")
    } else if JsObject::equals(&proto, &c.weak_set().prototype()) {
        Some("WeakSet")
    } else {
        None
    }
}

const INTRINSIC_CTOR_NAMES: [&str; 24] = [
    "Object",
    "Array",
    "Function",
    "String",
    "Number",
    "Boolean",
    "Date",
    "RegExp",
    "Map",
    "Set",
    "WeakMap",
    "WeakSet",
    "WeakRef",
    "Promise",
    "Symbol",
    "BigInt",
    "ArrayBuffer",
    "DataView",
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
    "URIError",
];

#[inline(never)]
fn boa_intrinsic_ctor_name_g1(o: &JsObject, ctx: &Context) -> Option<&'static str> {
    let c = ctx.intrinsics().constructors();
    if JsObject::equals(o, &c.object().constructor()) {
        return Some("Object");
    }
    if JsObject::equals(o, &c.array().constructor()) {
        return Some("Array");
    }
    if JsObject::equals(o, &c.function().constructor()) {
        return Some("Function");
    }
    if JsObject::equals(o, &c.string().constructor()) {
        return Some("String");
    }
    None
}

#[inline(never)]
fn boa_intrinsic_ctor_name_g2(o: &JsObject, ctx: &Context) -> Option<&'static str> {
    let c = ctx.intrinsics().constructors();
    if JsObject::equals(o, &c.number().constructor()) {
        return Some("Number");
    }
    if JsObject::equals(o, &c.boolean().constructor()) {
        return Some("Boolean");
    }
    if JsObject::equals(o, &c.date().constructor()) {
        return Some("Date");
    }
    if JsObject::equals(o, &c.regexp().constructor()) {
        return Some("RegExp");
    }
    None
}

#[inline(never)]
fn boa_intrinsic_ctor_name_g3(o: &JsObject, ctx: &Context) -> Option<&'static str> {
    let c = ctx.intrinsics().constructors();
    if JsObject::equals(o, &c.map().constructor()) {
        return Some("Map");
    }
    if JsObject::equals(o, &c.set().constructor()) {
        return Some("Set");
    }
    if JsObject::equals(o, &c.weak_map().constructor()) {
        return Some("WeakMap");
    }
    if JsObject::equals(o, &c.weak_set().constructor()) {
        return Some("WeakSet");
    }
    None
}

#[inline(never)]
fn boa_intrinsic_ctor_name_g4(o: &JsObject, ctx: &Context) -> Option<&'static str> {
    let c = ctx.intrinsics().constructors();
    if JsObject::equals(o, &c.weak_ref().constructor()) {
        return Some("WeakRef");
    }
    if JsObject::equals(o, &c.promise().constructor()) {
        return Some("Promise");
    }
    if JsObject::equals(o, &c.symbol().constructor()) {
        return Some("Symbol");
    }
    if JsObject::equals(o, &c.bigint().constructor()) {
        return Some("BigInt");
    }
    None
}

#[inline(never)]
fn boa_intrinsic_ctor_name_g5(o: &JsObject, ctx: &Context) -> Option<&'static str> {
    let c = ctx.intrinsics().constructors();
    if JsObject::equals(o, &c.array_buffer().constructor()) {
        return Some("ArrayBuffer");
    }
    if JsObject::equals(o, &c.data_view().constructor()) {
        return Some("DataView");
    }
    if JsObject::equals(o, &c.error().constructor()) {
        return Some("Error");
    }
    if JsObject::equals(o, &c.type_error().constructor()) {
        return Some("TypeError");
    }
    None
}

#[inline(never)]
fn boa_intrinsic_ctor_name_g6(o: &JsObject, ctx: &Context) -> Option<&'static str> {
    let c = ctx.intrinsics().constructors();
    if JsObject::equals(o, &c.range_error().constructor()) {
        return Some("RangeError");
    }
    if JsObject::equals(o, &c.syntax_error().constructor()) {
        return Some("SyntaxError");
    }
    if JsObject::equals(o, &c.reference_error().constructor()) {
        return Some("ReferenceError");
    }
    if JsObject::equals(o, &c.uri_error().constructor()) {
        return Some("URIError");
    }
    None
}

#[inline(never)]
fn boa_intrinsic_ctor_name(o: &JsObject, ctx: &Context) -> Option<&'static str> {
    if let Some(n) = boa_intrinsic_ctor_name_g1(o, ctx) {
        return Some(n);
    }
    if let Some(n) = boa_intrinsic_ctor_name_g2(o, ctx) {
        return Some(n);
    }
    if let Some(n) = boa_intrinsic_ctor_name_g3(o, ctx) {
        return Some(n);
    }
    if let Some(n) = boa_intrinsic_ctor_name_g4(o, ctx) {
        return Some(n);
    }
    if let Some(n) = boa_intrinsic_ctor_name_g5(o, ctx) {
        return Some(n);
    }
    boa_intrinsic_ctor_name_g6(o, ctx)
}

// Snapshot constructors mapped to Boa; read other globals, including DOMException, live.
fn v8_intrinsic(name: &str) -> Option<JsValue> {
    if let Some(i) = INTRINSIC_CTOR_NAMES.iter().position(|n| *n == name) {
        return v8_intrinsics().ctors[i].clone();
    }
    let v = Reflect::get(&js_sys::global(), &JsValue::from_str(name)).ok()?;
    v.is_function().then_some(v)
}

fn v8_intrinsic_ctor_name_fn(v: &JsValue) -> Option<&'static str> {
    let i = weakmap_get_u64(&v8_intrinsics().by_fn, v.unchecked_ref::<Object>())?;
    INTRINSIC_CTOR_NAMES.get(i as usize).copied()
}

fn v8_intrinsic_ctor_name(v: &JsValue) -> Option<&'static str> {
    // Every name is a constructor, so only a function can match.
    if !v.is_function() {
        return None;
    }
    v8_intrinsic_ctor_name_fn(v)
}

// Page-supplied keys must not hash into a predictable bucket order, but foldhash's
// 128-bit folded multiply is software `__ashlti3` on wasm32. A seeded FxHasher is one
// multiply per word, and the seed keeps the order per isolate; a `usize` seed is one
// 32-bit multiply there, where `write_u64` splits into two.
#[derive(Clone, Copy)]
struct SeededFxBuildHasher {
    seed: usize,
}

impl std::hash::BuildHasher for SeededFxBuildHasher {
    type Hasher = rustc_hash::FxHasher;

    // One multiply per map construction, and it was 2.0% out of line.
    #[inline(always)]
    fn build_hasher(&self) -> Self::Hasher {
        let mut h = rustc_hash::FxHasher::default();
        std::hash::Hasher::write_usize(&mut h, self.seed);
        h
    }
}

// One seed per isolate. getrandom reaches crypto.getRandomValues on wasm32, where std's
// RandomState is pointer-derived, so RandomState only seeds when entropy is unavailable.
fn page_hash_seed() -> usize {
    let mut bytes = [0u8; std::mem::size_of::<usize>()];
    if getrandom::getrandom(&mut bytes).is_ok() {
        return usize::from_ne_bytes(bytes);
    }
    let random_state = std::collections::hash_map::RandomState::new();
    std::hash::BuildHasher::hash_one(&random_state, 0u64) as usize
}

thread_local! {
    static PAGE_HASH_SEED: usize = page_hash_seed();
}

fn page_hash_map<K, V>() -> std::collections::HashMap<K, V, SeededFxBuildHasher> {
    std::collections::HashMap::with_hasher(SeededFxBuildHasher {
        seed: PAGE_HASH_SEED.with(|s| *s),
    })
}

// The three short-string caches share one shape: borrowed key -> cached V8 string.
type V8StringCache<K> = RefCell<std::collections::HashMap<K, JsValue, SeededFxBuildHasher>>;

// Page values churn faster than property keys, so the ASCII value cache is half the key cache.
const V8_ASCII_STRS_CAP: usize = 2048;
const V8_STRS_CAP: usize = 4096;
const V8_KEYS_CAP: usize = 4096;

thread_local! {
    // V8 strings for short ASCII property keys. Re-encoding a key on every access was ~23% of
    // a bridged method call (TextDecoder on the JS side). Only `v8_key` inserts, so a page's
    // generated values cannot evict the keys every trap reads.
    static V8_KEYS: V8StringCache<String> = RefCell::new(page_hash_map());
}

// Short ASCII strings crossing as values (element types, attribute values): repeated ones
// ("div", "data-id") repeat per render and cache by their bytes, and the cap bounds a page
// that mints unique ones.
thread_local! {
    static V8_ASCII_STRS: V8StringCache<String> = RefCell::new(page_hash_map());
}

// Short boa strings with no ASCII `&str` form (wider, or Latin-1 non-ASCII) crossing as
// values (element types, class names, keys in ownKeys) repeat per render; each crossing
// was a TextDecoder call in the glue.
thread_local! {
    static V8_STRS: V8StringCache<JsString> = RefCell::new(page_hash_map());
}

// One lookup/clear/insert flow for the three caches. A hit answers from the borrowed key,
// so a cached string never allocates; only a miss builds the key the map stores.
fn cached_v8_string<K, Q, F>(
    cache: &'static std::thread::LocalKey<V8StringCache<K>>,
    key: &Q,
    cap: usize,
    mint: F,
) -> JsValue
where
    K: std::borrow::Borrow<Q> + std::hash::Hash + Eq,
    Q: std::hash::Hash + Eq + ?Sized,
    F: FnOnce() -> (K, JsValue),
{
    if let Some(v) = cache.with(|m| m.borrow().get(key).cloned()) {
        return v;
    }
    let (owned, v) = mint();
    cache.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() >= cap {
            m.clear();
        }
        m.insert(owned, v.clone());
    });
    v
}

// A Latin-1 string that is pure ASCII is already UTF-8, so it reaches V8 straight
// from the boa buffer; wider strings must retain their original code units.
fn ascii_latin1(s: &JsString) -> Option<&str> {
    match s.as_str().variant() {
        JsStrVariant::Latin1(bytes) if bytes.is_ascii() => {
            // SAFETY: every byte checked < 0x80 (ASCII is valid UTF-8).
            Some(unsafe { str::from_utf8_unchecked(bytes) })
        }
        _ => None,
    }
}

#[cold]
#[inline(never)]
fn non_ascii_str_to_v8(s: &JsString) -> JsValue {
    if s.len() > 64 {
        return boa_units_to_v8(s);
    }
    cached_v8_string(&V8_STRS, s, V8_STRS_CAP, || (s.clone(), boa_units_to_v8(s)))
}

#[cfg_attr(hotpath_wasm, hotpath::measure)]
#[inline(never)]
pub(crate) fn boa_str_to_v8(s: &JsString) -> JsValue {
    let Some(text) = ascii_latin1(s) else {
        return non_ascii_str_to_v8(s);
    };
    if s.len() > 64 {
        if text.len() <= BRIDGE_ASCII_MAX {
            return ascii_bytes_to_v8(text.as_bytes());
        }
        return JsValue::from_str(text);
    }
    // A short ASCII string reaching this path is a value, so it caches by its bytes in
    // V8_ASCII_STRS. The key path (`boa_key_str_to_v8`) owns V8_KEYS, which keeps a page's
    // generated values (`"val-" + i`) from clearing the hot property keys.
    cached_v8_string(&V8_ASCII_STRS, text, V8_ASCII_STRS_CAP, || {
        (text.to_owned(), JsValue::from_str(text))
    })
}

// Canonical decimal u32 index (`"0"` or `[1-9][0-9]*` <= u32::MAX) maps to a raw JS number
// key so Reflect.get/set/has skip string decoding and never thrash V8_KEYS.
fn parse_canonical_u32_index(s: &JsString) -> Option<u32> {
    let bytes = match s.as_str().variant() {
        JsStrVariant::Latin1(b) => b,
        JsStrVariant::Utf16(_) => return None,
    };
    if bytes.is_empty() || bytes.len() > 10 {
        return None;
    }
    if bytes.len() == 1 {
        let d = bytes[0].wrapping_sub(b'0');
        return (d <= 9).then_some(u32::from(d));
    }
    if !matches!(bytes[0], b'1'..=b'9') {
        return None;
    }
    let mut n: u64 = u64::from(bytes[0] - b'0');
    for &b in &bytes[1..] {
        let d = b.wrapping_sub(b'0');
        if d > 9 {
            return None;
        }
        n = n * 10 + u64::from(d);
    }
    u32::try_from(n).ok()
}

// A property key, so it owns V8_KEYS: the value path (`boa_str_to_v8`) never inserts there,
// which keeps a page's generated values from evicting the keys every trap reads.
fn boa_key_str_to_v8(s: &JsString) -> JsValue {
    if let Some(idx) = parse_canonical_u32_index(s) {
        return JsValue::from_f64(f64::from(idx));
    }
    match ascii_latin1(s) {
        Some(text) => v8_key(text),
        None => boa_str_to_v8(s),
    }
}

// Bounded key-id cache shared with the glue's `__ksBoaKeys` array: ids 1..=2048 once per key.
const BOA_KEY_IDS_CAP: u32 = 2048;
const BOA_KEY_IDS_MAX_LEN: usize = 64;
const ENUM_KEY_EMPTY_FLAG: u32 = 0x1_0000;

thread_local! {
    static BOA_KEY_IDS: RefCell<rustc_hash::FxHashMap<JsString, u32>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
    static BOA_KEY_BY_ID: RefCell<Vec<JsString>> = const { RefCell::new(Vec::new()) };
    static BOA_KEY_NEXT: Cell<u32> = const { Cell::new(1) };
    static BOA_KEY_CACHE: RefCell<[Option<(JsString, u32)>; 32]> =
        RefCell::new(std::array::from_fn(|_| None));
    // `(length_id, byte_length_id)`; each 0 until that key is interned.
    static SPECIAL_LEN_KEY_IDS: Cell<(u32, u32)> = const { Cell::new((0, 0)) };
    static SPECIAL_PROTOTYPE_KEY_ID: Cell<u32> = const { Cell::new(0) };
}

#[inline]
fn special_len_key_ids() -> (u32, u32) {
    SPECIAL_LEN_KEY_IDS.with(Cell::get)
}

// Bounded string-id cache shared with the glue: 1..=512 Rust-owned, 513..=1024 V8-owned.
const STR_ID_CAP: u32 = 512;
const STR_ID_TOTAL_CAP: u32 = 1024;
const STR_ID_MAX_LEN: usize = 512;
const STR_INTERN_AUTO_MAX_LEN: usize = 512;
const BOA_STR_ID_CACHE_SLOTS: usize = 64;
const BOA_STR_ID_MRU_SLOTS: usize = 2;

thread_local! {
    static BOA_STR_TO_ID: RefCell<rustc_hash::FxHashMap<JsString, u32>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
    static STR_ID_TO_BOA: RefCell<Vec<Option<JsString>>> = const { RefCell::new(Vec::new()) };
    static STR_ID_NEXT: Cell<u32> = const { Cell::new(1) };
    static STR_SEEN_HASHES: RefCell<StrSeenHashes> = const { RefCell::new(StrSeenHashes::new()) };
    static BOA_STR_ID_CACHE: RefCell<[Option<(JsString, u32)>; BOA_STR_ID_CACHE_SLOTS]> =
        const { RefCell::new([const { None }; BOA_STR_ID_CACHE_SLOTS]) };
    static BOA_STR_ID_MRU: RefCell<[Option<(JsString, u32)>; BOA_STR_ID_MRU_SLOTS]> =
        const { RefCell::new([const { None }; BOA_STR_ID_MRU_SLOTS]) };
    static BOA_STR_ID_MRU_NEXT: Cell<usize> = const { Cell::new(0) };
}

// Cheapest content-independent slot key: length plus first/middle/last unit.
fn boa_str_id_slot(s: &JsString) -> usize {
    let len = s.len();
    let mut hash = len.wrapping_mul(31);
    match s.as_str().variant() {
        JsStrVariant::Latin1(bytes) => {
            if let Some(&b) = bytes.first() {
                hash = hash.wrapping_add(usize::from(b));
            }
            if let Some(&b) = bytes.get(len >> 1) {
                hash ^= usize::from(b) << 8;
            }
            if let Some(&b) = bytes.last() {
                hash ^= usize::from(b) << 16;
            }
        }
        JsStrVariant::Utf16(units) => {
            if let Some(&u) = units.first() {
                hash = hash.wrapping_add(usize::from(u));
            }
            if let Some(&u) = units.get(len >> 1) {
                hash ^= usize::from(u) << 8;
            }
            if let Some(&u) = units.last() {
                hash ^= usize::from(u) << 16;
            }
        }
    }
    hash & (BOA_STR_ID_CACHE_SLOTS - 1)
}

fn cache_boa_str_id(s: &JsString, id: u32) {
    if s.len() > STR_ID_MAX_LEN {
        return;
    }
    let slot = boa_str_id_slot(s);
    BOA_STR_ID_CACHE.with(|cache| cache.borrow_mut()[slot] = Some((s.clone(), id)));
    let mru = BOA_STR_ID_MRU_NEXT.with(Cell::get) & (BOA_STR_ID_MRU_SLOTS - 1);
    BOA_STR_ID_MRU.with(|cache| cache.borrow_mut()[mru] = Some((s.clone(), id)));
    BOA_STR_ID_MRU_NEXT.with(|next| next.set((mru + 1) & (BOA_STR_ID_MRU_SLOTS - 1)));
}

fn boa_key_cache_index(key: &JsString) -> usize {
    let mut hash = key.len().wrapping_mul(31);
    match key.as_str().variant() {
        JsStrVariant::Latin1(bytes) => {
            if let Some(&first) = bytes.first() {
                hash = hash.wrapping_add(usize::from(first));
            }
            if let Some(&last) = bytes.last() {
                hash ^= usize::from(last) << 8;
            }
        }
        JsStrVariant::Utf16(units) => {
            if let Some(&first) = units.first() {
                hash = hash.wrapping_add(usize::from(first));
            }
            if let Some(&last) = units.last() {
                hash ^= usize::from(last) << 8;
            }
        }
    }
    hash & 31
}

#[inline(never)]
fn resolve_boa_key_id(key: &JsString) -> Option<u32> {
    if key.len() > BOA_KEY_IDS_MAX_LEN {
        return None;
    }
    let slot = boa_key_cache_index(key);
    if let Some(id) = BOA_KEY_CACHE.with(|cache| {
        let cache = cache.borrow();
        match &cache[slot] {
            Some((cached, id)) if cached == key => Some(*id),
            _ => None,
        }
    }) {
        return Some(id);
    }
    if let Some(id) = BOA_KEY_IDS.with(|m| m.borrow().get(key).copied()) {
        BOA_KEY_CACHE.with(|cache| cache.borrow_mut()[slot] = Some((key.clone(), id)));
        return Some(id);
    }
    let id = BOA_KEY_NEXT.with(|c| {
        let next = c.get();
        if next <= BOA_KEY_IDS_CAP {
            c.set(next + 1);
            next
        } else {
            0
        }
    });
    if id == 0 {
        return None;
    }
    let v8key = boa_key_str_to_v8(key);
    __ks_v8_key_set(id, &v8key);
    BOA_KEY_IDS.with(|m| m.borrow_mut().insert(key.clone(), id));
    BOA_KEY_BY_ID.with(|v| {
        let mut v = v.borrow_mut();
        let idx = id as usize;
        if v.len() <= idx {
            v.resize(idx + 1, JsString::default());
        }
        v[idx] = key.clone();
    });
    BOA_KEY_CACHE.with(|cache| cache.borrow_mut()[slot] = Some((key.clone(), id)));
    if key.len() == 6 && key == &js_string!("length") {
        SPECIAL_LEN_KEY_IDS.with(|c| {
            let (_, byte_length_id) = c.get();
            c.set((id, byte_length_id));
        });
    } else if key.len() == 9 && key == &js_string!("prototype") {
        SPECIAL_PROTOTYPE_KEY_ID.with(|c| c.set(id));
    } else if key.len() == 10 && key == &js_string!("byteLength") {
        SPECIAL_LEN_KEY_IDS.with(|c| {
            let (length_id, _) = c.get();
            c.set((length_id, id));
        });
    }
    Some(id)
}

// Pure lookup for a key already interned by an earlier interpreter iteration.
fn lookup_boa_key_id(key: &JsString) -> Option<u32> {
    if key.len() > BOA_KEY_IDS_MAX_LEN {
        return None;
    }
    let slot = boa_key_cache_index(key);
    if let Some(id) = BOA_KEY_CACHE.with(|cache| {
        let cache = cache.borrow();
        match &cache[slot] {
            Some((cached, id)) if cached == key => Some(*id),
            _ => None,
        }
    }) {
        return Some(id);
    }
    BOA_KEY_IDS.with(|m| m.borrow().get(key).copied())
}

fn boa_key_string_by_id(id: u32) -> Option<JsString> {
    BOA_KEY_BY_ID.with(|v| v.borrow().get(id as usize).cloned())
}

// Snapshot keys arrive through BRIDGE_STR_BUF word 512 and get their id on first sight.
pub(crate) fn bridge_intern_enum_key(len_flag: u32) -> u32 {
    let key = if len_flag == ENUM_KEY_EMPTY_FLAG {
        JsString::default()
    } else {
        if len_flag & !0xffff != 0 {
            return 0;
        }
        let len = (len_flag & 0x7fff) as usize;
        let utf16 = len_flag & 0x8000 != 0;
        if utf16 {
            if len > 1024 {
                return 0;
            }
            utf16_buf_at_to_boa(len, 512)
        } else {
            if len > 2048 {
                return 0;
            }
            ascii_buf_to_boa(len, 512)
        }
    };
    resolve_boa_key_id(&key).unwrap_or(0)
}

#[inline]
fn boa_string_intern_id(s: &JsString) -> Option<u32> {
    if s.len() > STR_ID_MAX_LEN {
        return None;
    }
    if let Some(id) = BOA_STR_ID_MRU.with(|cache| {
        cache.borrow().iter().find_map(|entry| match entry {
            Some((cached, id)) if cached == s => Some(*id),
            _ => None,
        })
    }) {
        return Some(id);
    }
    let slot = boa_str_id_slot(s);
    if let Some(id) = BOA_STR_ID_CACHE.with(|cache| {
        let cache = cache.borrow();
        match &cache[slot] {
            Some((cached, id)) if cached == s => Some(*id),
            _ => None,
        }
    }) {
        return Some(id);
    }
    let id = BOA_STR_TO_ID.with(|m| m.borrow().get(s).copied())?;
    cache_boa_str_id(s, id);
    Some(id)
}

#[inline]
fn str_intern_has_room() -> bool {
    STR_ID_NEXT.with(Cell::get) <= STR_ID_CAP
}

fn str_seen_twice_rust(s: &JsString) -> bool {
    let hash = match s.as_str().variant() {
        JsStrVariant::Latin1(bytes) => str_hash_bytes(s.len(), bytes),
        JsStrVariant::Utf16(units) => str_hash_units(s.len(), units),
    };
    STR_SEEN_HASHES.with(|table| table.borrow_mut().seen_twice(hash))
}

fn alloc_rust_str_id(s: &JsString) -> Option<u32> {
    if s.is_empty() || s.len() > STR_INTERN_AUTO_MAX_LEN {
        return None;
    }
    if boa_string_intern_id(s).is_some() {
        return None;
    }
    let id = STR_ID_NEXT.with(|c| {
        let next = c.get();
        if next <= STR_ID_CAP {
            c.set(next + 1);
            next
        } else {
            0
        }
    });
    if id == 0 {
        return None;
    }
    BOA_STR_TO_ID.with(|m| m.borrow_mut().insert(s.clone(), id));
    cache_boa_str_id(s, id);
    STR_ID_TO_BOA.with(|v| {
        let mut v = v.borrow_mut();
        let idx = id as usize;
        if v.len() <= idx {
            v.resize(idx + 1, None);
        }
        v[idx] = Some(s.clone());
    });
    Some(id)
}

fn register_v8_interned_string(id: u32, s: &JsString) {
    if id <= STR_ID_CAP || id > STR_ID_TOTAL_CAP {
        return;
    }
    let inserted = STR_ID_TO_BOA.with(|v| {
        let mut v = v.borrow_mut();
        let idx = id as usize;
        if v.len() <= idx {
            v.resize(idx + 1, None);
        }
        if v[idx].is_some() {
            return false;
        }
        v[idx] = Some(s.clone());
        true
    });
    if !inserted {
        return;
    }
    let stored = BOA_STR_TO_ID.with(|m| *m.borrow_mut().entry(s.clone()).or_insert(id));
    cache_boa_str_id(s, stored);
}

fn intern_boa_string(s: &JsString, v8: &js_sys::JsString) -> Option<u32> {
    if s.len() > STR_ID_MAX_LEN {
        return None;
    }
    if let Some(id) = boa_string_intern_id(s) {
        return Some(id);
    }
    let id = STR_ID_NEXT.with(|c| {
        let next = c.get();
        if next <= STR_ID_CAP {
            c.set(next + 1);
            next
        } else {
            0
        }
    });
    if id == 0 {
        return None;
    }
    __ks_v8_str_set(id, v8);
    BOA_STR_TO_ID.with(|m| m.borrow_mut().insert(s.clone(), id));
    cache_boa_str_id(s, id);
    STR_ID_TO_BOA.with(|v| {
        let mut v = v.borrow_mut();
        let idx = id as usize;
        if v.len() <= idx {
            v.resize(idx + 1, None);
        }
        v[idx] = Some(s.clone());
    });
    Some(id)
}

#[inline]
fn cached_boa_string(id: u32) -> Option<JsString> {
    STR_ID_TO_BOA.with(|v| v.borrow().get(id as usize).and_then(Option::clone))
}

// Borrow a short ASCII JsString as `&str` without allocating on the heap.
fn short_ascii_key<'a>(s: &'a JsString, buf: &'a mut [u8; 24]) -> Option<&'a str> {
    let len = s.len();
    if len > buf.len() {
        return None;
    }
    match s.as_str().variant() {
        JsStrVariant::Latin1(bytes) => {
            if bytes.is_ascii() {
                // SAFETY: every byte checked < 0x80 (ASCII is valid UTF-8).
                Some(unsafe { str::from_utf8_unchecked(bytes) })
            } else {
                None
            }
        }
        JsStrVariant::Utf16(units) => {
            for (dst, &u) in buf[..len].iter_mut().zip(units.iter()) {
                if u >= 128 {
                    return None;
                }
                *dst = u as u8;
            }
            // SAFETY: every unit copied was checked < 0x80 (ASCII is valid UTF-8).
            Some(unsafe { str::from_utf8_unchecked(&buf[..len]) })
        }
    }
}

// Keys are a page's own property names, so the set is small; the cap only bounds a page that
// generates keys (`obj["k" + i]`), and long strings skip the cache.
fn v8_key(key: &str) -> JsValue {
    if key.len() > 64 {
        return JsValue::from_str(key);
    }
    cached_v8_string(&V8_KEYS, key, V8_KEYS_CAP, || {
        (key.to_owned(), JsValue::from_str(key))
    })
}

struct V8Intrinsics {
    // Indexed like INTRINSIC_CTOR_NAMES.
    ctors: Vec<Option<JsValue>>,
    // Constructor identity -> index in INTRINSIC_CTOR_NAMES. globals.ts swaps
    // globalThis.Function for a wrapper, so this also holds the realm's real Function, which
    // page code reaches through the wrapper (`fn.constructor`). A WeakMap so `wmGet` reads the
    // index unboxed; `ctors` and the realm keep every key alive.
    by_fn: WeakMap,
    // Intrinsic prototype identity -> index in INTRINSIC_CTOR_NAMES. Read once, before page
    // code can install getters, so mapping a prototype is one unboxed read: no V8 excursion
    // (which re-arms the DOM fast path) and no page getter on the property path.
    by_proto: WeakMap,
    // V8 Array.prototype iterable method identity -> index in ARRAY_ITER_METHOD_NAMES.
    by_array_iter_fn: js_sys::Map,
    function_proto: Option<JsValue>,
    native_has_instance: Option<JsValue>,
}

fn v8_has_instance_data(proto: &JsValue) -> Option<JsValue> {
    let sym = Symbol::has_instance();
    let desc =
        Reflect::get_own_property_descriptor(proto.unchecked_ref::<Object>(), sym.as_ref()).ok()?;
    if !desc.is_object() || Reflect::has(&desc, &JsValue::from_str("get")).unwrap_or(false) {
        return None;
    }
    Reflect::get(&desc, &JsValue::from_str("value")).ok()
}

fn is_v8_has_instance_symbol(key: &JsValue) -> bool {
    if !key.is_symbol() {
        return false;
    }
    let sym = Symbol::has_instance();
    Object::is(key, sym.as_ref())
}

fn v8_has_instance_is_standard(value: &JsValue) -> bool {
    let intrinsics = v8_intrinsics();
    let Some(native) = intrinsics.native_has_instance.as_ref() else {
        return false;
    };
    if !Object::is(value, native) {
        return false;
    }
    let Some(proto) = intrinsics.function_proto.as_ref() else {
        return false;
    };
    v8_has_instance_data(proto).is_some_and(|current| Object::is(&current, native))
}

thread_local! {
    // Read once per isolate: every function crossing used to do 24 global reads
    // through the window proxy, ~45% of a bridged `document.getElementById`.
    static V8_INTRINSICS: RefCell<Option<Rc<V8Intrinsics>>> = const { RefCell::new(None) };
}

// Own data-property read. An accessor has no own `value`, so this never runs page code, which
// the intrinsic snapshot cannot allow: a page getter would run before the realm is captured.
fn own_data_value(o: &JsValue, key: &str) -> Option<JsValue> {
    let desc: Object =
        Reflect::get_own_property_descriptor(o.unchecked_ref::<Object>(), &JsValue::from_str(key))
            .ok()?
            .dyn_into()
            .ok()?;
    let value = Reflect::get(&desc, &JsValue::from_str("value")).ok()?;
    (!value.is_undefined()).then_some(value)
}

// The first bridge use fixes the realm's intrinsics, so a global a page swaps
// in later (a Promise polyfill) crosses as its own function, as in a browser.
fn v8_intrinsics() -> Rc<V8Intrinsics> {
    if let Some(snapshot) = V8_INTRINSICS.with(|c| c.borrow().clone()) {
        return snapshot;
    }
    let global = js_sys::global();
    let by_fn = WeakMap::new();
    let ctors: Vec<Option<JsValue>> = INTRINSIC_CTOR_NAMES
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let v = Reflect::get(&global, &JsValue::from_str(name)).ok()?;
            if !v.is_function() {
                return None;
            }
            if !by_fn.has(v.unchecked_ref::<Object>()) {
                weakmap_set_u64(&by_fn, v.unchecked_ref::<Object>(), i as u64);
            }
            Some(v)
        })
        .collect();
    let by_proto = WeakMap::new();
    for (i, ctor) in ctors.iter().enumerate() {
        let Some(proto) = ctor.as_ref().and_then(|c| own_data_value(c, "prototype")) else {
            continue;
        };
        // A page can hand a swapped-in constructor a primitive `prototype`, which WeakMap
        // rejects as a key; a primitive never matches a real prototype anyway.
        if !proto.is_object() && !proto.is_function() {
            continue;
        }
        if !by_proto.has(proto.unchecked_ref::<Object>()) {
            weakmap_set_u64(&by_proto, proto.unchecked_ref::<Object>(), i as u64);
        }
    }
    __ks_bridge_set_intrinsic_protos(&by_proto);
    // globals.ts sets the wrapper's `prototype` to the realm's real Function.prototype, whose
    // `constructor` is the real Function. Register it too: page code writing through
    // `document.createElement.constructor.prototype` must reach boa's Function, not V8's.
    let function_index = INTRINSIC_CTOR_NAMES.iter().position(|n| *n == "Function");
    let function_proto = function_index
        .and_then(|i| ctors[i].as_ref())
        .and_then(|c| own_data_value(c, "prototype"));
    let native_has_instance = function_proto.as_ref().and_then(v8_has_instance_data);
    if let Some(i) = function_index {
        let real = ctors[i]
            .as_ref()
            .and_then(|wrapper| own_data_value(wrapper, "prototype"))
            .and_then(|proto| own_data_value(&proto, "constructor"))
            .filter(|v| v.is_function());
        if let Some(real) = real.filter(|v| !by_fn.has(v.unchecked_ref::<Object>())) {
            weakmap_set_u64(&by_fn, real.unchecked_ref::<Object>(), i as u64);
        }
    }
    let by_array_iter_fn = js_sys::Map::new();
    if let Some(i) = INTRINSIC_CTOR_NAMES.iter().position(|n| *n == "Array") {
        if let Some(array_proto) = ctors[i]
            .as_ref()
            .and_then(|c| own_data_value(c, "prototype"))
        {
            for (j, name) in ARRAY_ITER_METHOD_NAMES.iter().enumerate() {
                let func = own_data_value(&array_proto, name).filter(|v| v.is_function());
                if let Some(func) = func.filter(|v| !by_array_iter_fn.has(v)) {
                    by_array_iter_fn.set(&func, &JsValue::from(j as u32));
                }
            }
        }
    }
    let snapshot = Rc::new(V8Intrinsics {
        ctors,
        by_fn,
        by_proto,
        by_array_iter_fn,
        function_proto,
        native_has_instance,
    });
    V8_INTRINSICS.with(|c| c.borrow_mut().get_or_insert(snapshot).clone())
}

// Captures pristine V8 realm intrinsics before page scripts run without booting Boa.
pub(crate) fn snapshot_v8_intrinsics() {
    let _ = v8_intrinsics();
}

fn boa_array_iter_method_for(v: &JsValue, ctx: &mut Context) -> Option<JsObject> {
    let index = v8_intrinsics().by_array_iter_fn.get(v).as_f64()? as usize;
    boa_array_iter_method(index, ctx)
}

#[inline(never)]
fn boa_intrinsic_ctor_g1(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "Object" => c.object().constructor(),
        "Array" => c.array().constructor(),
        "Function" => c.function().constructor(),
        "String" => c.string().constructor(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_ctor_g2(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "Number" => c.number().constructor(),
        "Boolean" => c.boolean().constructor(),
        "Date" => c.date().constructor(),
        "RegExp" => c.regexp().constructor(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_ctor_g3(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "Map" => c.map().constructor(),
        "Set" => c.set().constructor(),
        "WeakMap" => c.weak_map().constructor(),
        "WeakSet" => c.weak_set().constructor(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_ctor_g4(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "WeakRef" => c.weak_ref().constructor(),
        "Promise" => c.promise().constructor(),
        "Symbol" => c.symbol().constructor(),
        "BigInt" => c.bigint().constructor(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_ctor_g5(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "ArrayBuffer" => c.array_buffer().constructor(),
        "DataView" => c.data_view().constructor(),
        "Error" => c.error().constructor(),
        "TypeError" => c.type_error().constructor(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_ctor_g6(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "RangeError" => c.range_error().constructor(),
        "SyntaxError" => c.syntax_error().constructor(),
        "ReferenceError" => c.reference_error().constructor(),
        "URIError" => c.uri_error().constructor(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_ctor(name: &str, ctx: &Context) -> Option<JsObject> {
    if let Some(o) = boa_intrinsic_ctor_g1(name, ctx) {
        return Some(o);
    }
    if let Some(o) = boa_intrinsic_ctor_g2(name, ctx) {
        return Some(o);
    }
    if let Some(o) = boa_intrinsic_ctor_g3(name, ctx) {
        return Some(o);
    }
    if let Some(o) = boa_intrinsic_ctor_g4(name, ctx) {
        return Some(o);
    }
    if let Some(o) = boa_intrinsic_ctor_g5(name, ctx) {
        return Some(o);
    }
    boa_intrinsic_ctor_g6(name, ctx)
}

#[inline(never)]
fn boa_intrinsic_prototype_g1(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "Object" => c.object().prototype(),
        "Array" => c.array().prototype(),
        "Function" => c.function().prototype(),
        "String" => c.string().prototype(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_prototype_g2(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "Number" => c.number().prototype(),
        "Boolean" => c.boolean().prototype(),
        "Date" => c.date().prototype(),
        "RegExp" => c.regexp().prototype(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_prototype_g3(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "Map" => c.map().prototype(),
        "Set" => c.set().prototype(),
        "WeakMap" => c.weak_map().prototype(),
        "WeakSet" => c.weak_set().prototype(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_prototype_g4(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "WeakRef" => c.weak_ref().prototype(),
        "Promise" => c.promise().prototype(),
        "Symbol" => c.symbol().prototype(),
        "BigInt" => c.bigint().prototype(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_prototype_g5(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "ArrayBuffer" => c.array_buffer().prototype(),
        "DataView" => c.data_view().prototype(),
        "Error" => c.error().prototype(),
        "TypeError" => c.type_error().prototype(),
        _ => return None,
    })
}

#[inline(never)]
fn boa_intrinsic_prototype_g6(name: &str, ctx: &Context) -> Option<JsObject> {
    let c = ctx.intrinsics().constructors();
    Some(match name {
        "RangeError" => c.range_error().prototype(),
        "SyntaxError" => c.syntax_error().prototype(),
        "ReferenceError" => c.reference_error().prototype(),
        "URIError" => c.uri_error().prototype(),
        _ => return None,
    })
}

// boa's own intrinsic prototype. Read off the intrinsic constructor instead of its `prototype`
// property so a page patch of that property cannot change the mapping.
#[inline(never)]
fn boa_intrinsic_prototype(name: &str, ctx: &Context) -> Option<JsObject> {
    if let Some(o) = boa_intrinsic_prototype_g1(name, ctx) {
        return Some(o);
    }
    if let Some(o) = boa_intrinsic_prototype_g2(name, ctx) {
        return Some(o);
    }
    if let Some(o) = boa_intrinsic_prototype_g3(name, ctx) {
        return Some(o);
    }
    if let Some(o) = boa_intrinsic_prototype_g4(name, ctx) {
        return Some(o);
    }
    if let Some(o) = boa_intrinsic_prototype_g5(name, ctx) {
        return Some(o);
    }
    boa_intrinsic_prototype_g6(name, ctx)
}

thread_local! {
    static V8_BOA_CACHE: RefCell<Option<WeakMap>> = const { RefCell::new(None) };
}

thread_local! {
    static V8_FN_HANDLES: RefCell<Option<WeakMap>> = const { RefCell::new(None) };
    static METHOD_PROXY_CACHE: RefCell<rustc_hash::FxHashMap<(u64, Option<u64>), boa_engine::object::WeakJsObject>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
    static MPC_SWEEP_AT: Cell<usize> = const { Cell::new(4096) };
}

// The hit path of `pin_v8_fn`, split out so a repeat method read can skip the three identity
// lookups: a function in V8_FN_HANDLES is never one of our proxies or an intrinsic, because
// both paths pin only after those checks miss. A hit also revalidates the pin, which the
// collector releases once its last proxy dies.
fn lookup_pinned_v8_fn(v: &JsValue) -> Option<u64> {
    ensure_bridge_maps();
    let cached = V8_FN_HANDLES.with(|c| {
        let b = c.borrow();
        let m = b.as_ref()?;
        // The map holds numbers only, so -1 from the helper answers both questions:
        // one read instead of has() then get().
        weakmap_get_u64(m, v.unchecked_ref::<Object>())
    })?;
    validate_pinned_v8_fn(cached)
}

// One weak-state read answers both questions: a pin the collector never weakened needs
// only the slab check, and a weakened one is made strong again before it.
fn validate_pinned_v8_fn(cached: u64) -> Option<u64> {
    match cc_weak_state(cached) {
        None => V8.with(|t| t.borrow().contains(cached)).then_some(cached),
        Some(None) => None,
        Some(Some(c)) => {
            cc_revoke(c);
            (cc_weak_state(cached).is_none() && V8.with(|t| t.borrow().contains(cached)))
                .then_some(cached)
        }
    }
}

fn pin_v8_fn(v: &JsValue) -> u64 {
    if let Some(h) = lookup_pinned_v8_fn(v) {
        return h;
    }
    let h = pin(v.clone());
    ensure_bridge_maps();
    V8_FN_HANDLES.with(|c| {
        let mut b = c.borrow_mut();
        let m = b.get_or_insert_with(WeakMap::new);
        weakmap_set_u64(m, v.unchecked_ref::<Object>(), h);
    });
    h
}

fn v8_fn_to_boa_proxy(v: &JsValue, this: Option<(u64, &JsObject)>, ctx: &mut Context) -> JsObject {
    v8_fn_to_boa_proxy_with_handle(pin_v8_fn(v), this, ctx)
}

// Cache one proxy per live (function, receiver) pair. Weak values let Boa
// collect unused proxies; thresholded sweeps remove dead map entries.
#[inline(never)]
fn v8_fn_to_boa_proxy_with_handle(
    fn_handle: u64,
    this: Option<(u64, &JsObject)>,
    ctx: &mut Context,
) -> JsObject {
    let this_handle = this.map(|(h, _)| h);
    let key = (fn_handle, this_handle);
    if let Some(p) = METHOD_PROXY_CACHE.with(|c| c.borrow().get(&key).and_then(|w| w.upgrade())) {
        return p;
    }
    // A function is never an array target.
    let proxy = make_v8_proxy(fn_handle, false, this, true, ctx);
    METHOD_PROXY_CACHE.with(|c| {
        let mut m = c.borrow_mut();
        if m.len() >= MPC_SWEEP_AT.with(|s| s.get()) {
            m.retain(|_, w| w.upgrade().is_some());
            MPC_SWEEP_AT.with(|s| s.set((m.len() * 2).max(4096)));
        }
        m.insert(key, proxy.downgrade());
    });
    proxy
}

thread_local! {
    static BOA_V8: RefCell<PinSlab<JsValue>> = const { RefCell::new(PinSlab::new()) };
    static BOA_V8_PIN: RefCell<rustc_hash::FxHashMap<u64, u64>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
}

// Address-keyed cache validated by the GC sweep epoch; holds no GC handles.
// Slot insert and release bump the cache generation, so hits skip the slab probe.
const BOA_V8_SLOT_CACHE_LEN: usize = 4;

#[derive(Clone, Copy)]
struct BoaV8SlotCacheEntry {
    obj_addr: usize,
    epoch: u32,
    gen: u32,
    slot: u64,
    pin: u64,
}

impl BoaV8SlotCacheEntry {
    const EMPTY: Self = Self {
        obj_addr: 0,
        epoch: 0,
        gen: 0,
        slot: 0,
        pin: 0,
    };
}

thread_local! {
    static BOA_V8_SLOT_CACHE: RefCell<[BoaV8SlotCacheEntry; BOA_V8_SLOT_CACHE_LEN]> =
        const { RefCell::new([BoaV8SlotCacheEntry::EMPTY; BOA_V8_SLOT_CACHE_LEN]) };
    static BOA_V8_SLOT_CACHE_NEXT: Cell<usize> = const { Cell::new(0) };
    static BOA_V8_SLOT_CACHE_GEN: Cell<u32> = const { Cell::new(1) };
}

fn invalidate_boa_v8_slot_cache() {
    BOA_V8_SLOT_CACHE_GEN.with(|g| g.set(g.get().wrapping_add(1).max(1)));
}

fn boa_pin_for_v8_slot(slot: u64) -> Option<u64> {
    BOA_V8_PIN.with(|m| m.borrow().get(&slot).copied())
}

fn boa_v8_slot_pin(o: &JsObject, ctx: &mut Context) -> Option<(u64, u64)> {
    if o.is::<BoaProxy>() {
        let slot = boa_v8_slot_only(o, ctx)?;
        return Some((slot, boa_pin_for_v8_slot(slot).unwrap_or(0)));
    }
    let obj_addr = o.as_ref() as *const _ as usize;
    let epoch = boa_engine::gc::sweep_epoch();
    let gen = BOA_V8_SLOT_CACHE_GEN.with(Cell::get);
    let candidate = BOA_V8_SLOT_CACHE.with(|cell| {
        cell.borrow()
            .iter()
            .find(|e| e.obj_addr == obj_addr && e.epoch == epoch && e.gen == gen)
            .copied()
    });
    if let Some(entry) = candidate {
        return Some((entry.slot, entry.pin));
    }
    let slot = boa_v8_slot_only(o, ctx)?;
    let pin = boa_pin_for_v8_slot(slot).unwrap_or(0);
    BOA_V8_SLOT_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        let idx = BOA_V8_SLOT_CACHE_NEXT.with(|n| {
            let i = n.get() & (BOA_V8_SLOT_CACHE_LEN - 1);
            n.set(i.wrapping_add(1));
            i
        });
        cache[idx] = BoaV8SlotCacheEntry {
            obj_addr,
            epoch,
            gen,
            slot,
            pin,
        };
    });
    Some((slot, pin))
}

thread_local! {
    static STAMP_KEY: PropertyKey = PropertyKey::Symbol(
        JsSymbol::new(Some(js_string!("ks_v8_intern"))).expect("stamp symbol"),
    );
}

// The one stamp key, cloned per use: the symbol handle is a refcount bump, the string is not
// re-interned and the `RefCell` the old cache needed is gone.
fn stamp_pk() -> PropertyKey {
    STAMP_KEY.with(|k| k.clone())
}

fn boa_v8_push(v: JsValue) -> u64 {
    BOA_V8.with(|t| t.borrow_mut().insert(v))
}

fn boa_v8_get(handle: u64) -> Option<JsValue> {
    let s = BOA_V8.with(|t| t.borrow().get(handle))?;
    if s.is_undefined() {
        let v = __ks_v8_boa_slot_deref(handle as f64);
        return (!v.is_undefined()).then_some(v);
    }
    if !weak_available() {
        return Some(s);
    }
    let v = weak_deref(&s);
    if v.is_undefined() {
        None
    } else {
        Some(v)
    }
}

fn boa_v8_slot_only(o: &JsObject, ctx: &mut Context) -> Option<u64> {
    let own = STAMP_KEY
        .with(|k| own_data_with(o, k, |v| v.as_number()))
        .flatten();
    let slot = if let Some(slot) = own {
        slot as u64
    } else {
        if !o.is::<BoaProxy>() || !o.has_own_property(stamp_pk(), ctx).unwrap_or(false) {
            return None;
        }
        o.get(stamp_pk(), ctx).ok()?.as_number()? as u64
    };
    BOA_V8.with(|t| t.borrow().contains(slot)).then_some(slot)
}

#[inline(never)]
fn boa_v8_lookup_slot(o: &JsObject, ctx: &mut Context) -> Option<(u64, JsValue)> {
    // The common hit is one raw own-data read; `has_own_property` then `get` built the same
    // descriptor twice. Page code cannot forge the unique symbol, so the raw read is exact.
    if let Some(slot) = STAMP_KEY
        .with(|k| own_data_with(o, k, |v| v.as_number()))
        .flatten()
    {
        let slot = slot as u64;
        return boa_v8_get(slot).map(|v| (slot, v));
    }
    // Only a Proxy hides the stamp behind its traps, and a page-made wrapper around a bridged
    // object still unwraps to that object's V8 value.
    if !o.is::<BoaProxy>() || !o.has_own_property(stamp_pk(), ctx).unwrap_or(false) {
        return None;
    }
    let idx = o.get(stamp_pk(), ctx).ok()?.as_number()? as u64;
    boa_v8_get(idx).map(|v| (idx, v))
}

#[inline(never)]
fn boa_v8_lookup(o: &JsObject, ctx: &mut Context) -> Option<JsValue> {
    boa_v8_lookup_slot(o, ctx).map(|(_, v)| v)
}

fn boa_v8_store(o: &JsObject, v: &JsValue, _ctx: &mut Context) -> u64 {
    let stored = make_weak(v).unwrap_or_else(|| v.clone());
    let idx = boa_v8_push(stored);
    boa_v8_stamp(o, idx);
    // Module-private reverse lookup so a V8->Boa return can hand V8 its live
    // proxy from the slot without a second wasm crossing.
    __ks_v8_boa_slot_set(idx as f64, v);
    idx
}

fn boa_v8_stamp(o: &JsObject, idx: u64) {
    let desc = PropertyDescriptor::builder()
        .value(idx as f64)
        .writable(false)
        .enumerable(false)
        .configurable(true)
        .build();
    o.insert_property(stamp_pk(), desc);
    invalidate_boa_v8_slot_cache();
}

fn v8_boa_cache_get_obj(v: &JsValue) -> Option<u64> {
    ensure_bridge_maps();
    V8_BOA_CACHE.with(|c| {
        let b = c.borrow();
        let m = b.as_ref()?;
        // The map holds numbers only, so -1 from the helper answers both questions:
        // one read instead of has() then get().
        weakmap_get_u64(m, v.unchecked_ref::<Object>())
    })
}

fn v8_boa_cache_get(v: &JsValue) -> Option<u64> {
    if !v.is_object() {
        return None;
    }
    v8_boa_cache_get_obj(v)
}

fn v8_boa_cache_set(v: &JsValue, handle: u64) {
    if !v.is_object() {
        return;
    }
    ensure_bridge_maps();
    V8_BOA_CACHE.with(|c| {
        let mut b = c.borrow_mut();
        let m = b.get_or_insert_with(WeakMap::new);
        weakmap_set_u64(m, v.unchecked_ref::<Object>(), handle);
    });
}

fn boa_unwrap_handle(v: &JsValue) -> Option<u64> {
    our_v8_lookup(v)
}

thread_local! {
    static BOA_SYMBOL_FOR: RefCell<Option<JsFunction>> = const { RefCell::new(None) };
    static BOA_SYMBOL_KEYFOR: RefCell<Option<JsFunction>> = const { RefCell::new(None) };

    static WK_PAIRS: RefCell<Vec<(JsSymbol, Symbol)>> = const { RefCell::new(Vec::new()) };

    static UNIQUE_SYMS: RefCell<Vec<(u64, JsSymbol, Symbol)>> = const { RefCell::new(Vec::new()) };
}

fn capture_symbol_builtins(ctx: &mut Context) {
    let Ok(sym) = ctx.global_object().get(js_string!("Symbol"), ctx) else {
        return;
    };
    let Some(symobj) = sym.as_object() else {
        return;
    };
    if let Ok(f) = symobj.get(js_string!("for"), ctx) {
        if let Some(o) = f.as_object() {
            if let Some(jf) = JsFunction::from_object(o.clone()) {
                BOA_SYMBOL_FOR.with(|c| *c.borrow_mut() = Some(jf));
            }
        }
    }
    if let Ok(f) = symobj.get(js_string!("keyFor"), ctx) {
        if let Some(o) = f.as_object() {
            if let Some(jf) = JsFunction::from_object(o.clone()) {
                BOA_SYMBOL_KEYFOR.with(|c| *c.borrow_mut() = Some(jf));
            }
        }
    }
}

#[inline(never)]
fn wk_push(v: &mut Vec<(JsSymbol, Symbol)>, boa: JsSymbol, v8: Symbol) {
    v.push((boa, v8));
}

#[cold]
#[inline(never)]
fn ensure_wk_a(v: &mut Vec<(JsSymbol, Symbol)>) {
    wk_push(v, JsSymbol::async_iterator(), Symbol::async_iterator());
    wk_push(v, JsSymbol::has_instance(), Symbol::has_instance());
    wk_push(
        v,
        JsSymbol::is_concat_spreadable(),
        Symbol::is_concat_spreadable(),
    );
    wk_push(v, JsSymbol::iterator(), Symbol::iterator());
}

#[cold]
#[inline(never)]
fn ensure_wk_b(v: &mut Vec<(JsSymbol, Symbol)>) {
    wk_push(v, JsSymbol::r#match(), Symbol::match_());
    wk_push(v, JsSymbol::replace(), Symbol::replace());
    wk_push(v, JsSymbol::search(), Symbol::search());
    wk_push(v, JsSymbol::species(), Symbol::species());
}

#[cold]
#[inline(never)]
fn ensure_wk_c(v: &mut Vec<(JsSymbol, Symbol)>) {
    wk_push(v, JsSymbol::split(), Symbol::split());
    wk_push(v, JsSymbol::to_primitive(), Symbol::to_primitive());
    wk_push(v, JsSymbol::to_string_tag(), Symbol::to_string_tag());
    wk_push(v, JsSymbol::unscopables(), Symbol::unscopables());
}

#[cold]
#[inline(never)]
fn ensure_wk() {
    WK_PAIRS.with(|c| {
        let mut v = c.borrow_mut();
        if !v.is_empty() {
            return;
        }
        ensure_wk_a(&mut v);
        ensure_wk_b(&mut v);
        ensure_wk_c(&mut v);
    });
}

#[cold]
#[inline(never)]
fn boa_key_for_fn() -> Option<JsFunction> {
    BOA_SYMBOL_KEYFOR.with(|c| c.borrow().clone())
}

#[cold]
#[inline(never)]
fn boa_symbol_key_string(res: &BoaValue) -> Option<String> {
    res.as_string().map(|js| js.to_std_string_escaped())
}

#[cold]
#[inline(never)]
fn boa_key_for(s: &JsSymbol, ctx: &mut Context) -> Option<String> {
    let f = boa_key_for_fn()?;
    let res = f
        .call(&BoaValue::undefined(), &[BoaValue::from(s.clone())], ctx)
        .ok()?;
    boa_symbol_key_string(&res)
}

fn boa_symbol_for(key: &str, ctx: &mut Context) -> Option<JsSymbol> {
    let f = BOA_SYMBOL_FOR.with(|c| c.borrow().clone())?;
    let res = f
        .call(
            &BoaValue::undefined(),
            &[BoaValue::from(JsString::from(key))],
            ctx,
        )
        .ok()?;
    res.as_symbol()
}

#[cold]
#[inline(never)]
fn mint_v8_unique_call(arg: &JsValue) -> Option<Symbol> {
    let global: JsValue = js_sys::global().into();
    let ctor = Reflect::get(&global, &JsValue::from_str("Symbol")).ok()?;
    let f = ctor.dyn_into::<Function>().ok()?;
    let res = f.call1(&JsValue::UNDEFINED, arg).ok()?;
    Some(res.unchecked_into::<Symbol>())
}

#[cold]
#[inline(never)]
fn mint_v8_unique(desc: Option<String>) -> Symbol {
    let arg = match desc {
        Some(d) => JsValue::from_str(&d),
        None => JsValue::UNDEFINED,
    };
    if let Some(sym) = mint_v8_unique_call(&arg) {
        return sym;
    }
    Symbol::for_("__ks_unique_fallback")
}

#[cold]
#[inline(never)]
fn boa_symbol_wk_pair(h: u64) -> Option<Symbol> {
    WK_PAIRS.with(|c| {
        c.borrow()
            .iter()
            .find(|(b, _)| b.hash() == h)
            .map(|(_, v)| v.clone())
    })
}

#[cold]
#[inline(never)]
fn boa_symbol_for_v8(s: &JsSymbol, ctx: &mut Context) -> Option<Symbol> {
    boa_key_for(s, ctx).map(|key| Symbol::for_(&key))
}

#[cold]
#[inline(never)]
fn boa_symbol_unique_cached(h: u64) -> Option<Symbol> {
    UNIQUE_SYMS.with(|c| {
        c.borrow()
            .iter()
            .find(|(bh, _, _)| *bh == h)
            .map(|(_, _, v)| v.clone())
    })
}

#[cold]
#[inline(never)]
fn boa_symbol_unique_mint(s: &JsSymbol) -> Symbol {
    let desc = s.description().map(|d| d.to_std_string_escaped());
    mint_v8_unique(desc)
}

#[cold]
#[inline(never)]
fn boa_symbol_unique_record(h: u64, s: &JsSymbol, v8: &Symbol) {
    UNIQUE_SYMS.with(|c| c.borrow_mut().push((h, s.clone(), v8.clone())));
}

// Symbols are rare next to primitive values and named keys; keep their identity tables and
// conversions out of the hot bridge frames.
#[cold]
#[inline(never)]
fn boa_symbol_to_v8(s: &JsSymbol, ctx: &mut Context) -> Symbol {
    ensure_wk();
    let h = s.hash();
    if let Some(v8) = boa_symbol_wk_pair(h) {
        return v8;
    }
    if let Some(v8) = boa_symbol_for_v8(s, ctx) {
        return v8;
    }
    if let Some(v8) = boa_symbol_unique_cached(h) {
        return v8;
    }
    let v8 = boa_symbol_unique_mint(s);
    boa_symbol_unique_record(h, s, &v8);
    v8
}

#[cold]
#[inline(never)]
fn v8_symbol_to_boa(sym: Symbol, ctx: &mut Context) -> JsSymbol {
    ensure_wk();
    if let Some(b) = WK_PAIRS.with(|c| {
        c.borrow()
            .iter()
            .find(|(_, v)| Object::is(sym.as_ref(), v.as_ref()))
            .map(|(b, _)| b.clone())
    }) {
        return b;
    }
    let kf = Symbol::key_for(&sym);
    if let Some(key) = kf.as_string() {
        if let Some(b) = boa_symbol_for(&key, ctx) {
            return b;
        }
    }
    if let Some(b) = UNIQUE_SYMS.with(|c| {
        c.borrow()
            .iter()
            .find(|(_, _, v)| Object::is(sym.as_ref(), v.as_ref()))
            .map(|(_, b, _)| b.clone())
    }) {
        return b;
    }
    let boa = JsSymbol::new(None).expect("boa symbol alloc");
    UNIQUE_SYMS.with(|c| c.borrow_mut().push((boa.hash(), boa.clone(), sym.clone())));
    boa
}

// The hidden-target key, built once per thread: `js_string!` misses the static table and
// allocates, and `PropertyKey::from` re-scans the string for an index, on every mint.
thread_local! {
    static KS_REL_KEY: PropertyKey = js_string!("__ks_rel").into();
}

// Every trap starts here. A plain-object target holds the handle as native data, and an array
// or function target holds it in its release sentinel.
fn read_v8_handle(target: &JsObject, ctx: &mut Context) -> Option<u64> {
    if let Some(release) = target.downcast_ref::<KsV8Release>() {
        let handle = release.handle.get();
        if handle & LAZY_ANY_HANDLE_MASK == 0 {
            return Some(handle);
        }
        drop(release);
        if handle & LAZY_TA_HANDLE_BIT != 0 {
            return materialize_lazy_ta_target(target, (handle & !LAZY_TA_HANDLE_BIT) as u32, ctx);
        }
        return materialize_lazy_v8_target(target, (handle & !LAZY_V8_HANDLE_BIT) as u32, ctx);
    }
    read_v8_handle_sentinel(target).or_else(|| read_v8_handle_slow(target, ctx))
}

// Materializes a lazy TA view through captured intrinsic subarray after flushing its buffer.
// Keeps `receiver` so nested lazy views still keep the root V8 pin alive through the chain.
#[cold]
#[inline(never)]
fn materialize_lazy_ta_target(target: &JsObject, lazy_id: u32, ctx: &mut Context) -> Option<u64> {
    let (parent_slot, _kind, elem_offset, len, buf_id) =
        super::index_lease::lazy_ta_get_meta(lazy_id)?;
    let self_weak = super::index_lease::lazy_ta_weak(lazy_id)?;
    let pre_handle = V8.with(|t| t.borrow_mut().reserve());
    let pre_slot = pre_handle as u32;
    let (v, outcome, kind_len) = with_v8_lease(ctx, || {
        if super::index_lease::has_dirty_buf_id(buf_id) {
            super::index_lease::flush_and_drop_buf_id(buf_id, None);
        }
        BRIDGE_RET_META[V8_CONSTRUCT_WORD].store(0, Ordering::Relaxed);
        let begin = f64::from(elem_offset);
        let end = f64::from(elem_offset + len);
        let v = __ks_v8_ta_subarray(parent_slot, begin, end, 2, pre_slot, self_weak as f64);
        let outcome = BRIDGE_RET_META[V8_CONSTRUCT_WORD].load(Ordering::Relaxed);
        let kind_len = ret_meta_load(V8_INDEX_META_WORD);
        (v, outcome, kind_len)
    });
    if outcome != 1 {
        if outcome == 3 {
            let _ = __ks_host_take_val();
        }
        V8.with(|t| {
            t.borrow_mut().cancel(pre_handle);
        });
        return None;
    }
    if !V8.with(|t| t.borrow_mut().fill(pre_handle, v)) {
        V8.with(|t| {
            t.borrow_mut().cancel(pre_handle);
        });
        return None;
    }
    let _ = super::index_lease::lazy_ta_remove(lazy_id);
    if let Some(release) = target.downcast_ref::<KsV8Release>() {
        release.handle.set(pre_handle);
    }
    PIN_WEAK_BOA.with(|m| m.borrow_mut().insert(pre_handle, self_weak));
    super::index_lease::record_packed_typed_snapshot(pre_slot, kind_len, buf_id);
    maybe_drain_v8_releases();
    Some(pre_handle)
}

#[cold]
#[inline(never)]
fn materialize_lazy_v8_target(target: &JsObject, lazy_id: u32, ctx: &mut Context) -> Option<u64> {
    let inst = lazy_v8_remove(lazy_id)?;
    let count = usize::from(inst.field_count);
    if count == 0 || count > MAX_THIS_PROPS {
        return None;
    }
    let pre_handle = V8.with(|t| t.borrow_mut().reserve());
    let pre_weak = WEAK_BOA.with(|t| t.borrow_mut().reserve());
    let (v, outcome) = with_v8_lease(ctx, || {
        for i in 0..count {
            let base = 4 + i * 4;
            let bits = inst.vals[i].to_bits();
            plan_buf_put(base, inst.keys[i]);
            plan_buf_put(base + 1, 0);
            plan_buf_put(base + 2, bits as u32);
            plan_buf_put(base + 3, (bits >> 32) as u32);
        }
        BRIDGE_RET_META[V8_CONSTRUCT_WORD].store(0, Ordering::Relaxed);
        let v = __ks_v8_materialize_lazy(
            inst.ctor_slot,
            count as u32,
            pre_handle as u32,
            pre_weak as f64,
        );
        let outcome = BRIDGE_RET_META[V8_CONSTRUCT_WORD].load(Ordering::Relaxed);
        (v, outcome)
    });
    if outcome != 1 {
        cancel_construct_reservation(pre_handle, pre_weak);
        return None;
    }
    if !V8.with(|t| t.borrow_mut().fill(pre_handle, v)) {
        cancel_construct_reservation(pre_handle, pre_weak);
        return None;
    }
    if !WEAK_BOA.with(|t| t.borrow_mut().fill(pre_weak, inst.self_weak)) {
        WEAK_BOA.with(|t| {
            t.borrow_mut().cancel(pre_weak);
        });
        release_v8_value(pre_handle);
        return None;
    }
    PIN_WEAK_BOA.with(|m| m.borrow_mut().insert(pre_handle, pre_weak));
    maybe_drain_v8_releases();
    let old_receiver = if let Some(release) = target.downcast_ref::<KsV8Release>() {
        release.handle.set(pre_handle);
        release.receiver.replace(None)
    } else {
        None
    };
    drop(old_receiver);
    Some(pre_handle)
}

// The two native-data slots only. Neither runs page code, so a caller already holding a
// borrow of the proxy that owns `target` may read them; the sentinel read takes `target`'s
// borrow only through `try_borrow`, so a held borrow falls to the slow path, never a panic.
#[inline]
pub(super) fn read_v8_handle_slots(target: &JsObject) -> Option<u64> {
    if let Some(release) = target.downcast_ref::<KsV8Release>() {
        let handle = release.handle.get();
        return if handle & LAZY_ANY_HANDLE_MASK == 0 {
            Some(handle)
        } else {
            None
        };
    }
    read_v8_handle_sentinel(target)
}

#[inline(never)]
fn read_v8_handle_sentinel(target: &JsObject) -> Option<u64> {
    KS_REL_KEY
        .with(|k| {
            own_data_with(target, k, |v| {
                v.with_object(|s| s.downcast_ref::<KsV8Release>().map(|r| r.handle.get()))
                    .flatten()
            })
        })
        .flatten()
        .filter(|&h| h & LAZY_ANY_HANDLE_MASK == 0)
}

// A target with neither slot: the slot read itself is cold, unlike the sentinel above.
#[cold]
#[inline(never)]
fn read_v8_handle_slow(target: &JsObject, ctx: &mut Context) -> Option<u64> {
    target
        .get(js_string!("__ks_h"), ctx)
        .ok()?
        .as_number()
        .map(|n| n as u64)
}

// A callable proxy's two handles come from the one `__ks_rel` sentinel: a method proxy
// carries its receiver pin in the same native data, so a call costs one own-data read.
#[inline(never)]
fn read_v8_call_handles(target: &JsObject, ctx: &mut Context) -> Option<(u64, Option<u64>)> {
    if let Some(release) = target.downcast_ref::<KsV8Release>() {
        return Some((release.handle.get(), release.this_handle));
    }
    let handles = KS_REL_KEY
        .with(|k| {
            own_data_with(target, k, |v| {
                v.with_object(|s| {
                    s.downcast_ref::<KsV8Release>()
                        .map(|r| (r.handle.get(), r.this_handle))
                })
                .flatten()
            })
        })
        .flatten();
    if let Some(handles) = handles {
        return Some(handles);
    }
    read_v8_call_handles_slow(target, ctx)
}

// Neither slot: the same cold `__ks_h` path read_v8_handle takes. `__ks_t` is no longer
// minted, so the receiver can only come from a target built outside make_v8_proxy.
#[cold]
#[inline(never)]
fn read_v8_call_handles_slow(target: &JsObject, ctx: &mut Context) -> Option<(u64, Option<u64>)> {
    let handle = read_v8_handle_slow(target, ctx)?;
    let this = target
        .get(js_string!("__ks_t"), ctx)
        .ok()
        .and_then(|v| v.as_number())
        .map(|n| n as u64);
    Some((handle, this))
}

// Bridge bookkeeping on a proxy target: a direct non-enumerable insert, not a
// [[Set]] that walked the target's prototype chain for setters on every mint.
// The key comes in cached: minting one per call allocated it and re-scanned it.
fn hide_on_target(target: &JsObject, key: &PropertyKey, value: BoaValue) {
    let desc = PropertyDescriptor::builder()
        .value(value)
        .writable(false)
        .enumerable(false)
        .configurable(true)
        .build();
    target.insert_property(key.clone(), desc);
}

// Own data-property read in place: `get_value_ref` borrows the slot directly without
// building a `PropertyDescriptor` or cloning/dropping the stored `JsValue`. `f` must not
// run page code: `o` stays borrowed for the call.
#[inline]
fn own_data_with<R>(o: &JsObject, key: &PropertyKey, f: impl FnOnce(&BoaValue) -> R) -> Option<R> {
    let obj = o.try_borrow().ok()?;
    obj.properties().get_value_ref(key).map(f)
}

fn key_string(s: &JsString) -> String {
    s.to_std_string()
        .unwrap_or_else(|_| s.to_std_string_escaped())
}

/// A boa string as a V8 string, preserving every UTF-16 code unit.
pub(crate) fn boa_units_to_v8(s: &JsString) -> JsValue {
    match s.as_str().variant() {
        JsStrVariant::Latin1(bytes)
            if !bytes.is_empty() && bytes.len() <= BRIDGE_ASCII_MAX && bytes.is_ascii() =>
        {
            ascii_bytes_to_v8(bytes)
        }
        JsStrVariant::Latin1(bytes) if !bytes.is_empty() && bytes.len() <= V8_LEASE_STRING_MAX => {
            boa_string_to_v8_buf(s)
        }
        JsStrVariant::Latin1(bytes) => JsValue::from_latin1(bytes),
        JsStrVariant::Utf16(units) if !units.is_empty() && units.len() <= V8_LEASE_STRING_MAX => {
            boa_string_to_v8_buf(s)
        }
        JsStrVariant::Utf16(units) => JsValue::from_utf16(units),
    }
}

fn noop(_: &BoaValue, _: &[BoaValue], _: &mut Context) -> JsResult<BoaValue> {
    Ok(BoaValue::undefined())
}

/// Strings up to this many UTF-16 code units stage on the stack, skipping a staging `Vec`.
const STACK_STRING_UNITS: u32 = 1024;
/// Strings with at least this many UTF-16 code units cross in chunks.
const CHUNKED_STRING_UNITS: u32 = 1 << 16;
const STRING_CHUNK_UNITS: u32 = 1 << 15;

/// A V8 string as a boa string, preserving every UTF-16 code unit.
pub(crate) fn v8_string_to_boa(s: &js_sys::JsString) -> JsString {
    let flag = __ks_str_to_buf(s);
    let out = if flag != 0 {
        let utf16 = flag & 0x8000 != 0;
        let len = (flag & 0x7fff) as usize;
        if len == 0 {
            JsString::default()
        } else if utf16 {
            utf16_buf_at_to_boa(len, 512)
        } else {
            ascii_buf_to_boa(len, 512)
        }
    } else {
        let len = s.length();
        if len == 0 {
            return JsString::default();
        }
        if len <= BRIDGE_ASCII_MAX as u32 && __ks_str_to_ascii_buf(s) == len {
            ascii_buf_to_boa(len as usize, BRIDGE_ASCII_MAX / 4)
        } else if len <= STACK_STRING_UNITS {
            small_v8_string_to_boa(s, len)
        } else if len >= CHUNKED_STRING_UNITS {
            large_v8_string_to_boa(s, len)
        } else {
            match s.to_latin1_or_utf16() {
                js_sys::JsStringUnits::Latin1(bytes) => JsString::from(JsStr::latin1(&bytes)),
                js_sys::JsStringUnits::Utf16(units) => JsString::from(units.as_slice()),
            }
        }
    };
    let len = out.len() as u32;
    if len <= STR_INTERN_AUTO_MAX_LEN as u32 && str_intern_has_room() && str_seen_twice_rust(&out) {
        let _ = intern_boa_string(&out, s);
    }
    out
}

// Kept out-of-line so the stack scratch never inflates recursive `v8_to_boa` frames.
#[inline(never)]
fn small_v8_string_to_boa(s: &js_sys::JsString, len: u32) -> JsString {
    let mut scratch = [std::mem::MaybeUninit::<u8>::uninit(); STACK_STRING_UNITS as usize * 3];
    let copied = s.copy_latin1_with_scratch(0, len as usize, &mut scratch);
    if copied.len() == len as usize {
        return JsString::from(JsStr::latin1(copied));
    }
    small_wide_v8_string_to_boa(s, len as usize, copied)
}

#[inline(never)]
fn small_wide_v8_string_to_boa(s: &js_sys::JsString, len: usize, latin1_prefix: &[u8]) -> JsString {
    let mut units = [0u16; STACK_STRING_UNITS as usize];
    for (dst, &b) in units.iter_mut().zip(latin1_prefix) {
        *dst = u16::from(b);
    }
    let pos = latin1_prefix.len();
    s.copy_utf16_into(pos as u32, &mut units[pos..len]);
    JsString::from(&units[..len])
}

// Whole, the copy is staged at its final width beside the boa string. Chunks fill a boa string
// allocated at its final size instead. A short Latin-1 probe skips the Latin-1 builder on wide
// strings, and a 3x scratch buffer keeps `encodeInto` on its fast path for each Latin-1 chunk.
fn large_v8_string_to_boa(s: &js_sys::JsString, len: u32) -> JsString {
    let mut probe = [0u8; 32];
    let probe_len = (len as usize).min(probe.len());
    let probed = s.copy_latin1_into(0, &mut probe[..probe_len]);
    if probed < probe_len {
        return wide_v8_string_to_boa(s, len, &probe[..probed]);
    }
    let mut out = Latin1JsStringBuilder::with_capacity(len as usize);
    out.extend_from_slice(&probe[..probed]);
    let mut pos = probed as u32;
    let first_want = (len - pos).min(STRING_CHUNK_UNITS) as usize;
    let mut buf: Vec<u8> = Vec::with_capacity(first_want * 3);
    while pos < len {
        let want = (len - pos).min(STRING_CHUNK_UNITS) as usize;
        let copied = s.copy_latin1_with_scratch(pos, want, buf.spare_capacity_mut());
        out.extend_from_slice(copied);
        pos += copied.len() as u32;
        if copied.len() < want {
            return wide_v8_string_to_boa(s, len, out.as_slice());
        }
    }
    // SAFETY: every byte came from `copy_latin1_with_scratch`, which rejects units above U+00FF.
    unsafe { out.build_as_latin1() }
}

fn wide_v8_string_to_boa(s: &js_sys::JsString, len: u32, latin1_prefix: &[u8]) -> JsString {
    let mut out = Utf16JsStringBuilder::with_capacity(len as usize);
    out.extend(latin1_prefix.iter().map(|&b| u16::from(b)));
    let mut chunk = vec![0u16; STRING_CHUNK_UNITS as usize];
    let mut pos = latin1_prefix.len() as u32;
    while pos < len {
        let want = (len - pos).min(STRING_CHUNK_UNITS) as usize;
        s.copy_utf16_into(pos, &mut chunk[..want]);
        out.extend_from_slice(&chunk[..want]);
        pos += want as u32;
    }
    out.build()
}

const V8_KIND_UNDEFINED: u32 = 0;
const V8_KIND_NULL: u32 = 1;
const V8_KIND_FALSE: u32 = 2;
const V8_KIND_TRUE: u32 = 3;
const V8_KIND_NUMBER: u32 = 4;
const V8_KIND_STRING: u32 = 5;
const V8_KIND_FUNCTION: u32 = 6;
const V8_KIND_OBJECT: u32 = 7;
const V8_KIND_SYMBOL: u32 = 8;
// Fixed-arity V8->Boa arguments classified in JS: Boa pin handle (our proxy/target),
// WEAK_BOA slot, and pinned V8 function handle. The handle rides in the unboxed num.
const V8_KIND_OUR_BOA: u32 = 10;
const V8_KIND_WEAK_BOA: u32 = 11;
const V8_KIND_V8_FN: u32 = 12;
const V8_KIND_CACHED_STR: u32 = 13;

thread_local! {
    static BRIDGE_HELPER: RefCell<Option<BridgeHelper>> = const { RefCell::new(None) };
}

// Run `f` on the cached helper in place: a caller that runs page JS under it (host_trap_call)
// needs no clone, which cost one externref table slot per bridged call. `wm_get`, `kind` and
// `num` are the captured reads; the bound calls run page JS, which can re-enter here, so the
// borrow must stay shared. The cache only moves None -> Some, so it never takes borrow_mut.
fn with_bridge_helper<R>(f: impl FnOnce(&BridgeHelper) -> R) -> Option<R> {
    if BRIDGE_HELPER.with(|cell| cell.borrow().is_none()) {
        // Cold first use, outside any borrow, so re-entrancy is impossible.
        let fetched = internals::get("bridgeHelper").map(|v| v.unchecked_into::<BridgeHelper>())?;
        // Cache the frozen object reference once present so later page mutations
        // to `ksInternals.bridgeHelper` cannot retarget Rust calls.
        BRIDGE_HELPER.with(|cell| {
            *cell.borrow_mut() = Some(fetched);
        });
    }
    BRIDGE_HELPER.with(|cell| cell.borrow().as_ref().map(f))
}

// One WeakMap read for the bridge's own number tables. The helper answers a miss with -1,
// so the value crosses as a raw f64: no boxed number to unbox and no externref churn.
// A hit is a u64 handle (generation in the high word), so it cannot narrow to an i32.
// Without the helper (a bare harness) the boxed read stands.
fn weakmap_get_u64(map: &WeakMap, key: &Object) -> Option<u64> {
    if let Some(n) = with_bridge_helper(|helper| helper.wm_get(map, key)) {
        return (n >= 0.0).then_some(n as u64);
    }
    map.get(key).as_f64().map(|n| n as u64)
}

// The matching store. The helper takes the number as a raw f64 argument, so a write costs one
// call: no boxed number to allocate, and no second externref for the map it returns.
// Without the helper (a bare harness) the boxed write stands.
fn weakmap_set_u64(map: &WeakMap, key: &Object, val: u64) {
    if with_bridge_helper(|helper| helper.wm_set(map, key, val as f64)).is_none() {
        map.set(key, &JsValue::from_f64(val as f64));
    }
}

// The DOMException constructor is unbound: `err.constructor` and `window.DOMException` reach
// it, and only a key can tell, so those two keys take the full path. The key compare runs
// first, so every other read keeps its cheap fast path and pays no global lookup.
fn is_unbound_receiver_key(bound_key: Option<&str>, v: &JsValue) -> bool {
    if !matches!(bound_key, Some("constructor" | "DOMException")) {
        return false;
    }
    v8_intrinsic("DOMException").is_some_and(|ctor| Object::is(v, &ctor))
}

#[inline(never)]
fn v8_function_pinned(
    v: &JsValue,
    receiver: Option<(Option<&str>, (u64, &JsObject))>,
    unbound: bool,
    ctx: &mut Context,
) -> Option<BoaValue> {
    if unbound {
        return None;
    }
    let fn_handle = lookup_pinned_v8_fn(v)?;
    Some(v8_fn_to_boa_proxy_with_handle(fn_handle, receiver.map(|(_, recv)| recv), ctx).into())
}

#[inline(never)]
fn v8_function_known(v: &JsValue) -> Option<BoaValue> {
    let h = our_v8_lookup_obj(v)?;
    get_boa(h).map(Into::into)
}

#[inline(never)]
fn v8_function_intrinsic(v: &JsValue, ctx: &mut Context) -> Option<BoaValue> {
    let name = v8_intrinsic_ctor_name_fn(v)?;
    boa_intrinsic_ctor(name, ctx).map(Into::into)
}

#[inline(never)]
fn v8_function_proto(v: &JsValue, ctx: &mut Context) -> Option<BoaValue> {
    boa_intrinsic_prototype_for(v, ctx).map(Into::into)
}

#[inline(never)]
fn v8_function_to_boa(
    v: &JsValue,
    receiver: Option<(Option<&str>, (u64, &JsObject))>,
    ctx: &mut Context,
) -> BoaValue {
    // A pinned function is neither ours nor an intrinsic (both pin only after those checks
    // miss), so a repeat method read skips three WeakMap reads.
    let unbound = is_unbound_receiver_key(receiver.and_then(|(key, _)| key), v);
    if let Some(o) = v8_function_pinned(v, receiver, unbound, ctx) {
        return o;
    }
    if let Some(o) = v8_function_known(v) {
        return o;
    }
    if let Some(o) = v8_function_intrinsic(v, ctx) {
        return o;
    }
    // Function.prototype is callable, so the identity check has to precede the proxy: a
    // proxied one hands page code a write path into the V8 realm's own intrinsics.
    if let Some(o) = v8_function_proto(v, ctx) {
        return o;
    }
    if let Some(method) = boa_array_iter_method_for(v, ctx) {
        return method.into();
    }
    let bound_receiver = receiver.and_then(|(_, recv)| (!unbound).then_some(recv));
    v8_fn_to_boa_proxy(v, bound_receiver, ctx).into()
}

#[inline(never)]
fn v8_plain_cache_hit(v: &JsValue, ctx: &mut Context) -> Option<BoaValue> {
    let o = v8_boa_cache_get_obj(v).and_then(weak_boa_get)?;
    if CC_ACTIVE.with(Cell::get) {
        if let Some(n) = bridged_v8_handle(&o, ctx) {
            cc_touch_v8(n);
        }
    }
    Some(o.into())
}

#[inline(never)]
fn v8_plain_known(v: &JsValue) -> Option<BoaValue> {
    let h = our_v8_lookup_obj(v)?;
    get_boa(h).map(Into::into)
}

#[inline(never)]
fn v8_plain_promise(v: &JsValue, ctx: &mut Context) -> Option<BoaValue> {
    if with_v8(ctx, || v.dyn_ref::<Promise>().is_some()) {
        return Some(bridge_v8_promise(
            v.clone().unchecked_into::<Promise>(),
            ctx,
        ));
    }
    None
}

#[inline(never)]
fn v8_plain_proto(v: &JsValue, ctx: &mut Context) -> Option<BoaValue> {
    boa_intrinsic_prototype_for(v, ctx).map(Into::into)
}

#[inline(never)]
fn v8_plain_mint_proxy(v: JsValue, ctx: &mut Context) -> BoaValue {
    flush_boa_to_v8_leases();
    let is_array = Array::is_array(&v);
    let handle = pin(v.clone());
    let proxy = make_v8_proxy(handle, is_array, None, false, ctx);
    let weak = weak_boa_insert(&proxy);
    PIN_WEAK_BOA.with(|m| m.borrow_mut().insert(handle, weak));
    v8_boa_cache_set(&v, weak);
    proxy.into()
}

#[inline(never)]
fn v8_plain_object_to_boa(v: JsValue, check_promise: bool, ctx: &mut Context) -> BoaValue {
    // A cached proxy is never a Promise (Promises bridge via bridge_v8_promise, not the cache),
    // so checking the cache first avoids an instanceof Promise crossing on every cached object.
    // OUR_V8 holds only bridge-minted proxies, registered before V8 can see them, and a live
    // one never reaches the insert below; so the cache answers before that second read.
    if let Some(o) = v8_plain_cache_hit(&v, ctx) {
        return o;
    }
    if let Some(o) = v8_plain_known(&v) {
        return o;
    }
    if check_promise {
        if let Some(p) = v8_plain_promise(&v, ctx) {
            return p;
        }
    }
    if let Some(proto) = v8_plain_proto(&v, ctx) {
        return proto;
    }
    v8_plain_mint_proxy(v, ctx)
}

#[inline(never)]
fn v8_kind_number(v: &JsValue) -> BoaValue {
    match with_bridge_helper(|helper| helper.num(v)) {
        Some(n) => BoaValue::from(n),
        None => BoaValue::undefined(),
    }
}

#[inline(never)]
fn v8_to_boa_string(v: &JsValue) -> Option<BoaValue> {
    v.is_string()
        .then(|| BoaValue::from(v8_string_to_boa(v.unchecked_ref())))
}

#[inline(never)]
fn v8_to_boa_kind(
    kind: u32,
    v: JsValue,
    receiver: Option<(Option<&str>, (u64, &JsObject))>,
    ctx: &mut Context,
) -> BoaValue {
    match kind {
        V8_KIND_UNDEFINED => BoaValue::undefined(),
        V8_KIND_NULL => BoaValue::null(),
        V8_KIND_FALSE => BoaValue::from(false),
        V8_KIND_TRUE => BoaValue::from(true),
        V8_KIND_NUMBER => v8_kind_number(&v),
        V8_KIND_STRING => BoaValue::from(v8_string_to_boa(v.unchecked_ref())),
        V8_KIND_FUNCTION => v8_function_to_boa(&v, receiver, ctx),
        V8_KIND_OBJECT => v8_plain_object_to_boa(v, true, ctx),
        V8_KIND_SYMBOL => BoaValue::from(v8_symbol_to_boa(v.unchecked_into::<Symbol>(), ctx)),
        _ => v8_object_to_boa(v, ctx),
    }
}

#[inline(never)]
fn v8_to_boa_fallback_rest(
    v: JsValue,
    receiver: Option<(Option<&str>, (u64, &JsObject))>,
    ctx: &mut Context,
) -> BoaValue {
    if let Some(bv) = v8_to_boa_string(&v) {
        return bv;
    }
    if v.is_symbol() {
        return BoaValue::from(v8_symbol_to_boa(v.unchecked_into::<Symbol>(), ctx));
    }
    if v.is_function() {
        return v8_function_to_boa(&v, receiver, ctx);
    }
    if v.is_object() {
        return v8_plain_object_to_boa(v, true, ctx);
    }
    v8_object_to_boa(v, ctx)
}

#[inline(never)]
fn v8_to_boa_fallback(
    v: JsValue,
    receiver: Option<(Option<&str>, (u64, &JsObject))>,
    ctx: &mut Context,
) -> BoaValue {
    if v.is_null() {
        return BoaValue::null();
    }
    if v.is_undefined() {
        return BoaValue::undefined();
    }
    if let Some(n) = v.as_f64() {
        return BoaValue::from(n);
    }
    if let Some(b) = v.as_bool() {
        return BoaValue::from(b);
    }
    v8_to_boa_fallback_rest(v, receiver, ctx)
}

#[cfg_attr(hotpath_wasm, hotpath::measure)]
#[inline(never)]
fn v8_to_boa_classified(
    v: JsValue,
    receiver: Option<(Option<&str>, (u64, &JsObject))>,
    ctx: &mut Context,
) -> BoaValue {
    drain_v8_releases();
    // The kind probe borrows `v`; bind the verdict first so the arms below may move it.
    let kind = with_bridge_helper(|helper| helper.kind(&v));
    if let Some(kind) = kind {
        return v8_to_boa_kind(kind, v, receiver, ctx);
    }
    v8_to_boa_fallback(v, receiver, ctx)
}

pub(crate) fn v8_to_boa(v: wasm_bindgen::JsValue, ctx: &mut Context) -> BoaValue {
    v8_to_boa_classified(v, None, ctx)
}

// For a DOM wrapper the fast path minted through the shim: never a Promise, so
// skip the instanceof excursion, whose re-arm made every minted node revalidate.
pub(crate) fn v8_node_to_boa(v: JsValue, ctx: &mut Context) -> BoaValue {
    drain_v8_releases();
    v8_plain_object_to_boa(v, false, ctx)
}

#[inline(never)]
fn v8_object_to_boa_known(v: &JsValue, ctx: &mut Context) -> Option<BoaValue> {
    // I3: a value we previously handed to V8 (boa->V8 proxy/trampoline)
    // round-trips back to its ORIGINAL boa object, preserving identity.
    if let Some(h) = boa_unwrap_handle(v) {
        if let Some(o) = get_boa(h) {
            return Some(o.into());
        }
    }
    if let Some(name) = v8_intrinsic_ctor_name(v) {
        if let Some(o) = boa_intrinsic_ctor(name, ctx) {
            return Some(o.into());
        }
    }
    None
}

#[inline(never)]
fn v8_object_to_boa_function(v: &JsValue, ctx: &mut Context) -> BoaValue {
    // Function.prototype is callable, so the identity check has to precede the proxy: a
    // proxied one hands page code a write path into the V8 realm's own intrinsics.
    if let Some(proto) = boa_intrinsic_prototype_for(v, ctx) {
        return proto.into();
    }
    if let Some(method) = boa_array_iter_method_for(v, ctx) {
        return method.into();
    }
    v8_fn_to_boa_proxy(v, None, ctx).into()
}

#[inline(never)]
fn v8_object_cache_hit(v: &JsValue, ctx: &mut Context) -> Option<BoaValue> {
    let o = v8_boa_cache_get(v).and_then(weak_boa_get)?;
    // Boa may keep this proxy, so its pin cannot stay weak.
    if CC_ACTIVE.with(Cell::get) {
        if let Some(n) = bridged_v8_handle(&o, ctx) {
            cc_touch_v8(n);
        }
    }
    Some(o.into())
}

#[inline(never)]
fn v8_object_proto(v: &JsValue, ctx: &mut Context) -> Option<BoaValue> {
    // A bridged object's `__proto__` answers with a V8 intrinsic prototype; map it to boa's own
    // (the table getPrototypeOf uses) so a write through it stays in this realm. The proxy cache
    // above never holds one, because this check runs before anything is cached.
    if !v.is_object() {
        return None;
    }
    boa_intrinsic_prototype_for(v, ctx).map(Into::into)
}

#[inline(never)]
fn v8_object_to_boa(v: JsValue, ctx: &mut Context) -> BoaValue {
    if let Some(o) = v8_object_to_boa_known(&v, ctx) {
        return o;
    }
    if v.is_function() {
        return v8_object_to_boa_function(&v, ctx);
    }
    if let Some(o) = v8_object_cache_hit(&v, ctx) {
        return o;
    }
    if let Some(proto) = v8_object_proto(&v, ctx) {
        return proto;
    }
    v8_plain_mint_proxy(v, ctx)
}

// Wrap a V8 Promise as a boa promise. Enqueues a NativeAsyncJob that awaits
// the V8 promise via JsFuture (polled by WasmJobQueue on V8's loop);
// on settle it resolves/rejects the boa promise with the marshalled value.
thread_local! {
    // Native promise -> its identity-table slot, so a promise read from Boa again and again
    // (`await document.fonts.ready` in a loop) shares one slot instead of adding one per read.
    static NATIVE_PROMISE_SLOTS: RefCell<Option<js_sys::WeakMap>> = const { RefCell::new(None) };
}

#[inline(never)]
fn stamp_native_promise(object: &JsObject, native: &JsValue, ctx: &mut Context) {
    let slots = NATIVE_PROMISE_SLOTS.with(|c| {
        c.borrow_mut()
            .get_or_insert_with(js_sys::WeakMap::new)
            .clone()
    });
    let key = native.unchecked_ref::<Object>();
    // The slot is released only when the native dies, which also drops its entry here, so a
    // hit is live; the identity check guards against a slot reused after an early release.
    if let Some(slot) = weakmap_get_u64(&slots, key) {
        if boa_v8_get(slot).is_some_and(|v| Object::is(&v, native)) {
            boa_v8_stamp(object, slot);
            return;
        }
    }
    let slot = boa_v8_store(object, native, ctx);
    fr_register_slot(native, slot);
    weakmap_set_u64(&slots, key, slot);
}

#[inline(never)]
fn bridge_v8_promise(p: Promise, ctx: &mut Context) -> BoaValue {
    let (promise, ResolvingFunctions { resolve, reject }) = JsPromise::new_pending(ctx);
    // Passing the boa promise back to V8 must return the original, which may carry properties
    // its creator attached (a module loader's dependency data). The identity table holds it
    // weakly, as it holds every boa object's V8 counterpart.
    let native: JsValue = p.clone().into();
    let object: JsObject = promise.clone().into();
    stamp_native_promise(&object, &native, ctx);
    // V8 must see a handler as the promise crosses into boa. Attached on the job's first poll,
    // a timer away, a rejection that boa code goes on to handle was reported as unhandled.
    crate::js::boa_rejections::note_bridged(&native);
    let crossed = wasm_bindgen_futures::JsFuture::from(p);
    // The await is the async job; settling is a promise job, so the boa reaction
    // runs in a drain batch under the context lock like every other reaction.
    let job = NativeAsyncJob::new(async move |ctx: &std::cell::RefCell<&mut Context>| {
        let settled = crossed.await;
        let settle = PromiseJob::new(move |ctx: &mut Context| match settled {
            Ok(v) => {
                let bv = v8_to_boa(v, ctx);
                resolve.call(&BoaValue::undefined(), &[bv], ctx)
            }
            Err(e) => {
                let bv = v8_to_boa(e, ctx);
                reject.call(&BoaValue::undefined(), &[bv], ctx)
            }
        });
        ctx.borrow_mut().enqueue_job(Job::PromiseJob(settle));
        Ok(BoaValue::undefined())
    });
    ctx.enqueue_job(Job::AsyncJob(job));
    promise.into()
}

#[cold]
#[inline(never)]
fn boa_callable_intrinsic(o: &JsObject, ctx: &Context) -> Option<JsValue> {
    boa_intrinsic_ctor_name(o, ctx).and_then(v8_intrinsic)
}

#[cold]
#[inline(never)]
fn boa_callable_store(o: &JsObject, p: &JsValue, boa_pin: u64, ctx: &mut Context) -> u64 {
    our_v8_register(p, boa_pin);
    let slot = boa_v8_store(o, p, ctx);
    fr_register(p, boa_pin, Some(slot));
    slot
}

#[cold]
#[inline(never)]
fn boa_callable_mint(o: &JsObject, ctx: &mut Context) -> (JsValue, u64) {
    let (f, boa_pin) = make_boa_fn_trampoline(o.clone(), ctx);
    let p = boa_fn_to_v8_proxy(f, boa_pin, ctx);
    let slot = boa_callable_store(o, &p, boa_pin, ctx);
    (p, slot)
}

// Minting a callable trampoline/proxy pins, registers and watches it: keep that whole path
// out of the common value crossing's frame.
#[cold]
#[inline(never)]
fn boa_to_v8_callable(o: &JsObject, ctx: &mut Context) -> JsValue {
    if let Some(v8) = boa_callable_intrinsic(o, ctx) {
        return v8;
    }
    boa_callable_mint(o, ctx).0
}

#[cold]
#[inline(never)]
fn boa_to_v8_object_with_slot(o: &JsObject, ctx: &mut Context) -> (JsValue, u64) {
    invalidate_plan_env_weak(o);
    let (p, boa_pin) = boa_object_to_v8_proxy(o.clone());
    let slot = boa_v8_store(o, &p, ctx);
    fr_register(&p, boa_pin, Some(slot));
    (p, slot)
}

#[cold]
#[inline(never)]
fn boa_to_v8_object(o: &JsObject, ctx: &mut Context) -> JsValue {
    boa_to_v8_object_with_slot(o, ctx).0
}

#[inline(never)]
fn boa_to_v8_object_value(o: &JsObject, ctx: &mut Context) -> JsValue {
    // A bridged V8 object -> unwrap to the real V8 value.
    if let Some(n) = bridged_v8_handle(o, ctx) {
        return get_v8(n);
    }
    // The identity cache answers a repeat crossing, which is the common case for a
    // callback. It goes before the intrinsic-constructor scan, which clones all 24
    // constructors to compare them; a constructor is never stamped, so a cache hit
    // cannot be one.
    if let Some(cached) = boa_v8_lookup(o, ctx) {
        return cached;
    }
    if o.is_callable() {
        boa_to_v8_callable(o, ctx)
    } else {
        boa_to_v8_object(o, ctx)
    }
}

#[inline(never)]
pub(crate) fn boa_to_v8(v: &BoaValue, ctx: &mut Context) -> JsValue {
    drain_v8_releases();
    match v.variant() {
        JsVariant::Null => JsValue::NULL,
        JsVariant::Undefined => JsValue::UNDEFINED,
        JsVariant::Boolean(b) => JsValue::from_bool(b),
        JsVariant::Integer32(i) => JsValue::from_f64(f64::from(i)),
        JsVariant::Float64(r) => JsValue::from_f64(r),
        JsVariant::String(s) => boa_str_to_v8(&s),
        JsVariant::Object(o) => boa_to_v8_object_value(&o, ctx),
        // Convert Boa symbols so `Symbol.for('react.element')` remains shared.
        JsVariant::Symbol(s) => boa_symbol_to_v8(&s, ctx).into(),
        _ => JsValue::UNDEFINED,
    }
}

// The Err arm of a reflected get: a pending exception only needs the strict/non-strict
// answer, so keep it out of the get trap's frame.
#[cold]
#[inline(never)]
fn getter_threw(e: JsValue, ctx: &mut Context) -> JsResult<BoaValue> {
    if boa_strict() {
        Err(boa_engine::JsError::from_opaque(v8_to_boa(e, ctx)))
    } else {
        Ok(BoaValue::undefined())
    }
}

fn v8_property_to_boa(
    value: JsValue,
    key: Option<&str>,
    receiver: (u64, &JsObject),
    ctx: &mut Context,
) -> BoaValue {
    v8_to_boa_classified(value, Some((key, receiver)), ctx)
}

fn property_key_to_v8(key: &PropertyKey, ctx: &mut Context) -> JsValue {
    match key {
        PropertyKey::Index(idx) => JsValue::from_f64(f64::from(idx.get())),
        PropertyKey::String(s) => boa_key_str_to_v8(s),
        PropertyKey::Symbol(sym) => boa_symbol_to_v8(sym, ctx).into(),
    }
}

const HOST_TAG_UNDEFINED: u32 = 0;
const HOST_TAG_NULL: u32 = 1;
const HOST_TAG_FALSE: u32 = 2;
const HOST_TAG_TRUE: u32 = 3;
const HOST_TAG_NAN: u32 = 4;
const HOST_TAG_STRING: u32 = 5;
const HOST_TAG_FUNCTION: u32 = 6;
const HOST_TAG_OBJECT: u32 = 7;
const HOST_TAG_SYMBOL: u32 = 8;
const HOST_TAG_OTHER: u32 = 9;
const HOST_TAG_WEAK_BOA: u32 = 10;
const HOST_TAG_OUR_V8: u32 = 11;
const HOST_TAG_FN_HANDLE: u32 = 12;
const HOST_TAG_CACHED_STR: u32 = 13;
const HOST_TAG_NOT_CALLABLE: u32 = 14;
const HOST_TAG_THROW: u32 = 15;
const HOST_SLOT_MISS_TAG: u32 = HOST_TAG_NOT_CALLABLE;
const HOST_SLOT_MISS_MAGIC: u64 = 0x5a17_0001;
const ARG_TAG_NUMBER: u32 = 4;
const ARG_SCRATCH_UTF16_VALID: u32 = 9;
const ARG_SCRATCH_ASCII: u32 = 10;
const ARG_SCRATCH_UTF16: u32 = 11;
const ARG_TAG_BOA_PROXY_SLOT: u32 = 12;
const ARG_TAG_V8_SLOT: u32 = 13;
const ARG_TAG_JSVAL: u32 = 14;
const ARG_TAG_CACHED_STR: u32 = 15;

#[inline]
fn host_slot_miss() -> bool {
    let (tag, handle) = load_host_ret_meta();
    tag == HOST_SLOT_MISS_TAG && handle == HOST_SLOT_MISS_MAGIC
}

#[inline(never)]
fn host_take_string(handle: u64) -> BoaValue {
    let new_id = (handle >> 16) as u32;
    let len_flag = handle & 0xffff;
    if len_flag == 0x4000 {
        return BoaValue::from(js_string!());
    }
    if len_flag & 0x8000 != 0 {
        let len = (len_flag & 0x7fff) as usize;
        if len <= 1024 {
            let s = utf16_buf_to_boa(len);
            if new_id > STR_ID_CAP && new_id <= STR_ID_TOTAL_CAP {
                register_v8_interned_string(new_id, &s);
            }
            return BoaValue::from(s);
        }
    } else if len_flag != 0 && len_flag <= BRIDGE_ASCII_MAX as u64 {
        let s = ascii_buf_to_boa(len_flag as usize, 0);
        if new_id > STR_ID_CAP && new_id <= STR_ID_TOTAL_CAP {
            register_v8_interned_string(new_id, &s);
        }
        return BoaValue::from(s);
    }
    let v = __ks_host_take_val();
    BoaValue::from(v8_string_to_boa(v.unchecked_ref::<js_sys::JsString>()))
}

#[cold]
#[inline(never)]
fn host_take_cached_string(id: u32) -> BoaValue {
    let v = __ks_v8_str_get(id);
    if v.is_string() {
        let s = v8_string_to_boa(v.unchecked_ref::<js_sys::JsString>());
        register_v8_interned_string(id, &s);
        return BoaValue::from(s);
    }
    BoaValue::undefined()
}

#[inline(never)]
fn host_take_symbol(ctx: &mut Context) -> BoaValue {
    let v = __ks_host_take_val();
    BoaValue::from(v8_symbol_to_boa(v.unchecked_into::<Symbol>(), ctx))
}

#[inline(never)]
fn host_take_plain_object(payload: u64, ctx: &mut Context) -> BoaValue {
    match payload {
        1 => {
            let v = __ks_host_take_val();
            bridge_v8_promise(v.unchecked_into::<Promise>(), ctx)
        }
        2 | 3 => {
            let handle = V8.with(|t| t.borrow_mut().insert(JsValue::UNDEFINED));
            let proxy = make_v8_proxy(handle, payload == 3, None, false, ctx);
            let weak = weak_boa_insert(&proxy);
            PIN_WEAK_BOA.with(|m| m.borrow_mut().insert(handle, weak));
            let v = __ks_v8_take_and_pin(handle as u32, weak as f64);
            V8.with(|t| t.borrow_mut().replace(handle, v));
            flush_boa_to_v8_leases();
            proxy.into()
        }
        _ => {
            let v = __ks_host_take_val();
            v8_plain_object_to_boa(v, true, ctx)
        }
    }
}

#[inline(never)]
fn host_take_other_object(ctx: &mut Context) -> BoaValue {
    let v = __ks_host_take_val();
    v8_object_to_boa(v, ctx)
}

#[inline(never)]
fn host_take_function(
    key: Option<&str>,
    recv: Option<(u64, &JsObject)>,
    ctx: &mut Context,
) -> BoaValue {
    let v = __ks_host_take_val();
    v8_function_to_boa(&v, recv.map(|r| (key, r)), ctx)
}

#[inline(never)]
fn host_take_our_v8(handle: u64) -> BoaValue {
    get_boa(handle)
        .map(Into::into)
        .unwrap_or_else(BoaValue::undefined)
}

#[inline(never)]
fn host_take_fn_handle(
    handle: u64,
    key: Option<&str>,
    recv: Option<(u64, &JsObject)>,
    ctx: &mut Context,
) -> BoaValue {
    if matches!(key, Some("constructor" | "DOMException")) {
        let v = __ks_host_take_val();
        return v8_function_to_boa(&v, recv.map(|r| (key, r)), ctx);
    }
    if let Some(fh) = validate_pinned_v8_fn(handle) {
        return v8_fn_to_boa_proxy_with_handle(fh, recv, ctx).into();
    }
    let v = __ks_host_take_val();
    v8_function_to_boa(&v, recv.map(|r| (key, r)), ctx)
}

#[inline(never)]
fn host_take_weak_boa(slot: u64, ctx: &mut Context) -> BoaValue {
    if let Some(o) = weak_boa_get(slot) {
        if CC_ACTIVE.with(Cell::get) {
            if let Some(n) = bridged_v8_handle(&o, ctx) {
                cc_touch_v8(n);
            }
        }
        return o.into();
    }
    let v = __ks_host_take_val();
    v8_plain_object_to_boa(v, true, ctx)
}

#[inline]
fn v8_host_ret(
    r: f64,
    key: Option<&JsString>,
    recv: Option<(u64, &JsObject)>,
    ctx: &mut Context,
) -> BoaValue {
    if !r.is_nan() {
        return BoaValue::from(r);
    }
    let (tag, handle) = load_host_ret_meta();
    match tag {
        HOST_TAG_UNDEFINED => BoaValue::undefined(),
        HOST_TAG_NULL => BoaValue::null(),
        HOST_TAG_FALSE => BoaValue::from(false),
        HOST_TAG_TRUE => BoaValue::from(true),
        HOST_TAG_CACHED_STR => {
            let id = handle as u32;
            if let Some(s) = cached_boa_string(id) {
                BoaValue::from(s)
            } else {
                host_take_cached_string(id)
            }
        }
        HOST_TAG_WEAK_BOA if !CC_ACTIVE.with(Cell::get) => {
            if let Some(o) = weak_boa_get(handle) {
                o.into()
            } else {
                host_take_weak_boa(handle, ctx)
            }
        }
        _ => decode_host_ret(tag, handle, key, recv, ctx),
    }
}

#[cold]
#[inline(never)]
fn decode_host_ret(
    tag: u32,
    handle: u64,
    key: Option<&JsString>,
    recv: Option<(u64, &JsObject)>,
    ctx: &mut Context,
) -> BoaValue {
    match tag {
        HOST_TAG_UNDEFINED => BoaValue::undefined(),
        HOST_TAG_NULL => BoaValue::null(),
        HOST_TAG_FALSE => BoaValue::from(false),
        HOST_TAG_TRUE => BoaValue::from(true),
        HOST_TAG_NAN => BoaValue::from(f64::NAN),
        HOST_TAG_STRING => host_take_string(handle),
        HOST_TAG_CACHED_STR => {
            let id = handle as u32;
            if let Some(s) = cached_boa_string(id) {
                BoaValue::from(s)
            } else {
                host_take_cached_string(id)
            }
        }
        HOST_TAG_FUNCTION => {
            let mut buf = [0u8; 24];
            let ascii = key.and_then(|k| short_ascii_key(k, &mut buf));
            host_take_function(ascii, recv, ctx)
        }
        HOST_TAG_OBJECT => host_take_plain_object(handle, ctx),
        HOST_TAG_SYMBOL => host_take_symbol(ctx),
        HOST_TAG_OTHER => host_take_other_object(ctx),
        HOST_TAG_WEAK_BOA => host_take_weak_boa(handle, ctx),
        HOST_TAG_OUR_V8 => host_take_our_v8(handle),
        HOST_TAG_FN_HANDLE => {
            let mut buf = [0u8; 24];
            let ascii = key.and_then(|k| short_ascii_key(k, &mut buf));
            host_take_fn_handle(handle, ascii, recv, ctx)
        }
        _ => BoaValue::undefined(),
    }
}

// A Boa object wrapper rides its slot scalar so JS resolves the live V8 proxy
// through the WeakRef slot table; cold mints pass the live JS value directly.
#[inline]
fn boa_proxy_slot_tagged(slot: u64, live: JsValue) -> (u32, f64, JsValue) {
    if slot <= u64::from(u32::MAX) && weak_available() {
        (ARG_TAG_BOA_PROXY_SLOT, slot as f64, JsValue::UNDEFINED)
    } else {
        (ARG_TAG_JSVAL, 0.0, live)
    }
}

#[inline(never)]
fn classify_boa_object(o: &JsObject, ctx: &mut Context) -> (u32, f64, JsValue, u64) {
    let is_proxy = o.is::<BoaProxy>();
    if is_proxy {
        if let Some(n) = bridged_v8_handle(o, ctx) {
            if let Some(slot) = fast_v8_slot(n) {
                return (ARG_TAG_V8_SLOT, f64::from(slot), JsValue::UNDEFINED, 0);
            }
            return (ARG_TAG_JSVAL, 0.0, get_v8(n), 0);
        }
    }
    if weak_available() {
        // A BoaProxy is not ordinary, so prehydrate never reads its pin; skip the pin map.
        if is_proxy {
            if let Some(slot) = boa_v8_slot_only(o, ctx) {
                if slot <= u64::from(u32::MAX) {
                    return (ARG_TAG_BOA_PROXY_SLOT, slot as f64, JsValue::UNDEFINED, 0);
                }
            }
        } else if let Some((slot, pin)) = boa_v8_slot_pin(o, ctx) {
            if slot <= u64::from(u32::MAX) {
                return (ARG_TAG_BOA_PROXY_SLOT, slot as f64, JsValue::UNDEFINED, pin);
            }
        }
    }
    if let Some((slot, live)) = boa_v8_lookup_slot(o, ctx) {
        let (tag, num, v8) = boa_proxy_slot_tagged(slot, live);
        return (tag, num, v8, 0);
    }
    let v8 = if o.is_callable() {
        boa_to_v8_callable(o, ctx)
    } else {
        boa_to_v8_object(o, ctx)
    };
    (ARG_TAG_JSVAL, 0.0, v8, 0)
}

#[inline(never)]
fn classify_boa_string(s: &JsString) -> (u32, f64, JsValue) {
    if let Some(id) = boa_string_intern_id(s) {
        return (ARG_TAG_CACHED_STR, f64::from(id), JsValue::UNDEFINED);
    }
    let v8 = boa_str_to_v8(s);
    if str_intern_has_room() && s.len() <= STR_INTERN_AUTO_MAX_LEN && str_seen_twice_rust(s) {
        if let Some(id) = intern_boa_string(s, v8.unchecked_ref::<js_sys::JsString>()) {
            return (ARG_TAG_CACHED_STR, f64::from(id), JsValue::UNDEFINED);
        }
    }
    (ARG_TAG_JSVAL, 0.0, v8)
}

#[inline(never)]
fn classify_boa_value_parts(value: &BoaValue, ctx: &mut Context) -> (u32, f64, JsValue, u64) {
    maybe_drain_v8_releases();
    match value.variant() {
        JsVariant::Null => (HOST_TAG_NULL, 0.0, JsValue::UNDEFINED, 0),
        JsVariant::Undefined => (HOST_TAG_UNDEFINED, 0.0, JsValue::UNDEFINED, 0),
        JsVariant::Boolean(b) => (
            if b { HOST_TAG_TRUE } else { HOST_TAG_FALSE },
            0.0,
            JsValue::UNDEFINED,
            0,
        ),
        JsVariant::Integer32(i) => (ARG_TAG_NUMBER, f64::from(i), JsValue::UNDEFINED, 0),
        JsVariant::Float64(r) => (ARG_TAG_NUMBER, r, JsValue::UNDEFINED, 0),
        JsVariant::String(s) => {
            let (tag, num, v8) = classify_boa_string(&s);
            (tag, num, v8, 0)
        }
        JsVariant::Symbol(s) => (ARG_TAG_JSVAL, 0.0, boa_symbol_to_v8(&s, ctx).into(), 0),
        JsVariant::Object(o) => classify_boa_object(&o, ctx),
        _ => (HOST_TAG_UNDEFINED, 0.0, JsValue::UNDEFINED, 0),
    }
}

#[inline]
fn classify_boa_value(value: &BoaValue, ctx: &mut Context) -> (u32, f64, JsValue) {
    let (tag, num, v8, _) = classify_boa_value_parts(value, ctx);
    if tag == ARG_TAG_BOA_PROXY_SLOT {
        return (ARG_TAG_JSVAL, 0.0, boa_to_v8(value, ctx));
    }
    (tag, num, v8)
}

#[inline]
fn encode_prehydrate_value(v: &BoaValue, flag: u32) -> Option<(u32, u32, u32)> {
    match v.variant() {
        JsVariant::Undefined => Some((flag, 0, 0)),
        JsVariant::Null => Some((1 | flag, 0, 0)),
        JsVariant::Boolean(false) => Some((2 | flag, 0, 0)),
        JsVariant::Boolean(true) => Some((3 | flag, 0, 0)),
        JsVariant::Integer32(n) => Some((flag | 6, n as u32, 0)),
        JsVariant::Float64(r) => {
            let bits = r.to_bits();
            Some((4 | flag, bits as u32, (bits >> 32) as u32))
        }
        JsVariant::String(s) => {
            let id = if let Some(id) = boa_string_intern_id(&s) {
                id
            } else if str_intern_has_room()
                && s.len() <= STR_INTERN_AUTO_MAX_LEN
                && str_seen_twice_rust(&s)
            {
                let v8 = boa_str_to_v8(&s);
                intern_boa_string(&s, v8.unchecked_ref::<js_sys::JsString>())?
            } else {
                return None;
            };
            Some((5 | flag, id, 0))
        }
        _ => None,
    }
}

// Address-keyed layout cache validated by shape version and GC sweep epoch.
const PREHYDRATE_LAYOUT_SLOTS: usize = 8;
const PREHYDRATE_LAYOUT_MAX: usize = PREHYDRATE_MAX_PROPS;

#[derive(Clone, Copy)]
struct PrehydrateProp {
    key_id: u32,
    slot: u32,
    writable: bool,
    enum_cfg: bool,
    key_hash: u64,
}

impl PrehydrateProp {
    const EMPTY: Self = Self {
        key_id: 0,
        slot: 0,
        writable: false,
        enum_cfg: false,
        key_hash: 0,
    };
}

struct PrehydrateLayout {
    shape_addr: usize,
    shape_ver: u32,
    epoch: u32,
    count: u8,
    props: [PrehydrateProp; PREHYDRATE_LAYOUT_MAX],
}

struct PrehydrateLayoutCache {
    slots: [Option<PrehydrateLayout>; PREHYDRATE_LAYOUT_SLOTS],
    next: usize,
}

impl PrehydrateLayoutCache {
    const fn new() -> Self {
        Self {
            slots: [const { None }; PREHYDRATE_LAYOUT_SLOTS],
            next: 0,
        }
    }
}

thread_local! {
    static PREHYDRATE_LAYOUT_CACHE: RefCell<PrehydrateLayoutCache> =
        const { RefCell::new(PrehydrateLayoutCache::new()) };
}

fn with_prehydrate_layout<R>(
    shape_addr: usize,
    shape_ver: u32,
    epoch: u32,
    f: impl FnOnce(&[PrehydrateProp], usize) -> R,
) -> Option<R> {
    PREHYDRATE_LAYOUT_CACHE.with(|cell| {
        let cache = cell.borrow();
        for slot in &cache.slots {
            let Some(layout) = slot else { continue };
            if layout.shape_addr == shape_addr
                && layout.shape_ver == shape_ver
                && layout.epoch == epoch
            {
                return Some(f(&layout.props, usize::from(layout.count)));
            }
        }
        None
    })
}

fn prehydrate_layout_store(layout: PrehydrateLayout) {
    PREHYDRATE_LAYOUT_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        let idx = cache.next & (PREHYDRATE_LAYOUT_SLOTS - 1);
        cache.next = cache.next.wrapping_add(1);
        cache.slots[idx] = Some(layout);
    });
}

fn prehydrate_buf_store(count: usize, pin: u64) {
    BRIDGE_PREHYDRATE[1].store(pin as u32, Ordering::Relaxed);
    BRIDGE_PREHYDRATE[2].store((pin >> 32) as u32, Ordering::Relaxed);
    BRIDGE_PREHYDRATE[3].store(0, Ordering::Relaxed);
    BRIDGE_PREHYDRATE[0].store(count as u32, Ordering::Relaxed);
}

#[inline(never)]
fn try_prehydrate_boa_arg(arg: &BoaValue, pin: u64, ctx: &mut Context) -> bool {
    if pin == 0 || BRIDGE_PREHYDRATE[0].load(Ordering::Relaxed) != 0 {
        return false;
    }
    let Some(object) = arg.as_object() else {
        return false;
    };
    if !object.is_ordinary() {
        return false;
    }
    let shape_id = object.ks_shape_id();
    let epoch = boa_engine::gc::sweep_epoch();
    if let Some((shape_addr, shape_ver)) = shape_id {
        enum Cached {
            Hit,
            NotEncodable,
            ShapeMismatch,
        }
        let cached = with_prehydrate_layout(shape_addr, shape_ver, epoch, |props, count| {
            let mut written = 0usize;
            for prop in &props[..count] {
                let Some(value) = object.ks_ic_get(shape_addr, shape_ver, prop.slot) else {
                    return Cached::ShapeMismatch;
                };
                let flag = (if prop.writable { 16 } else { 0 })
                    | (if prop.enum_cfg { 32 } else { 0 });
                let Some((word1, word2, word3)) = encode_prehydrate_value(&value, flag) else {
                    return Cached::NotEncodable;
                };
                let base = 4 + written * 4;
                BRIDGE_PREHYDRATE[base].store(prop.key_id, Ordering::Relaxed);
                BRIDGE_PREHYDRATE[base + 1].store(word1, Ordering::Relaxed);
                BRIDGE_PREHYDRATE[base + 2].store(word2, Ordering::Relaxed);
                BRIDGE_PREHYDRATE[base + 3].store(word3, Ordering::Relaxed);
                mark_leased_key_hash(prop.key_hash);
                written += 1;
            }
            if written != 0 {
                prehydrate_buf_store(written, pin);
                Cached::Hit
            } else {
                Cached::ShapeMismatch
            }
        });
        match cached {
            Some(Cached::Hit) => return true,
            Some(Cached::NotEncodable) => return false,
            _ => {}
        }
    }
    let object_proto = ctx.intrinsics().constructors().object().prototype();
    let proto_ok = object
        .prototype()
        .is_none_or(|proto| JsObject::equals(&proto, &object_proto));
    if !proto_ok {
        return false;
    }
    let mut count = 0usize;
    let Ok(keys) = object.own_property_keys(ctx) else {
        return false;
    };
    let mut props = [const { PrehydrateProp::EMPTY }; PREHYDRATE_LAYOUT_MAX];
    let mut cacheable = shape_id.is_some();
    for key in keys {
        let PropertyKey::String(key_js) = &key else {
            if matches!(key, PropertyKey::Symbol(_)) {
                continue;
            }
            return false;
        };
        if count >= PREHYDRATE_MAX_PROPS {
            return false;
        }
        let Some(key_id) = resolve_boa_key_id(key_js) else {
            return false;
        };
        let Some((slot_shape_addr, slot_shape_ver, slot, writable, value)) =
            object.ks_own_data_slot(&key)
        else {
            return false;
        };
        if shape_id != Some((slot_shape_addr, slot_shape_ver)) {
            cacheable = false;
        }
        let enum_cfg = object
            .try_borrow()
            .ok()
            .and_then(|o| o.properties().get(&key))
            .is_some_and(|d| d.enumerable() == Some(true) && d.configurable() == Some(true));
        let flag = (if writable { 16 } else { 0 }) | (if enum_cfg { 32 } else { 0 });
        let Some((word1, word2, word3)) = encode_prehydrate_value(&value, flag) else {
            return false;
        };
        let base = 4 + count * 4;
        BRIDGE_PREHYDRATE[base].store(key_id, Ordering::Relaxed);
        BRIDGE_PREHYDRATE[base + 1].store(word1, Ordering::Relaxed);
        BRIDGE_PREHYDRATE[base + 2].store(word2, Ordering::Relaxed);
        BRIDGE_PREHYDRATE[base + 3].store(word3, Ordering::Relaxed);
        let key_hash = leased_key_hash(key_js);
        mark_leased_key_hash(key_hash);
        props[count] = PrehydrateProp {
            key_id,
            slot,
            writable,
            enum_cfg,
            key_hash,
        };
        count += 1;
    }
    if count == 0 {
        return false;
    }
    if cacheable {
        if let Some((shape_addr, shape_ver)) = shape_id {
            prehydrate_layout_store(PrehydrateLayout {
                shape_addr,
                shape_ver,
                epoch,
                count: count as u8,
                props,
            });
        }
    }
    prehydrate_buf_store(count, pin);
    true
}

#[inline]
fn prehydrate_pin_cold(pin: u64) -> bool {
    if BRIDGE_PREHYDRATE[PREHYDRATE_COLD_COUNT_WORD].load(Ordering::Relaxed) == 0 {
        return false;
    }
    let lo = pin as u32;
    let hi = (pin >> 32) as u32;
    for i in 0..PREHYDRATE_COLD_SLOTS {
        let slot = PREHYDRATE_COLD_BASE + i * PREHYDRATE_COLD_STRIDE;
        if BRIDGE_PREHYDRATE[slot + 2].load(Ordering::Relaxed) != 0
            && BRIDGE_PREHYDRATE[slot].load(Ordering::Relaxed) == lo
            && BRIDGE_PREHYDRATE[slot + 1].load(Ordering::Relaxed) == hi
        {
            return true;
        }
    }
    false
}

#[inline(never)]
fn prehydrate_call_args(args: &[BoaValue], pins: &[u64], ctx: &mut Context) -> bool {
    let cold = BRIDGE_PREHYDRATE[PREHYDRATE_COLD_COUNT_WORD].load(Ordering::Relaxed) != 0;
    let warm = pins
        .iter()
        .any(|&pin| pin != 0 && (!cold || !prehydrate_pin_cold(pin)));
    if !warm || BRIDGE_PREHYDRATE[0].load(Ordering::Relaxed) != 0 {
        return false;
    }
    if lease_state() != 0 {
        flush_pending_and_bump_epoch_chaperoned(ctx);
    }
    if boa_state() & BOA_STATE_DIRTY != 0 {
        flush_boa_to_v8_leases();
    }
    for (arg, &pin) in args.iter().zip(pins.iter()) {
        if pin != 0 && (!cold || !prehydrate_pin_cold(pin)) && try_prehydrate_boa_arg(arg, pin, ctx)
        {
            return true;
        }
    }
    false
}

#[inline]
fn maybe_prehydrate_call_args(args: &[BoaValue], pins: &[u64], ctx: &mut Context) -> bool {
    if pins.iter().any(|&pin| pin != 0) {
        prehydrate_call_args(args, pins, ctx)
    } else {
        false
    }
}

// Primitive call arguments carry no pin and never need prehydration.
#[inline]
fn fast_plain_arg(value: &BoaValue) -> Option<(u32, f64)> {
    match value.variant() {
        JsVariant::Undefined => Some((HOST_TAG_UNDEFINED, 0.0)),
        JsVariant::Null => Some((HOST_TAG_NULL, 0.0)),
        JsVariant::Boolean(b) => Some((if b { HOST_TAG_TRUE } else { HOST_TAG_FALSE }, 0.0)),
        JsVariant::Integer32(n) => Some((ARG_TAG_NUMBER, f64::from(n))),
        JsVariant::Float64(n) => Some((ARG_TAG_NUMBER, n)),
        _ => None,
    }
}

#[inline(never)]
fn classify_js_value_for_call(v: JsValue) -> (u32, f64, JsValue) {
    if v.is_undefined() {
        return (HOST_TAG_UNDEFINED, 0.0, JsValue::UNDEFINED);
    }
    if v.is_null() {
        return (HOST_TAG_NULL, 0.0, JsValue::UNDEFINED);
    }
    if let Some(b) = v.as_bool() {
        return (
            if b { HOST_TAG_TRUE } else { HOST_TAG_FALSE },
            0.0,
            JsValue::UNDEFINED,
        );
    }
    if let Some(n) = v.as_f64() {
        return (ARG_TAG_NUMBER, n, JsValue::UNDEFINED);
    }
    (ARG_TAG_JSVAL, 0.0, v)
}

#[inline(never)]
fn classify_call_this(
    this_arg: &BoaValue,
    this_handle: Option<u64>,
    ctx: &mut Context,
) -> (u32, f64, JsValue) {
    if let Some(h) = this_handle {
        let direct = this_arg
            .with_object(|t| bridged_v8_handle_slots(t) == Some(h))
            .unwrap_or(true);
        if direct {
            if let Some(slot) = fast_v8_slot(h) {
                return (ARG_TAG_V8_SLOT, f64::from(slot), JsValue::UNDEFINED);
            }
        }
        let v = if direct {
            get_v8(h)
        } else {
            host_trap_call_inherited_this(this_arg, h, ctx)
        };
        return classify_js_value_for_call(v);
    } else if this_arg
        .with_object(|o| JsObject::equals(o, &ctx.global_object()))
        .unwrap_or(false)
    {
        return (ARG_TAG_JSVAL, 0.0, js_sys::global().into());
    } else {
        let (tag, num, v8, _) = classify_boa_value_parts(this_arg, ctx);
        return (tag, num, v8);
    }
}

#[inline]
fn scalar_call_tag(tag: u32) -> bool {
    tag <= ARG_TAG_NUMBER
        || tag == ARG_TAG_BOA_PROXY_SLOT
        || tag == ARG_TAG_V8_SLOT
        || tag == ARG_TAG_CACHED_STR
}

fn scratch_call_args(args: &[BoaValue]) -> Option<([u32; 5], [f64; 5])> {
    if args.is_empty() || args.len() > 5 {
        return None;
    }
    let mut tags = [0; 5];
    let mut nums = [0.0; 5];
    let mut offset = 0usize;
    for (i, arg) in args.iter().enumerate() {
        match arg.variant() {
            JsVariant::Undefined => tags[i] = HOST_TAG_UNDEFINED,
            JsVariant::Null => tags[i] = HOST_TAG_NULL,
            JsVariant::Boolean(b) => tags[i] = if b { HOST_TAG_TRUE } else { HOST_TAG_FALSE },
            JsVariant::Integer32(n) => {
                tags[i] = ARG_TAG_NUMBER;
                nums[i] = f64::from(n);
            }
            JsVariant::Float64(n) => {
                tags[i] = ARG_TAG_NUMBER;
                nums[i] = n;
            }
            JsVariant::String(s) => {
                if let Some(id) = boa_string_intern_id(&s) {
                    tags[i] = ARG_TAG_CACHED_STR;
                    nums[i] = f64::from(id);
                    continue;
                }
                if s.len() > PROP_LEASE_STRING_MAX {
                    return None;
                }
                let tag = match s.as_str().variant() {
                    JsStrVariant::Latin1(b) if b.is_ascii() => ARG_SCRATCH_ASCII,
                    JsStrVariant::Latin1(_) => ARG_SCRATCH_UTF16_VALID,
                    JsStrVariant::Utf16(u) if has_lone_surrogate(u) => ARG_SCRATCH_UTF16,
                    JsStrVariant::Utf16(_) => ARG_SCRATCH_UTF16_VALID,
                };
                let size = s.len() * if tag == ARG_SCRATCH_ASCII { 1 } else { 2 };
                if offset + size > BRIDGE_STR_BUF.len() * 4 {
                    return None;
                }
                tags[i] = tag;
                nums[i] = f64::from(((offset as u32) << 16) | s.len() as u32);
                offset = (offset + size + 3) & !3;
            }
            _ => return None,
        }
    }
    Some((tags, nums))
}

fn write_scratch_call_args(args: &[BoaValue], tags: &[u32; 5], nums: &mut [f64; 5]) {
    for (i, arg) in args.iter().enumerate() {
        if tags[i] == ARG_SCRATCH_UTF16_VALID
            || tags[i] == ARG_SCRATCH_ASCII
            || tags[i] == ARG_SCRATCH_UTF16
        {
            if let JsVariant::String(s) = arg.variant() {
                let (tag, len) = write_boa_string_buf(&s, (nums[i] as u32 >> 16) as usize);
                debug_assert_eq!(tag, tags[i]);
                debug_assert_eq!(len, nums[i] as u32 & 0xffff);
                if s.len() <= STR_INTERN_AUTO_MAX_LEN
                    && str_intern_has_room()
                    && boa_string_intern_id(&s).is_none()
                    && str_seen_twice_rust(&s)
                {
                    if let Some(new_id) = alloc_rust_str_id(&s) {
                        nums[i] = f64::from(new_id) * 4294967296.0 + nums[i];
                    }
                }
            }
        }
    }
}

fn classify_long_scalar_args(
    args: &[BoaValue],
    ctx: &mut Context,
) -> Option<(u32, [f64; 5], [u64; 5])> {
    let mut tags = 0;
    let mut nums = [0.0; 5];
    let mut pins = [0; 5];
    for (i, arg) in args.iter().enumerate() {
        let (tag, num, _, pin) = classify_boa_value_parts(arg, ctx);
        if !scalar_call_tag(tag) {
            return None;
        }
        tags |= tag << (4 * i);
        nums[i] = num;
        pins[i] = pin;
    }
    Some((tags, nums, pins))
}

// Hot imports report throws as NaN plus meta tag 15; drain the stashed V8 exception first.
#[inline(never)]
fn host_call_finish(r: f64, ctx: &mut Context) -> JsResult<BoaValue> {
    if !r.is_nan() {
        return Ok(BoaValue::from(r));
    }
    let (tag, handle) = load_host_ret_meta();
    if tag == HOST_TAG_THROW {
        let e = __ks_host_take_val();
        return Err(v8_error_to_boa(e, ctx));
    }
    let value = decode_host_ret(tag, handle, None, None, ctx);
    maybe_drain_v8_releases();
    Ok(value)
}

#[inline(never)]
fn host_call_finish_get(
    r: f64,
    key: Option<&JsString>,
    handle: u64,
    target: &JsObject,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    if r.is_nan() {
        let (tag, meta_handle) = load_host_ret_meta();
        if tag == HOST_TAG_THROW {
            let e = __ks_host_take_val();
            return getter_threw(e, ctx);
        }
        let value = decode_host_ret(tag, meta_handle, key, Some((handle, target)), ctx);
        maybe_drain_v8_releases();
        return Ok(value);
    }
    maybe_drain_v8_releases();
    Ok(BoaValue::from(r))
}

#[inline(never)]
fn host_trap_call_fused(
    fn_handle: u64,
    fn_slot: u32,
    this_handle: Option<u64>,
    this_arg: &BoaValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    if !args.is_empty() && args.len() <= 3 && args.iter().any(BoaValue::is_string) {
        if let Some((arg_tags, mut nums)) = scratch_call_args(args) {
            flush_dirty_boa_to_v8_if_any();
            let (this_tag, this_num, _this_v8) = classify_call_this(this_arg, this_handle, ctx);
            if scalar_call_tag(this_tag) {
                let mut tags = this_tag;
                for (i, &arg_tag) in arg_tags[..args.len()].iter().enumerate() {
                    tags |= arg_tag << (4 * (i + 1));
                }
                let r = with_v8(ctx, || {
                    // with_v8 may flush leases into this buffer before it invokes the closure.
                    write_scratch_call_args(args, &arg_tags, &mut nums);
                    match args.len() {
                        1 => __ks_v8_call_s1(fn_slot, tags, this_num, nums[0]),
                        2 => __ks_v8_call_s2(fn_slot, tags, this_num, nums[0], nums[1]),
                        3 => __ks_v8_call_s3(fn_slot, tags, this_num, nums[0], nums[1], nums[2]),
                        _ => unreachable!("scratch arguments require one to three arguments"),
                    }
                });
                if r.is_nan() && host_slot_miss() {
                    return host_trap_call_fallback(fn_handle, this_handle, this_arg, args, ctx);
                }
                return host_call_finish(r, ctx);
            }
        }
    }
    let (this_tag, this_num, this_v8) = classify_call_this(this_arg, this_handle, ctx);
    let r = match args {
        [] => {
            if scalar_call_tag(this_tag) {
                with_v8(ctx, || __ks_v8_call_s0(fn_slot, this_tag, this_num))
            } else {
                with_v8(ctx, || __ks_v8_call0(fn_slot, this_tag, this_num, &this_v8))
            }
        }
        [a0] => {
            let (t0, n0, v0, p0) = match fast_plain_arg(a0) {
                Some((t, n)) => (t, n, JsValue::UNDEFINED, 0),
                None => classify_boa_value_parts(a0, ctx),
            };
            let tags = this_tag | (t0 << 4);
            if scalar_call_tag(this_tag) && scalar_call_tag(t0) {
                let prehydrated = p0 != 0 && prehydrate_call_args(args, &[p0], ctx);
                let r = with_v8(ctx, || __ks_v8_call_s1(fn_slot, tags, this_num, n0));
                if prehydrated {
                    clear_prehydrate();
                }
                r
            } else {
                if this_tag == ARG_TAG_BOA_PROXY_SLOT || t0 == ARG_TAG_BOA_PROXY_SLOT {
                    return host_trap_call_fallback(fn_handle, this_handle, this_arg, args, ctx);
                }
                with_v8(ctx, || {
                    __ks_v8_call1(fn_slot, tags, this_num, &this_v8, n0, &v0)
                })
            }
        }
        [a0, a1] => {
            let (t0, n0, v0, p0) = match fast_plain_arg(a0) {
                Some((t, n)) => (t, n, JsValue::UNDEFINED, 0),
                None => classify_boa_value_parts(a0, ctx),
            };
            let (t1, n1, v1, p1) = match fast_plain_arg(a1) {
                Some((t, n)) => (t, n, JsValue::UNDEFINED, 0),
                None => classify_boa_value_parts(a1, ctx),
            };
            let tags = this_tag | (t0 << 4) | (t1 << 8);
            if scalar_call_tag(this_tag) && scalar_call_tag(t0) && scalar_call_tag(t1) {
                let prehydrated =
                    (p0 != 0 || p1 != 0) && prehydrate_call_args(args, &[p0, p1], ctx);
                let r = with_v8(ctx, || __ks_v8_call_s2(fn_slot, tags, this_num, n0, n1));
                if prehydrated {
                    clear_prehydrate();
                }
                r
            } else {
                if this_tag == ARG_TAG_BOA_PROXY_SLOT
                    || t0 == ARG_TAG_BOA_PROXY_SLOT
                    || t1 == ARG_TAG_BOA_PROXY_SLOT
                {
                    return host_trap_call_fallback(fn_handle, this_handle, this_arg, args, ctx);
                }
                with_v8(ctx, || {
                    __ks_v8_call2(fn_slot, tags, this_num, &this_v8, n0, &v0, n1, &v1)
                })
            }
        }
        [a0, a1, a2] => {
            let (t0, n0, v0, p0) = match fast_plain_arg(a0) {
                Some((t, n)) => (t, n, JsValue::UNDEFINED, 0),
                None => classify_boa_value_parts(a0, ctx),
            };
            let (t1, n1, v1, p1) = match fast_plain_arg(a1) {
                Some((t, n)) => (t, n, JsValue::UNDEFINED, 0),
                None => classify_boa_value_parts(a1, ctx),
            };
            let (t2, n2, v2, p2) = match fast_plain_arg(a2) {
                Some((t, n)) => (t, n, JsValue::UNDEFINED, 0),
                None => classify_boa_value_parts(a2, ctx),
            };
            let tags = this_tag | (t0 << 4) | (t1 << 8) | (t2 << 12);
            let all_scalar = scalar_call_tag(this_tag)
                && scalar_call_tag(t0)
                && scalar_call_tag(t1)
                && scalar_call_tag(t2);
            if all_scalar {
                let prehydrated = (p0 != 0 || p1 != 0 || p2 != 0)
                    && prehydrate_call_args(args, &[p0, p1, p2], ctx);
                let r = with_v8(ctx, || __ks_v8_call_s3(fn_slot, tags, this_num, n0, n1, n2));
                if prehydrated {
                    clear_prehydrate();
                }
                r
            } else {
                if this_tag == ARG_TAG_BOA_PROXY_SLOT
                    || t0 == ARG_TAG_BOA_PROXY_SLOT
                    || t1 == ARG_TAG_BOA_PROXY_SLOT
                    || t2 == ARG_TAG_BOA_PROXY_SLOT
                {
                    return host_trap_call_fallback(fn_handle, this_handle, this_arg, args, ctx);
                }
                with_v8(ctx, || {
                    __ks_v8_call3(fn_slot, tags, this_num, &this_v8, n0, &v0, n1, &v1, n2, &v2)
                })
            }
        }
        _ => unreachable!("caller checked args.len() <= 3"),
    };
    if r.is_nan() && host_slot_miss() {
        return host_trap_call_fallback(fn_handle, this_handle, this_arg, args, ctx);
    }
    host_call_finish(r, ctx)
}

#[inline]
fn try_lazy_ta_named_read(lazy_id: u32, key_js: &JsString) -> Option<BoaValue> {
    if key_js.len() == 6 && key_js == &js_string!("length") {
        return super::index_lease::try_lazy_ta_length(lazy_id);
    }
    if key_js.len() == 10 && key_js == &js_string!("byteLength") {
        return super::index_lease::try_lazy_ta_byte_length(lazy_id);
    }
    None
}

fn lazy_ta_same_receiver(lazy_id: u32, receiver: &BoaValue) -> bool {
    receiver
        .with_object(|r| bridged_lazy_ta_id(r) == Some(lazy_id))
        .unwrap_or(false)
}

fn try_lazy_ta_get_trap(
    target: &JsObject,
    key: &PropertyKey,
    receiver: &BoaValue,
) -> Option<BoaValue> {
    let lazy_id = lazy_ta_id_slots(target)?;
    if !lazy_ta_same_receiver(lazy_id, receiver) {
        return None;
    }
    match key {
        PropertyKey::Index(idx) => super::index_lease::try_lazy_ta_get(lazy_id, idx.get()),
        PropertyKey::String(key_js) => try_lazy_ta_named_read(lazy_id, key_js),
        PropertyKey::Symbol(_) => None,
    }
}

fn try_lazy_ta_set_index_trap(
    target: &JsObject,
    idx: u32,
    value: &BoaValue,
    receiver: &BoaValue,
) -> bool {
    let Some(lazy_id) = lazy_ta_id_slots(target) else {
        return false;
    };
    if !lazy_ta_same_receiver(lazy_id, receiver) {
        return false;
    }
    let Some(n) = value.as_number() else {
        return false;
    };
    super::index_lease::try_lazy_ta_set(lazy_id, idx, n)
}

fn host_trap_get(
    target: &JsObject,
    key: &PropertyKey,
    receiver: &BoaValue,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    if let Some(v) = try_lazy_ta_get_trap(target, key, receiver) {
        return Ok(v);
    }
    if let PropertyKey::String(key_js) = key {
        if let Some(lazy_id) = lazy_v8_id_slots(target) {
            let same_receiver = receiver
                .with_object(|r| bridged_lazy_v8_id(r) == Some(lazy_id))
                .unwrap_or(false);
            if same_receiver {
                if let Some(key_id) = resolve_boa_key_id(key_js) {
                    if let Some(v) = lazy_v8_try_get(lazy_id, key_id) {
                        return Ok(v);
                    }
                }
            }
        }
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(BoaValue::undefined());
    };
    match key {
        PropertyKey::Index(idx) => host_trap_get_index(target, idx.get(), receiver, handle, ctx),
        PropertyKey::Symbol(sym) => host_trap_get_symbol(target, sym, receiver, handle, ctx),
        PropertyKey::String(key_js) => {
            // boa→blitz DOM short-circuit: whitelisted reads on branded node proxies answer
            // inside the wasm (dom_fastpath.rs); None falls through to the crossing below.
            if dom_fastpath::has_brands() {
                let mut ascii_buf = [0u8; 24];
                if let Some(fast_key) = short_ascii_key(key_js, &mut ascii_buf) {
                    if let Some(fast) = try_dom_fast_get(handle, fast_key, target, ctx) {
                        return Ok(fast);
                    }
                }
            }
            let recv = inheriting_receiver_for_target(Some(receiver), target, handle, ctx);
            if recv.is_none() {
                let direct_receiver = receiver_is_direct_target(receiver, target);
                let is_length = key_js.len() == 6 && key_js == &js_string!("length");
                let is_byte_length = key_js.len() == 10 && key_js == &js_string!("byteLength");
                let key_id = if is_length || is_byte_length {
                    None
                } else {
                    resolve_boa_key_id(key_js)
                };
                let mut checked_lease = false;
                if !is_length && !is_byte_length {
                    if let (Some(slot), Some(key_id)) = (lease_slot(handle), key_id) {
                        checked_lease = true;
                        if let Some(v) = prop_lease_read_hit(slot, key_id, handle, target, ctx) {
                            return Ok(v);
                        }
                    }
                }
                if let Some(slot) = fast_v8_slot(handle) {
                    if is_length {
                        if let Some(value) = super::index_lease::try_index_length(slot) {
                            return Ok(value);
                        }
                        if !target.is_callable() && !index_churn_should_skip(handle) {
                            if let Some(value) = super::index_lease::try_probe_typed_len_props(
                                handle, slot, false, ctx,
                            ) {
                                return Ok(value);
                            }
                        }
                    } else if is_byte_length {
                        if let Some(value) = super::index_lease::try_index_byte_length(slot) {
                            return Ok(value);
                        }
                        if !target.is_callable() {
                            if let Some(value) = super::index_lease::try_probe_typed_len_props(
                                handle, slot, true, ctx,
                            ) {
                                return Ok(value);
                            }
                        }
                    }
                    let key_id = if is_length || is_byte_length {
                        resolve_boa_key_id(key_js)
                    } else {
                        key_id
                    };
                    if let Some(key_id) = key_id {
                        if !checked_lease {
                            if let Some(v) = prop_lease_read_hit(slot, key_id, handle, target, ctx)
                            {
                                return Ok(v);
                            }
                        }
                        if direct_receiver {
                            if let Some(v) =
                                prop_lease_try_negative(slot, key_id, key_js, handle, target, ctx)?
                            {
                                return Ok(v);
                            }
                        }
                        if let Some(v) =
                            prop_lease_fill(slot, key_id, Some(key_js), handle, target, true, ctx)?
                        {
                            return Ok(v);
                        }
                        let r = with_v8(ctx, || __ks_v8_get_id(slot, key_id));
                        return host_call_finish_get(r, Some(key_js), handle, target, ctx);
                    }
                }
            }
            let v8 = get_v8(handle);
            let v8_prop = boa_key_str_to_v8(key_js);
            let mut ascii_buf = [0u8; 24];
            let ascii = short_ascii_key(key_js, &mut ascii_buf);
            match with_v8(ctx, || reflect_get(&v8, &v8_prop, recv.as_ref())) {
                Ok(res) => Ok(v8_property_to_boa(res, ascii, (handle, target), ctx)),
                Err(e) => getter_threw(e, ctx),
            }
        }
    }
}

// This hook never crosses to V8 or allocates a Boa object while Boa borrows the proxy.
fn host_trap_get_named_pure(
    target: &JsObject,
    key: &JsString,
    cached_key_id: &Cell<u32>,
) -> Option<BoaValue> {
    let key_id = cached_key_id.get();
    if key_id == 0 {
        return None;
    }
    if let Some(lazy_id) = lazy_v8_id_slots(target) {
        return lazy_v8_try_get(lazy_id, key_id);
    }
    if !value_leases_live() {
        return None;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    if dom_fastpath::has_brands() || (key.len() == 6 && key == &js_string!("length")) {
        return None;
    }
    let slot = lease_slot(read_v8_handle_slots(target)?)?;
    // A matching epoch implies value leases are live: invalidation always bumps it.
    PROP_LEASES.with(|table| {
        table
            .with_hit(slot, key_id, epoch, |entry, attrs, proto_epoch| {
                if PropLeaseTable::attrs_inherited_of(attrs) {
                    let meta = PropLeaseTable::attrs_meta_of(attrs);
                    let current = BOA_TO_V8_PROTO_EPOCH.with(Cell::get);
                    if current == 0 || proto_epoch != current {
                        return None;
                    }
                    let key_gen = if meta != 0 {
                        table.inherited_key_gen(meta)
                    } else {
                        0
                    };
                    if key_gen != proto_key_gen(key_id) {
                        return None;
                    }
                }
                match PropLeaseTable::attrs_tag_of(attrs) {
                    LV_UNDEF => Some(BoaValue::undefined()),
                    LV_NULL => Some(BoaValue::null()),
                    LV_FALSE => Some(BoaValue::from(false)),
                    LV_TRUE => Some(BoaValue::from(true)),
                    LV_NUM => Some(BoaValue::from(f64::from_bits(entry.bits()))),
                    LV_STR => cached_boa_string(entry.bits() as u32).map(BoaValue::from),
                    LV_BOA_STR => boa_lease_string_get(attrs as u32).map(BoaValue::from),
                    LV_OBJ => {
                        if CC_ACTIVE.with(Cell::get) || V8_RELEASE_PENDING.with(Cell::get) {
                            return None;
                        }
                        weak_boa_get(entry.bits()).map(|o| o.into())
                    }
                    _ => None,
                }
            })
            .flatten()
    })
}

// Active host property lease read for pure numeric loops; no V8 call or allocation.
#[inline(never)]
fn host_trap_read_prop_lease(target: &JsObject, key: &JsString) -> Option<HostPropLeaseVal> {
    if V8_RELEASE_PENDING.with(Cell::get)
        || !value_leases_live()
        || dom_fastpath::has_brands()
        || (key.len() == 6 && key == &js_string!("length"))
    {
        return None;
    }
    let key_id = lookup_boa_key_id(key)?;
    let slot = lease_slot(read_v8_handle_slots(target)?)?;
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    let idx = PROP_LEASES.with(|cell| cell.borrow().resolve_entry_idx(slot, key_id, epoch))?;
    let (tag, bits, flags) =
        PROP_LEASES.with(|cell| cell.borrow().read_entry_at(idx, slot, key_id, epoch))?;
    if flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) != 0 {
        return None;
    }
    match tag {
        LV_NUM => Some(HostPropLeaseVal::Number {
            val: f64::from_bits(bits),
            writable: flags & PROP_FLAG_WRITABLE != 0,
            lease_key: (slot, key_id, idx),
        }),
        LV_TRUE => Some(HostPropLeaseVal::Bool(true)),
        LV_FALSE => Some(HostPropLeaseVal::Bool(false)),
        LV_STR => {
            let string = cached_boa_string(bits as u32)?;
            Some(HostPropLeaseVal::StrLen(u32::try_from(string.len()).ok()?))
        }
        LV_BOA_STR => {
            let aux = PROP_LEASES
                .with(|cell| cell.borrow().read_entry_aux_at(idx, slot, key_id, epoch))?;
            let string = boa_lease_string_get(aux)?;
            Some(HostPropLeaseVal::StrLen(u32::try_from(string.len()).ok()?))
        }
        LV_OBJ => {
            if CC_ACTIVE.with(Cell::get) || V8_RELEASE_PENDING.with(Cell::get) {
                return None;
            }
            weak_boa_get(bits).map(HostPropLeaseVal::Object)
        }
        _ => None,
    }
}

// Writes one final numeric property lease back after a pure numeric loop.
#[inline(never)]
fn host_trap_write_prop_lease_num(v8_slot: u32, key_id: u32, entry_idx: usize, val: f64) -> bool {
    if V8_RELEASE_PENDING.with(Cell::get) {
        return false;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return false;
    }
    let written = PROP_LEASES.with(|cell| {
        cell.borrow()
            .write_num_at(entry_idx, v8_slot, key_id, epoch, val)
    });
    if written {
        boa_lease_mark_dirty();
        bump_proto_key_gen(key_id);
    }
    written
}

// Named direct `[[Get]]`: the bytecode receiver is the proxy itself, so no inherited
// receiver test or `PropertyKey` clone is needed; the key id rides in the caller's IC.
#[inline(never)]
fn host_trap_get_named_direct(
    target: &JsObject,
    key_js: &JsString,
    cached_key_id: &Cell<u32>,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let raw = read_v8_handle_raw_slots(target);
    if let Some(raw) = raw {
        if raw & LAZY_TA_HANDLE_BIT != 0 {
            let lazy_id = (raw & !LAZY_TA_HANDLE_BIT) as u32;
            if let Some(v) = try_lazy_ta_named_read(lazy_id, key_js) {
                return Ok(v);
            }
        } else if raw & LAZY_V8_HANDLE_BIT != 0 {
            let lazy_id = (raw & !LAZY_V8_HANDLE_BIT) as u32;
            let mut key_id = cached_key_id.get();
            if key_id == 0 {
                if let Some(id) = resolve_boa_key_id(key_js) {
                    cached_key_id.set(id);
                    key_id = id;
                }
            }
            if key_id != 0 {
                if let Some(v) = lazy_v8_try_get(lazy_id, key_id) {
                    return Ok(v);
                }
            }
        }
    }
    let handle = match raw {
        Some(raw) if raw & LAZY_ANY_HANDLE_MASK == 0 => raw,
        _ => match read_v8_handle(target, ctx) {
            Some(handle) => handle,
            None => return Ok(BoaValue::undefined()),
        },
    };
    if dom_fastpath::has_brands() {
        let mut ascii_buf = [0u8; 24];
        if let Some(fast_key) = short_ascii_key(key_js, &mut ascii_buf) {
            if let Some(fast) = try_dom_fast_get(handle, fast_key, target, ctx) {
                return Ok(fast);
            }
        }
    }
    let mut key_id = cached_key_id.get();
    if key_id == 0 {
        if let Some(id) = resolve_boa_key_id(key_js) {
            cached_key_id.set(id);
            key_id = id;
        }
    }
    let (is_length, is_byte_length) = if key_id != 0 {
        let (length_id, byte_length_id) = special_len_key_ids();
        (key_id == length_id, key_id == byte_length_id)
    } else {
        (
            key_js.len() == 6 && key_js == &js_string!("length"),
            key_js.len() == 10 && key_js == &js_string!("byteLength"),
        )
    };
    let mut checked_lease = false;
    if key_id != 0 && !is_length && !is_byte_length {
        if let Some(slot) = lease_slot(handle) {
            checked_lease = true;
            if let Some(v) = prop_lease_try_negative(slot, key_id, key_js, handle, target, ctx)? {
                return Ok(v);
            }
            if let Some(v) = prop_lease_read_hit(slot, key_id, handle, target, ctx) {
                return Ok(v);
            }
        }
    }
    if let Some(slot) = fast_v8_slot(handle) {
        if is_length {
            if let Some(value) = super::index_lease::try_index_length(slot) {
                return Ok(value);
            }
            if !target.is_callable() && !index_churn_should_skip(handle) {
                if let Some(value) =
                    super::index_lease::try_probe_typed_len_props(handle, slot, false, ctx)
                {
                    return Ok(value);
                }
            }
        } else if is_byte_length {
            if let Some(value) = super::index_lease::try_index_byte_length(slot) {
                return Ok(value);
            }
            if !target.is_callable() {
                if let Some(value) =
                    super::index_lease::try_probe_typed_len_props(handle, slot, true, ctx)
                {
                    return Ok(value);
                }
            }
        }
        if key_id != 0 {
            if !checked_lease {
                if let Some(v) = prop_lease_read_hit(slot, key_id, handle, target, ctx) {
                    return Ok(v);
                }
                if let Some(v) = prop_lease_try_negative(slot, key_id, key_js, handle, target, ctx)?
                {
                    return Ok(v);
                }
            }
            if !is_length
                && !is_byte_length
                && v8_known_plan_key(key_id, 1)
                && !v8_plan_state_is_rejected(slot, key_id, 1)
            {
                if let Some(res) =
                    try_exec_v8_scalar_plan(slot, key_id, 1, handle, target, &[], ctx)
                {
                    return res;
                }
            }
            if let Some(v) = prop_lease_fill(slot, key_id, Some(key_js), handle, target, true, ctx)?
            {
                return Ok(v);
            }
            let r = with_v8(ctx, || __ks_v8_get_id(slot, key_id));
            return host_call_finish_get(r, Some(key_js), handle, target, ctx);
        }
    }
    let v8 = get_v8(handle);
    let v8_prop = boa_key_str_to_v8(key_js);
    let mut ascii_buf = [0u8; 24];
    let ascii = short_ascii_key(key_js, &mut ascii_buf);
    match with_v8(ctx, || reflect_get(&v8, &v8_prop, None)) {
        Ok(res) => Ok(v8_property_to_boa(res, ascii, (handle, target), ctx)),
        Err(e) => getter_threw(e, ctx),
    }
}

// The get trap's DOM gate: only a whitelisted key on a branded node reaches the fast path.
// The brand verdict is read here so a handle already known not to be a node never enters.
// Out of line: the key whitelist's match and the op dispatch (`try_fast_get`) would
// otherwise sit in every get trap's frame.
#[inline(never)]
fn try_dom_fast_get(
    handle: u64,
    key: &str,
    target: &JsObject,
    ctx: &mut Context,
) -> Option<BoaValue> {
    if !dom_fastpath::is_fast_key(key) {
        return None;
    }
    let verdict = dom_fastpath::brand_verdict(handle);
    if verdict.is_some_and(|nid| nid < 0) {
        return None;
    }
    dom_fastpath::try_fast_get(verdict, handle, key, target, ctx)
}

#[derive(Clone, Copy)]
struct IndexChurn {
    handle: u64,
    hits: u8,
    skips: u8,
}

const INDEX_CHURN_SLOTS: usize = 64;
const INDEX_CHURN_SKIP_MAX: u8 = 127;

thread_local! {
    static INDEX_CHURN: RefCell<[IndexChurn; INDEX_CHURN_SLOTS]> =
        const { RefCell::new([IndexChurn { handle: 0, hits: 0, skips: 0 }; INDEX_CHURN_SLOTS]) };
}

// A V8 getter between element reads invalidates the snapshot after one hit; skip re-snapshotting
// that slot for a bounded stretch so single-use reads go straight to the direct getter.
fn index_churn_should_skip(handle: u64) -> bool {
    INDEX_CHURN.with(|cell| {
        let mut table = cell.borrow_mut();
        let e = &mut table[(handle as usize) & (INDEX_CHURN_SLOTS - 1)];
        if e.handle != handle || e.hits != 1 {
            return false;
        }
        if e.skips >= INDEX_CHURN_SKIP_MAX {
            e.hits = 0;
            e.skips = 0;
            return false;
        }
        e.skips += 1;
        true
    })
}

fn index_churn_note(handle: u64, fresh: bool) {
    INDEX_CHURN.with(|cell| {
        let mut table = cell.borrow_mut();
        let e = &mut table[(handle as usize) & (INDEX_CHURN_SLOTS - 1)];
        if fresh || e.handle != handle {
            e.handle = handle;
            e.hits = 1;
            e.skips = 0;
        } else if e.hits < 2 {
            e.hits += 1;
        }
    });
}

// Index reads include dense arrays and typed arrays, so this keeps the string arm's frame
// small without marking the fused path cold.
#[inline(never)]
fn host_trap_get_index(
    target: &JsObject,
    idx: u32,
    receiver: &BoaValue,
    handle: u64,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let recv = inheriting_receiver_for_target(Some(receiver), target, handle, ctx);
    if recv.is_none() {
        if let Some(slot) = fast_v8_slot(handle) {
            let live = index_leases_live();
            if !(!live && index_churn_should_skip(handle)) {
                if let Some(v) = super::index_lease::try_index_get(slot, idx, ctx) {
                    index_churn_note(handle, !live);
                    return Ok(v);
                }
            }
            let r = with_v8(ctx, || __ks_v8_get_idx(slot, idx));
            return host_call_finish_get(r, None, handle, target, ctx);
        }
    }
    let v8 = get_v8(handle);
    let v8_idx = JsValue::from_f64(f64::from(idx));
    match with_v8(ctx, || reflect_get(&v8, &v8_idx, recv.as_ref())) {
        Ok(res) => Ok(v8_property_to_boa(res, None, (handle, target), ctx)),
        Err(e) => getter_threw(e, ctx),
    }
}

/// Direct indexed `[[Get]]` hook: reads the target handle and joins `host_trap_get_index`.
#[inline(never)]
fn host_trap_get_index_direct(
    target: &JsObject,
    idx: u32,
    receiver: &BoaValue,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    if let Some(lazy_id) = lazy_ta_id_slots(target) {
        if lazy_ta_same_receiver(lazy_id, receiver) {
            if let Some(v) = super::index_lease::try_lazy_ta_get(lazy_id, idx) {
                return Ok(v);
            }
        }
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(BoaValue::undefined());
    };
    host_trap_get_index(target, idx, receiver, handle, ctx)
}

// Symbol reads are rare next to named properties and carry enough bridging to keep them
// out of the string arm's frame.
#[cold]
#[inline(never)]
fn host_trap_get_symbol(
    target: &JsObject,
    sym: &JsSymbol,
    receiver: &BoaValue,
    handle: u64,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let v8sym = boa_symbol_to_v8(sym, ctx);
    let recv = inheriting_receiver_for_target(Some(receiver), target, handle, ctx);
    let v8 = get_v8(handle);
    match with_v8(ctx, || reflect_get(&v8, v8sym.as_ref(), recv.as_ref())) {
        Ok(res) => Ok(v8_property_to_boa(res, None, (handle, target), ctx)),
        Err(e) => getter_threw(e, ctx),
    }
}

fn receiver_is_direct_target(receiver: &BoaValue, target: &JsObject) -> bool {
    receiver
        .with_object(|recv| {
            recv.downcast_ref::<BoaProxy>().is_some_and(|proxy| {
                proxy
                    .target_and_handler_ref()
                    .is_some_and(|(recv_target, recv_handler)| {
                        JsObject::equals(recv_target, target) && recv_handler.is::<HostProxyTraps>()
                    })
            })
        })
        .unwrap_or(false)
}

// A V8 getter found through a boa object's prototype chain runs with that object as `this`,
// as OrdinaryGet passes the receiver; a direct read keeps the two-argument form.
#[inline]
fn inheriting_receiver_for_target(
    recv: Option<&BoaValue>,
    target: &JsObject,
    handle: u64,
    ctx: &mut Context,
) -> Option<JsValue> {
    let is_direct = recv?.with_object(|recv| {
        recv.downcast_ref::<BoaProxy>().is_some_and(|proxy| {
            proxy
                .target_and_handler_ref()
                .is_some_and(|(recv_target, recv_handler)| {
                    JsObject::equals(recv_target, target) && recv_handler.is::<HostProxyTraps>()
                })
        })
    })?;
    if is_direct {
        return None;
    }
    let recv = recv?.as_object()?;
    inheriting_receiver(&recv, handle, ctx)
}

// The V8 receiver for a V8 property of `handle` that `recv` inherits. A boa object inherits it
// through its boa chain. A bridged V8 object (an instance V8 built for a boa subclass) inherits
// it through its V8 chain, which a boa `super` lookup skips by starting at the home object.
// Kept out of line: the V8 `is_prototype_of` excursion must not widen the get trap's frame.
#[cold]
#[inline(never)]
fn inheriting_receiver(recv: &JsObject, handle: u64, ctx: &mut Context) -> Option<JsValue> {
    if receives_through(recv, handle, ctx) {
        return Some(boa_to_v8(&recv.clone().into(), ctx));
    }
    let own = bridged_v8_handle(recv, ctx).filter(|&own| own != handle)?;
    let holder = get_v8(handle);
    if !holder.is_object() && !holder.is_function() {
        return None;
    }
    let holder: Object = holder.unchecked_into();
    let recv = get_v8(own);
    with_v8(ctx, || holder.is_prototype_of(&recv)).then_some(recv)
}

// The direct case for a target without a native-data slot: `this` IS the object proxy the
// method was read from, so the receiver is the pin itself. The caller already read the slots
// and missed, so only the cold `__ks_h` [[Get]] is left; `inheriting_receiver` answers None
// here anyway (it rejects a Proxy), so this read keeps the call trap out of the cold path.
#[cold]
#[inline(never)]
fn is_direct_bridged_receiver(recv: &JsObject, handle: u64, ctx: &mut Context) -> bool {
    let Some(proxy) = recv.downcast_ref::<BoaProxy>() else {
        return false;
    };
    let Some((target, handler)) = proxy.target_and_handler_ref() else {
        return false;
    };
    if !handler.is::<HostProxyTraps>() {
        return false;
    }
    // The cold [[Get]] can run page code, so it takes its own target handle first.
    let target = target.clone();
    drop(proxy);
    read_v8_handle_slow(&target, ctx) == Some(handle)
}

fn reflect_get(
    target: &JsValue,
    key: &JsValue,
    recv: Option<&JsValue>,
) -> Result<JsValue, JsValue> {
    match recv {
        Some(recv) => reflect_get_with_receiver(target, key, recv),
        None => Reflect::get(target, key),
    }
}

// [[GetPrototypeOf]] answers from V8, so a walk up a bridged chain (a sanitizer's getter
// lookup on Element.prototype, isPrototypeOf) sees the real one. V8 intrinsic prototypes map to
// boa's own, so plain objects and arrays keep Object.prototype and Array.prototype.
#[inline(never)]
fn host_trap_get_prototype_of(target: &JsObject, ctx: &mut Context) -> JsResult<JsPrototype> {
    // The Proxy invariant pins a non-extensible target's answer to its own prototype.
    if !target.is_extensible(ctx)? {
        return Ok(target.prototype().clone());
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(target.prototype().clone());
    };
    let v8 = get_v8(handle);
    // Not dyn_ref: its instanceof check rejects an object with a null prototype.
    if !v8.is_object() {
        return Ok(target.prototype().clone());
    }
    if let Some(slot) = fast_v8_slot(handle) {
        if let Some(cached) = proto_cache_lookup(slot) {
            return Ok(cached);
        }
        let (r, mut ran) = with_v8_flag(ctx, || __ks_v8_get_proto(slot));
        if r.is_nan() {
            if let Some(e) = host_throw_stashed() {
                ran = true;
                if ran {
                    invalidate_value_leases();
                    invalidate_proto_cache();
                }
                return Err(JsError::from_opaque(v8_to_boa(e, ctx)));
            }
            let (tag, _) = load_host_ret_meta();
            let raw = if tag == HOST_TAG_OTHER || tag == HOST_TAG_OBJECT {
                Some(__ks_host_take_val())
            } else {
                None
            };
            if ran {
                invalidate_value_leases();
                invalidate_proto_cache();
            }
            let Some(raw) = raw.filter(|v| !v.is_null() && !v.is_undefined()) else {
                if !ran {
                    proto_cache_record(slot, None);
                }
                return Ok(None);
            };
            // Not v8_to_boa: its Promise probe costs a crossing, and a prototype is not a
            // promise to bridge. v8_plain_object_to_boa still maps intrinsic prototypes to
            // boa's own objects before minting a proxy.
            let p = v8_node_to_boa(raw, ctx).as_object();
            if let Some(obj) = p.as_ref().filter(|_| !ran) {
                proto_cache_record(slot, Some(obj));
            }
            return Ok(p);
        }
        // Non-NaN return means the bridge sentinel is absent; treat as own.
        if ran {
            invalidate_value_leases();
            invalidate_proto_cache();
        }
        return Ok(target.prototype().clone());
    }
    let obj: js_sys::Object = v8.unchecked_into();
    let proto: wasm_bindgen::JsValue =
        match with_v8(ctx, || js_sys::Reflect::get_prototype_of(&obj)) {
            Ok(p) => p.into(),
            Err(e) => return Err(JsError::from_opaque(v8_to_boa(e, ctx))),
        };
    if proto.is_null() {
        return Ok(None);
    }
    if let Some(p) = boa_intrinsic_prototype_for(&proto, ctx) {
        return Ok(Some(p));
    }
    Ok(v8_node_to_boa(proto, ctx).as_object())
}

// Identity lookup against the snapshot taken at v8_intrinsics(): no V8 excursion, so no
// arm_v8_ran() revalidation of the DOM fast path, and no page getter on a property read.
fn boa_intrinsic_prototype_for(proto: &wasm_bindgen::JsValue, ctx: &Context) -> Option<JsObject> {
    let index = weakmap_get_u64(&v8_intrinsics().by_proto, proto.unchecked_ref::<Object>())?;
    boa_intrinsic_prototype(INTRINSIC_CTOR_NAMES.get(index as usize)?, ctx)
}

fn property_key_v8_id(key: &PropertyKey) -> Option<u32> {
    match key {
        PropertyKey::String(s) => resolve_boa_key_id(s),
        PropertyKey::Index(i) => resolve_boa_key_id(&JsString::from(i.get())),
        PropertyKey::Symbol(_) => None,
    }
}

fn host_trap_has(target: &JsObject, key: &PropertyKey, ctx: &mut Context) -> JsResult<bool> {
    HAS_TRAP_SEEN.with(|c| c.set(true));
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(false);
    };
    let key_id = property_key_v8_id(key);
    if let Some(key_id) = key_id {
        if let Some(slot) = lease_slot(handle) {
            if let Some((present, _)) = has_lease_lookup(slot, key_id) {
                return Ok(present);
            }
        }
    }
    if let Some(slot) = fast_v8_slot(handle) {
        if let Some(key_id) = key_id {
            let (r, ran) = with_v8_flag(ctx, || __ks_v8_has_id(slot, key_id));
            if r.is_nan() {
                if let Some(e) = host_throw_stashed() {
                    invalidate_value_leases();
                    invalidate_proto_cache();
                    return Err(JsError::from_opaque(v8_to_boa(e, ctx)));
                }
                return Ok(false);
            }
            let present = r != 0.0;
            if ran {
                invalidate_value_leases();
                invalidate_proto_cache();
            } else {
                has_lease_record(slot, key_id, present, false);
            }
            return Ok(present);
        }
    }
    let v8key = property_key_to_v8(key, ctx);
    let v8 = get_v8(handle);
    Ok(with_v8(ctx, || Reflect::has(&v8, &v8key)).unwrap_or(false))
}

// Pure Boa->V8 `instanceof`: both operands have V8 slots, and the JS helper reports
// whether any user code ran so pure prototype walks keep Boa's value leases alive.
fn host_trap_instance_of(
    rhs_target: &JsObject,
    lhs: &BoaValue,
    ctx: &mut Context,
) -> JsResult<Option<bool>> {
    let Some(lhs_obj) = lhs.as_object() else {
        return Ok(None);
    };
    let Some(lhs_handle) = bridged_v8_handle_slots(&lhs_obj) else {
        return Ok(None);
    };
    let Some(lhs_slot) = fast_v8_slot(lhs_handle) else {
        return Ok(None);
    };
    let Some(rhs_handle) = read_v8_handle_slots(rhs_target) else {
        return Ok(None);
    };
    let Some(rhs_slot) = fast_v8_slot(rhs_handle) else {
        return Ok(None);
    };
    let proto_epoch = BOA_TO_V8_PROTO_EPOCH.with(Cell::get);
    if proto_epoch != 0 && boa_state() & BOA_STATE_PROTO != 0 {
        if let Some(hit) = instanceof_cache_lookup(lhs_slot, rhs_slot, proto_epoch) {
            return Ok(Some(hit));
        }
    }
    let (r, ran) = with_v8_flag(ctx, || __ks_v8_instanceof(lhs_slot, rhs_slot));
    if r.is_nan() {
        if let Some(e) = host_throw_stashed() {
            invalidate_value_leases();
            invalidate_proto_cache();
            return Err(JsError::from_opaque(v8_to_boa(e, ctx)));
        }
        return Ok(None);
    }
    let result = r != 0.0;
    if ran {
        invalidate_value_leases();
        invalidate_proto_cache();
    } else {
        let pe_after = BOA_TO_V8_PROTO_EPOCH.with(Cell::get);
        if pe_after != 0 {
            instanceof_cache_record(lhs_slot, rhs_slot, pe_after, result);
            mark_proto_cache_live();
        }
    }
    Ok(Some(result))
}

// The helper's fixed-arity bound calls. The caller borrows the helper in place, so a bridged
// call clones no externref slot for it.
#[inline(never)]
fn helper_call(
    helper: &BridgeHelper,
    func: &Function,
    this_v8: &JsValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Result<JsValue, JsValue> {
    match args {
        [] => with_v8(ctx, || helper.call0(func, this_v8)),
        [a0] => {
            let a0 = boa_to_v8(a0, ctx);
            with_v8(ctx, || helper.call1(func, this_v8, &a0))
        }
        [a0, a1] => {
            let a0 = boa_to_v8(a0, ctx);
            let a1 = boa_to_v8(a1, ctx);
            with_v8(ctx, || helper.call2(func, this_v8, &a0, &a1))
        }
        [a0, a1, a2] => {
            let a0 = boa_to_v8(a0, ctx);
            let a1 = boa_to_v8(a1, ctx);
            let a2 = boa_to_v8(a2, ctx);
            with_v8(ctx, || helper.call3(func, this_v8, &a0, &a1, &a2))
        }
        _ => unreachable!("caller checked args.len() <= 3"),
    }
}

// The unbound form: a long argument list, or an isolate whose helper never loaded.
#[cold]
#[inline(never)]
fn reflect_apply_call(
    func: &Function,
    this_v8: &JsValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Result<JsValue, JsValue> {
    let out = Array::new();
    for arg in args {
        out.push(&boa_to_v8(arg, ctx));
    }
    with_v8(ctx, || Reflect::apply(func, this_v8, &out))
}

// A method proxy's non-direct `this`: either an inherited V8 receiver or the bound one. Out
// of line so the call trap keeps only the direct receiver check inline.
#[cold]
#[inline(never)]
fn host_trap_call_inherited_this(this_arg: &BoaValue, h: u64, ctx: &mut Context) -> JsValue {
    match this_arg.as_object() {
        Some(t) if !is_direct_bridged_receiver(&t, h, ctx) => {
            inheriting_receiver(&t, h, ctx).unwrap_or_else(|| get_v8(h))
        }
        _ => get_v8(h),
    }
}

// An unbound function proxy's `this`: V8's global for the boa global, else the converted
// argument. Kept off the bound-method path's frame.
#[cold]
#[inline(never)]
fn host_trap_call_unbound_this(this_arg: &BoaValue, ctx: &mut Context) -> JsValue {
    if this_arg
        .with_object(|o| JsObject::equals(o, &ctx.global_object()))
        .unwrap_or(false)
    {
        js_sys::global().into()
    } else {
        boa_to_v8(this_arg, ctx)
    }
}

#[inline(never)]
fn host_trap_call_this(
    this_arg: &BoaValue,
    this_handle: Option<u64>,
    ctx: &mut Context,
) -> JsValue {
    match this_handle {
        // Methods stay bound to the object they were read from, keeping their identity; a boa
        // object that inherited one through it is still the receiver when it is `this`.
        Some(h) => {
            let direct = this_arg
                .with_object(|t| bridged_v8_handle_slots(t) == Some(h))
                .unwrap_or(true);
            if direct {
                get_v8(h)
            } else {
                host_trap_call_inherited_this(this_arg, h, ctx)
            }
        }
        None => host_trap_call_unbound_this(this_arg, ctx),
    }
}

#[inline(never)]
fn host_trap_call_invoke(
    func: &Function,
    this_v8: &JsValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Result<JsValue, JsValue> {
    if args.len() <= 3 {
        match with_bridge_helper(|helper| helper_call(helper, func, this_v8, args, ctx)) {
            Some(res) => res,
            None => reflect_apply_call(func, this_v8, args, ctx),
        }
    } else {
        reflect_apply_call(func, this_v8, args, ctx)
    }
}

fn host_trap_call(
    target: &JsObject,
    this_arg: &BoaValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    flush_dirty_boa_to_v8_if_any();
    let Some((fn_handle, this_handle)) = read_v8_call_handles(target, ctx) else {
        return Ok(BoaValue::undefined());
    };
    if args.len() <= 3 {
        if let Some(fn_slot) = fast_v8_slot(fn_handle) {
            return host_trap_call_fused(fn_handle, fn_slot, this_handle, this_arg, args, ctx);
        }
    }
    if (4..=5).contains(&args.len()) {
        if let Some(fn_slot) = fast_v8_slot(fn_handle) {
            let (this_tag, this_num, _) = classify_call_this(this_arg, this_handle, ctx);
            if scalar_call_tag(this_tag) {
                if args.iter().any(BoaValue::is_string) {
                    if let Some((arg_tags, mut nums)) = scratch_call_args(args) {
                        let mut tags = this_tag;
                        for (i, &arg_tag) in arg_tags[..args.len()].iter().enumerate() {
                            tags |= arg_tag << (4 * (i + 1));
                        }
                        let r = with_v8(ctx, || {
                            write_scratch_call_args(args, &arg_tags, &mut nums);
                            if args.len() == 4 {
                                __ks_v8_call_s4(
                                    fn_slot, tags, this_num, nums[0], nums[1], nums[2], nums[3],
                                )
                            } else {
                                __ks_v8_call_s5(
                                    fn_slot, tags, this_num, nums[0], nums[1], nums[2], nums[3],
                                    nums[4],
                                )
                            }
                        });
                        if r.is_nan() && host_slot_miss() {
                            return host_trap_call_fallback(
                                fn_handle,
                                this_handle,
                                this_arg,
                                args,
                                ctx,
                            );
                        }
                        return host_call_finish(r, ctx);
                    }
                }
                if let Some((arg_tags, nums, pins)) = classify_long_scalar_args(args, ctx) {
                    let tags = this_tag | (arg_tags << 4);
                    let prehydrated = maybe_prehydrate_call_args(args, &pins[..args.len()], ctx);
                    let r = with_v8(ctx, || {
                        if args.len() == 4 {
                            __ks_v8_call_s4(
                                fn_slot, tags, this_num, nums[0], nums[1], nums[2], nums[3],
                            )
                        } else {
                            __ks_v8_call_s5(
                                fn_slot, tags, this_num, nums[0], nums[1], nums[2], nums[3],
                                nums[4],
                            )
                        }
                    });
                    if prehydrated {
                        clear_prehydrate();
                    }
                    if r.is_nan() && host_slot_miss() {
                        return host_trap_call_fallback(
                            fn_handle,
                            this_handle,
                            this_arg,
                            args,
                            ctx,
                        );
                    }
                    return host_call_finish(r, ctx);
                }
            }
        }
    }
    host_trap_call_fallback(fn_handle, this_handle, this_arg, args, ctx)
}

#[cold]
#[inline(never)]
fn host_trap_call_fallback(
    fn_handle: u64,
    this_handle: Option<u64>,
    this_arg: &BoaValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let this_v8 = host_trap_call_this(this_arg, this_handle, ctx);
    let func: Function = get_v8(fn_handle).unchecked_into();
    let res = host_trap_call_invoke(&func, &this_v8, args, ctx);
    match res {
        Ok(res) => Ok(v8_to_boa(res, ctx)),
        Err(e) => Err(v8_error_to_boa(e, ctx)),
    }
}

#[cold]
#[inline(never)]
fn not_callable_error() -> JsError {
    JsNativeError::typ().with_message("not a function").into()
}

#[inline(never)]
fn finish_host_call_method(r: f64, ctx: &mut Context) -> JsResult<BoaValue> {
    if r.is_nan() {
        let (tag, _) = load_host_ret_meta();
        if tag == HOST_TAG_THROW {
            return Err(v8_error_to_boa(__ks_host_take_val(), ctx));
        }
        if tag == HOST_TAG_NOT_CALLABLE {
            return Err(not_callable_error());
        }
    }
    let value = v8_host_ret(r, None, None, ctx);
    maybe_drain_v8_releases();
    Ok(value)
}

#[inline]
fn finish_host_call_method_result(
    r: f64,
    handle: u64,
    key_js: &JsString,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    if !r.is_nan() {
        maybe_drain_v8_releases();
        return Ok(BoaValue::new(r));
    }
    let (tag, meta_handle) = load_host_ret_meta();
    let value = match tag {
        HOST_TAG_THROW => return Err(v8_error_to_boa(__ks_host_take_val(), ctx)),
        HOST_TAG_NOT_CALLABLE if meta_handle == HOST_SLOT_MISS_MAGIC => {
            return host_trap_call_method_general(handle, key_js, args, ctx);
        }
        HOST_TAG_NOT_CALLABLE => return Err(not_callable_error()),
        HOST_TAG_UNDEFINED => BoaValue::undefined(),
        HOST_TAG_NULL => BoaValue::null(),
        HOST_TAG_FALSE => BoaValue::from(false),
        HOST_TAG_TRUE => BoaValue::from(true),
        HOST_TAG_CACHED_STR => {
            let id = meta_handle as u32;
            cached_boa_string(id)
                .map(BoaValue::from)
                .unwrap_or_else(|| host_take_cached_string(id))
        }
        HOST_TAG_WEAK_BOA if !CC_ACTIVE.with(Cell::get) => weak_boa_get(meta_handle)
            .map(Into::into)
            .unwrap_or_else(|| host_take_weak_boa(meta_handle, ctx)),
        _ => decode_host_ret(tag, meta_handle, None, None, ctx),
    };
    maybe_drain_v8_releases();
    Ok(value)
}

#[inline(never)]
fn host_trap_call_method_general(
    handle: u64,
    key_js: &JsString,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    flush_dirty_boa_to_v8_if_any();
    let v8 = get_v8(handle);
    if !v8.is_object() && !v8.is_function() {
        return Err(not_callable_error());
    }
    let v8_key = boa_key_str_to_v8(key_js);
    let method = match with_v8(ctx, || Reflect::get(&v8, &v8_key)) {
        Ok(method) => method,
        Err(e) => return Err(JsError::from_opaque(v8_to_boa(e, ctx))),
    };
    if !method.is_function() {
        return Err(not_callable_error());
    }
    let func: Function = method.unchecked_into();
    match host_trap_call_invoke(&func, &v8, args, ctx) {
        Ok(res) => Ok(v8_to_boa(res, ctx)),
        Err(e) => Err(v8_error_to_boa(e, ctx)),
    }
}

#[inline]
fn is_ta_subarray_key(key_js: &JsString) -> bool {
    key_js.len() == 8 && key_js == &js_string!("subarray")
}

#[inline]
fn is_ta_set_key(key_js: &JsString) -> bool {
    key_js.len() == 3 && key_js == &js_string!("set")
}

#[inline(never)]
fn host_trap_call_method_eligible(target: &JsObject, key: &PropertyKey, ctx: &mut Context) -> bool {
    let PropertyKey::String(key_js) = key else {
        return false;
    };
    if lazy_ta_id_slots(target).is_some() && (is_ta_subarray_key(key_js) || is_ta_set_key(key_js)) {
        return true;
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return false;
    };
    if !dom_fastpath::has_brands() {
        return true;
    }
    let mut ascii_buf = [0u8; 24];
    if let Some(ascii) = short_ascii_key(key_js, &mut ascii_buf) {
        if dom_fastpath::is_fast_key(ascii)
            && !dom_fastpath::brand_verdict(handle).is_some_and(|nid| nid < 0)
        {
            return false;
        }
    }
    true
}

#[inline(never)]
fn host_trap_call_method_named_eligible(
    target: &JsObject,
    key_js: &JsString,
    ctx: &mut Context,
) -> bool {
    let has_lazy_ta = lazy_ta_id_slots(target).is_some();
    if !dom_fastpath::has_brands() {
        return read_v8_handle_slots(target).is_some()
            || lazy_v8_id_slots(target).is_some()
            || has_lazy_ta
            || read_v8_handle_slow(target, ctx).is_some();
    }
    if has_lazy_ta && (is_ta_subarray_key(key_js) || is_ta_set_key(key_js)) {
        return true;
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return false;
    };
    let mut ascii_buf = [0u8; 24];
    if let Some(ascii) = short_ascii_key(key_js, &mut ascii_buf) {
        if dom_fastpath::is_fast_key(ascii)
            && !dom_fastpath::brand_verdict(handle).is_some_and(|nid| nid < 0)
        {
            return false;
        }
    }
    true
}

fn ta_subarray_args(args: &[BoaValue]) -> Option<(f64, f64, u32)> {
    match args {
        [a0] => {
            let (tag, n) = fast_plain_arg(a0)?;
            if tag != ARG_TAG_NUMBER {
                return None;
            }
            Some((n, 0.0, 0u32))
        }
        [a0, a1] => {
            let (tag0, n0) = fast_plain_arg(a0)?;
            let (tag1, n1) = fast_plain_arg(a1)?;
            if tag0 != ARG_TAG_NUMBER || tag1 != ARG_TAG_NUMBER {
                return None;
            }
            Some((n0, n1, 1u32))
        }
        _ => None,
    }
}

// Builds a lazy subarray proxy; None means fall back to the V8 subarray crossing.
#[cold]
#[inline(never)]
fn make_lazy_ta_from_prepared(
    prepared: (u32, u8, u32, u16, u16, bool),
    parent_target: &JsObject,
    ctx: &mut Context,
) -> Option<JsResult<BoaValue>> {
    let (parent_slot, kind, buf_id, elem_offset, len, pristine_set) = prepared;
    let lazy_id = super::index_lease::lazy_ta_insert(
        parent_slot,
        kind,
        buf_id,
        elem_offset,
        len,
        pristine_set,
    )?;
    let proxy = make_lazy_ta_proxy(lazy_id, parent_target, ctx);
    let weak = weak_boa_insert(&proxy);
    if !super::index_lease::lazy_ta_set_weak(lazy_id, weak) {
        let _ = WEAK_BOA.with(|t| t.borrow_mut().release(weak));
        let _ = super::index_lease::lazy_ta_remove(lazy_id);
        return None;
    }
    Some(Ok(proxy.into()))
}

#[inline(never)]
fn try_host_ta_subarray(
    parent_target: &JsObject,
    slot: u32,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Option<JsResult<BoaValue>> {
    let (n0, n1, has_end) = ta_subarray_args(args)?;
    let mut prepared = super::index_lease::try_prepare_lazy_subarray(slot, n0, n1, has_end != 0);
    if prepared.is_none() && super::index_lease::try_ensure_typed_snapshot_for_subarray(slot, ctx) {
        prepared = super::index_lease::try_prepare_lazy_subarray(slot, n0, n1, has_end != 0);
    }
    if let Some(prepared) = prepared {
        if let Some(res) = make_lazy_ta_from_prepared(prepared, parent_target, ctx) {
            return Some(res);
        }
    }
    let buf_id = super::index_lease::try_typed_slot_buf_id(slot)?;
    let pre_handle = V8.with(|t| t.borrow_mut().reserve());
    let pre_weak = WEAK_BOA.with(|t| t.borrow_mut().reserve());
    let pre_slot = pre_handle as u32;
    let pre_weak_f = pre_weak as f64;
    BRIDGE_RET_META[V8_CONSTRUCT_WORD].store(0, Ordering::Relaxed);
    let (v, outcome, kind_len) = with_v8_lease(ctx, || {
        if super::index_lease::has_dirty_buf_id(buf_id) {
            super::index_lease::flush_and_drop_buf_id(buf_id, Some(slot));
        }
        let v = __ks_v8_ta_subarray(slot, n0, n1, has_end, pre_slot, pre_weak_f);
        let outcome = BRIDGE_RET_META[V8_CONSTRUCT_WORD].load(Ordering::Relaxed);
        let kind_len = ret_meta_load(V8_INDEX_META_WORD);
        (v, outcome, kind_len)
    });
    match outcome {
        1 => {
            if !V8.with(|t| t.borrow_mut().fill(pre_handle, v)) {
                cancel_construct_reservation(pre_handle, pre_weak);
                return Some(Err(trap_construct_error("subarray: pin reservation lost")));
            }
            let proxy = make_v8_proxy(pre_handle, false, None, false, ctx);
            let weak = proxy.downgrade();
            if !WEAK_BOA.with(|t| t.borrow_mut().fill(pre_weak, weak)) {
                WEAK_BOA.with(|t| {
                    t.borrow_mut().cancel(pre_weak);
                });
                release_v8_value(pre_handle);
                return Some(Err(trap_construct_error("subarray: weak reservation lost")));
            }
            maybe_drain_v8_releases();
            PIN_WEAK_BOA.with(|m| m.borrow_mut().insert(pre_handle, pre_weak));
            super::index_lease::record_packed_typed_snapshot(pre_slot, kind_len, buf_id);
            Some(Ok(proxy.into()))
        }
        2 => {
            cancel_construct_reservation(pre_handle, pre_weak);
            None
        }
        3 => {
            let err = __ks_host_take_val();
            cancel_construct_reservation(pre_handle, pre_weak);
            flush_dirty_boa_to_v8_before_invalidate();
            invalidate_value_leases();
            invalidate_proto_cache();
            Some(Err(v8_error_to_boa(err, ctx)))
        }
        _ => {
            cancel_construct_reservation(pre_handle, pre_weak);
            None
        }
    }
}

#[inline(never)]
fn try_host_ta_set_from(
    dst_view: super::index_lease::TypedSetView,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Option<JsResult<BoaValue>> {
    let (has_offset, offset) = match args {
        [_] => (0u32, 0.0f64),
        [_, a1] => {
            let (tag, n) = fast_plain_arg(a1)?;
            if tag != ARG_TAG_NUMBER {
                return None;
            }
            (1u32, n)
        }
        _ => return None,
    };
    let src_obj = args[0].as_object()?;
    let src_view = match bridged_lazy_ta_id(&src_obj) {
        Some(lazy_id) => super::index_lease::TypedSetView::Lazy(lazy_id),
        None => {
            let src_handle = bridged_v8_handle_slots(&src_obj)?;
            let src_slot = fast_v8_slot(src_handle)?;
            super::index_lease::TypedSetView::Slot(src_slot)
        }
    };
    if super::index_lease::try_local_typed_set_any(dst_view, src_view, offset, has_offset) {
        return Some(Ok(BoaValue::undefined()));
    }
    let super::index_lease::TypedSetView::Slot(slot) = dst_view else {
        return None;
    };
    let super::index_lease::TypedSetView::Slot(src_slot) = src_view else {
        return None;
    };
    let dst_buf_id = super::index_lease::try_typed_slot_buf_id(slot)?;
    let src_buf_id = super::index_lease::try_typed_slot_buf_id(src_slot)?;
    let (res, kind_len) = with_v8_lease(ctx, || {
        if super::index_lease::has_dirty_buf_id(dst_buf_id) {
            super::index_lease::flush_and_drop_buf_id(dst_buf_id, None);
        }
        if src_buf_id != dst_buf_id && super::index_lease::has_dirty_buf_id(src_buf_id) {
            super::index_lease::flush_and_drop_buf_id(src_buf_id, Some(src_slot));
        }
        let res = __ks_v8_ta_set(slot, src_slot, offset, has_offset);
        let kind_len = ret_meta_load(V8_INDEX_META_WORD);
        (res, kind_len)
    });
    match res {
        1 => {
            super::index_lease::drop_buf_id_data(dst_buf_id, None);
            super::index_lease::record_packed_typed_snapshot(slot, kind_len, dst_buf_id);
            Some(Ok(BoaValue::undefined()))
        }
        2 => None,
        3 => {
            let err = __ks_host_take_val();
            flush_dirty_boa_to_v8_before_invalidate();
            invalidate_value_leases();
            invalidate_proto_cache();
            Some(Err(v8_error_to_boa(err, ctx)))
        }
        _ => None,
    }
}

#[inline(never)]
fn try_host_ta_set(slot: u32, args: &[BoaValue], ctx: &mut Context) -> Option<JsResult<BoaValue>> {
    try_host_ta_set_from(super::index_lease::TypedSetView::Slot(slot), args, ctx)
}

// Lazy TA method fast path: subarray and set stay in Rust without a V8 crossing.
#[inline(never)]
fn host_trap_call_method_lazy_ta(
    lazy_id: u32,
    parent_target: &JsObject,
    key_js: &JsString,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Option<JsResult<BoaValue>> {
    if is_ta_subarray_key(key_js) {
        let (n0, n1, has_end) = ta_subarray_args(args)?;
        let prepared =
            super::index_lease::try_prepare_lazy_subarray_view(lazy_id, n0, n1, has_end != 0)?;
        return make_lazy_ta_from_prepared(prepared, parent_target, ctx);
    }
    if !is_ta_set_key(key_js) {
        return None;
    }
    try_host_ta_set_from(super::index_lease::TypedSetView::Lazy(lazy_id), args, ctx)
}

#[inline(never)]
fn host_trap_call_method_id(
    target: &JsObject,
    handle: u64,
    key_js: &JsString,
    slot: u32,
    key_id: u32,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    if index_leases_live() {
        if is_ta_subarray_key(key_js) {
            if let Some(res) = try_host_ta_subarray(target, slot, args, ctx) {
                return res;
            }
        } else if is_ta_set_key(key_js) {
            if let Some(res) = try_host_ta_set(slot, args, ctx) {
                return res;
            }
        }
    }
    if !args.is_empty() && args.len() <= 3 && args.iter().any(BoaValue::is_string) {
        let fast_r = match args {
            [a0] => a0
                .as_string()
                .and_then(|s| boa_string_intern_id(&s))
                .map(|id| {
                    with_v8(ctx, || {
                        __ks_v8_call_method_s1(slot, key_id, ARG_TAG_CACHED_STR, f64::from(id))
                    })
                }),
            [a0, a1] => {
                let id0 = a0.as_string().and_then(|s| boa_string_intern_id(&s));
                let second = if let Some(id0) = id0 {
                    if let Some((tag, n1)) =
                        fast_plain_arg(a1).filter(|(tag, _)| *tag == ARG_TAG_NUMBER)
                    {
                        Some((id0, tag, n1))
                    } else {
                        a1.as_string()
                            .and_then(|s| boa_string_intern_id(&s))
                            .map(|id1| (id0, ARG_TAG_CACHED_STR, f64::from(id1)))
                    }
                } else {
                    None
                };
                second.map(|(id0, t1, n1)| {
                    let tags = ARG_TAG_CACHED_STR | (t1 << 4);
                    with_v8(ctx, || {
                        __ks_v8_call_method_s2(slot, key_id, tags, f64::from(id0), n1)
                    })
                })
            }
            [a0, a1, a2] => {
                let first = fast_plain_arg(a0).filter(|(tag, _)| *tag == ARG_TAG_NUMBER);
                let second = fast_plain_arg(a1).filter(|(tag, _)| *tag == ARG_TAG_NUMBER);
                let id2 = a2.as_string().and_then(|s| boa_string_intern_id(&s));
                match (first, second, id2) {
                    (Some((_, n0)), Some((_, n1)), Some(id2)) => {
                        let tags =
                            ARG_TAG_NUMBER | (ARG_TAG_NUMBER << 4) | (ARG_TAG_CACHED_STR << 8);
                        Some(with_v8(ctx, || {
                            __ks_v8_call_method_s3(slot, key_id, tags, n0, n1, f64::from(id2))
                        }))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some(r) = fast_r {
            return finish_host_call_method_result(r, handle, key_js, args, ctx);
        }
        if let Some((tags, mut nums)) = scratch_call_args(args) {
            let r = with_v8(ctx, || {
                // with_v8 may flush leases into this buffer before it invokes the closure.
                write_scratch_call_args(args, &tags, &mut nums);
                match args.len() {
                    1 => __ks_v8_call_method_s1(slot, key_id, tags[0], nums[0]),
                    2 => __ks_v8_call_method_s2(
                        slot,
                        key_id,
                        tags[0] | (tags[1] << 4),
                        nums[0],
                        nums[1],
                    ),
                    3 => __ks_v8_call_method_s3(
                        slot,
                        key_id,
                        tags[0] | (tags[1] << 4) | (tags[2] << 8),
                        nums[0],
                        nums[1],
                        nums[2],
                    ),
                    _ => unreachable!("scratch arguments require one to three arguments"),
                }
            });
            return finish_host_call_method_result(r, handle, key_js, args, ctx);
        }
    }
    flush_dirty_boa_to_v8_before_invalidate();
    let r = match args {
        [] => with_v8(ctx, || __ks_v8_call_method0(slot, key_id)),
        [a0] => {
            if let Some((t0, n0)) = fast_plain_arg(a0) {
                with_v8(ctx, || __ks_v8_call_method_s1(slot, key_id, t0, n0))
            } else {
                let (t0, n0, v0, p0) = classify_boa_value_parts(a0, ctx);
                if scalar_call_tag(t0) {
                    let prehydrated = maybe_prehydrate_call_args(args, &[p0], ctx);
                    let r = with_v8(ctx, || __ks_v8_call_method_s1(slot, key_id, t0, n0));
                    if prehydrated {
                        clear_prehydrate();
                    }
                    r
                } else {
                    with_v8(ctx, || __ks_v8_call_method1(slot, key_id, t0, n0, &v0))
                }
            }
        }
        [a0, a1] => {
            if let (Some((t0, n0)), Some((t1, n1))) = (fast_plain_arg(a0), fast_plain_arg(a1)) {
                let tags = t0 | (t1 << 4);
                with_v8(ctx, || __ks_v8_call_method_s2(slot, key_id, tags, n0, n1))
            } else {
                let (t0, n0, v0, p0) = classify_boa_value_parts(a0, ctx);
                let (t1, n1, v1, p1) = classify_boa_value_parts(a1, ctx);
                if scalar_call_tag(t0) && scalar_call_tag(t1) {
                    let tags = t0 | (t1 << 4);
                    let prehydrated = maybe_prehydrate_call_args(args, &[p0, p1], ctx);
                    let r = with_v8(ctx, || __ks_v8_call_method_s2(slot, key_id, tags, n0, n1));
                    if prehydrated {
                        clear_prehydrate();
                    }
                    r
                } else {
                    if t0 == ARG_TAG_BOA_PROXY_SLOT || t1 == ARG_TAG_BOA_PROXY_SLOT {
                        return host_trap_call_method_general(handle, key_js, args, ctx);
                    }
                    with_v8(ctx, || {
                        __ks_v8_call_method2(slot, key_id, t0, n0, &v0, t1, n1, &v1)
                    })
                }
            }
        }
        [a0, a1, a2] => {
            if let (Some((t0, n0)), Some((t1, n1)), Some((t2, n2))) =
                (fast_plain_arg(a0), fast_plain_arg(a1), fast_plain_arg(a2))
            {
                let tags = t0 | (t1 << 4) | (t2 << 8);
                with_v8(ctx, || {
                    __ks_v8_call_method_s3(slot, key_id, tags, n0, n1, n2)
                })
            } else {
                let (t0, n0, v0, p0) = classify_boa_value_parts(a0, ctx);
                let (t1, n1, v1, p1) = classify_boa_value_parts(a1, ctx);
                let (t2, n2, v2, p2) = classify_boa_value_parts(a2, ctx);
                if scalar_call_tag(t0) && scalar_call_tag(t1) && scalar_call_tag(t2) {
                    let tags = t0 | (t1 << 4) | (t2 << 8);
                    let prehydrated = maybe_prehydrate_call_args(args, &[p0, p1, p2], ctx);
                    let r = with_v8(ctx, || {
                        __ks_v8_call_method_s3(slot, key_id, tags, n0, n1, n2)
                    });
                    if prehydrated {
                        clear_prehydrate();
                    }
                    r
                } else {
                    if t0 == ARG_TAG_BOA_PROXY_SLOT
                        || t1 == ARG_TAG_BOA_PROXY_SLOT
                        || t2 == ARG_TAG_BOA_PROXY_SLOT
                    {
                        return host_trap_call_method_general(handle, key_js, args, ctx);
                    }
                    with_v8(ctx, || {
                        __ks_v8_call_method3(slot, key_id, t0, n0, &v0, t1, n1, &v1, t2, n2, &v2)
                    })
                }
            }
        }
        _ => unreachable!("caller checked args.len() <= 3"),
    };
    finish_host_call_method_result(r, handle, key_js, args, ctx)
}

fn host_trap_call_method_long(
    handle: u64,
    key_js: &JsString,
    slot: u32,
    key_id: u32,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let mut plain = true;
    let mut tags = 0u32;
    let mut nums = [0.0f64; 5];
    for (i, arg) in args.iter().enumerate() {
        match fast_plain_arg(arg) {
            Some((tag, num)) => {
                tags |= tag << (4 * i);
                nums[i] = num;
            }
            None => {
                plain = false;
                break;
            }
        }
    }
    if plain {
        maybe_drain_v8_releases();
        flush_dirty_boa_to_v8_if_any();
        let r = with_v8(ctx, || {
            if args.len() == 4 {
                __ks_v8_call_method_s4(slot, key_id, tags, nums[0], nums[1], nums[2], nums[3])
            } else {
                __ks_v8_call_method_s5(
                    slot, key_id, tags, nums[0], nums[1], nums[2], nums[3], nums[4],
                )
            }
        });
        if r.is_nan() && host_slot_miss() {
            return host_trap_call_method_general(handle, key_js, args, ctx);
        }
        if !r.is_nan() {
            maybe_drain_v8_releases();
            return Ok(BoaValue::new(r));
        }
        return finish_host_call_method(r, ctx);
    }
    if args.iter().any(BoaValue::is_string) {
        if let Some((arg_tags, mut nums)) = scratch_call_args(args) {
            let mut tags = 0u32;
            for (i, &arg_tag) in arg_tags[..args.len()].iter().enumerate() {
                tags |= arg_tag << (4 * i);
            }
            let r = with_v8(ctx, || {
                write_scratch_call_args(args, &arg_tags, &mut nums);
                if args.len() == 4 {
                    __ks_v8_call_method_s4(slot, key_id, tags, nums[0], nums[1], nums[2], nums[3])
                } else {
                    __ks_v8_call_method_s5(
                        slot, key_id, tags, nums[0], nums[1], nums[2], nums[3], nums[4],
                    )
                }
            });
            if r.is_nan() && host_slot_miss() {
                return host_trap_call_method_general(handle, key_js, args, ctx);
            }
            if !r.is_nan() {
                maybe_drain_v8_releases();
                return Ok(BoaValue::new(r));
            }
            return finish_host_call_method(r, ctx);
        }
    }
    let Some((tags, nums, pins)) = classify_long_scalar_args(args, ctx) else {
        return host_trap_call_method_general(handle, key_js, args, ctx);
    };
    flush_dirty_boa_to_v8_if_any();
    let prehydrated = maybe_prehydrate_call_args(args, &pins[..args.len()], ctx);
    let r = with_v8(ctx, || {
        if args.len() == 4 {
            __ks_v8_call_method_s4(slot, key_id, tags, nums[0], nums[1], nums[2], nums[3])
        } else {
            __ks_v8_call_method_s5(
                slot, key_id, tags, nums[0], nums[1], nums[2], nums[3], nums[4],
            )
        }
    });
    if prehydrated {
        clear_prehydrate();
    }
    if r.is_nan() && host_slot_miss() {
        return host_trap_call_method_general(handle, key_js, args, ctx);
    }
    if !r.is_nan() {
        maybe_drain_v8_releases();
        return Ok(BoaValue::new(r));
    }
    finish_host_call_method(r, ctx)
}

#[inline(never)]
fn host_trap_call_method(
    target: &JsObject,
    key: &PropertyKey,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let PropertyKey::String(key_js) = key else {
        return Err(not_callable_error());
    };
    if let Some(lazy_id) = lazy_ta_id_slots(target) {
        if let Some(res) = host_trap_call_method_lazy_ta(lazy_id, target, key_js, args, ctx) {
            return res;
        }
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Err(not_callable_error());
    };
    if args.len() > 5 {
        return host_trap_call_method_general(handle, key_js, args, ctx);
    }
    let Some(slot) = fast_v8_slot(handle) else {
        return host_trap_call_method_general(handle, key_js, args, ctx);
    };
    let Some(key_id) = resolve_boa_key_id(key_js) else {
        return host_trap_call_method_general(handle, key_js, args, ctx);
    };
    if args.len() > 3 {
        host_trap_call_method_long(handle, key_js, slot, key_id, args, ctx)
    } else {
        host_trap_call_method_id(target, handle, key_js, slot, key_id, args, ctx)
    }
}

#[inline(never)]
fn host_trap_call_method_named(
    target: &JsObject,
    key_js: &JsString,
    cached_key_id: &Cell<u32>,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    if let Some(lazy_id) = lazy_v8_id_slots(target) {
        let mut key_id = cached_key_id.get();
        if key_id == 0 {
            if let Some(id) = resolve_boa_key_id(key_js) {
                cached_key_id.set(id);
                key_id = id;
            }
        }
        if key_id != 0 {
            if let Some(res) = lazy_v8_try_call_hint_method(lazy_id, key_id, args) {
                return res;
            }
        }
    }
    if let Some(lazy_id) = lazy_ta_id_slots(target) {
        if let Some(res) = host_trap_call_method_lazy_ta(lazy_id, target, key_js, args, ctx) {
            return res;
        }
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Err(not_callable_error());
    };
    if args.len() > 5 {
        return host_trap_call_method_general(handle, key_js, args, ctx);
    }
    let Some(slot) = fast_v8_slot(handle) else {
        return host_trap_call_method_general(handle, key_js, args, ctx);
    };
    let mut key_id = cached_key_id.get();
    if key_id == 0 {
        if let Some(id) = resolve_boa_key_id(key_js) {
            cached_key_id.set(id);
            key_id = id;
        }
    }
    if key_id == 0 {
        return host_trap_call_method_general(handle, key_js, args, ctx);
    }
    if let Some(res) = try_exec_v8_scalar_plan(slot, key_id, 0, handle, target, args, ctx) {
        return res;
    }
    if args.len() > 3 {
        host_trap_call_method_long(handle, key_js, slot, key_id, args, ctx)
    } else {
        host_trap_call_method_id(target, handle, key_js, slot, key_id, args, ctx)
    }
}

#[cold]
#[inline(never)]
fn trap_construct_error(message: &'static str) -> JsError {
    JsNativeError::typ().with_message(message).into()
}

#[inline(never)]
fn trap_construct_invoke(
    ctor: &Function,
    out: &Array,
    new_target_v8: &JsValue,
    ctx: &mut Context,
) -> Result<JsValue, JsValue> {
    with_v8(ctx, || match new_target_v8.dyn_ref::<Function>() {
        Some(nt) => Reflect::construct_with_new_target(ctor, out, nt),
        None => Reflect::construct(ctor, out),
    })
}

#[inline(never)]
fn trap_construct_ctor(handle: u64) -> Function {
    get_v8(handle).unchecked_into()
}

#[inline(never)]
fn trap_construct_finish(
    result: Result<JsValue, JsValue>,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    match result {
        Ok(inst) => Ok(v8_to_boa(inst, ctx)),
        Err(e) => Err(boa_engine::JsError::from_opaque(v8_to_boa(e, ctx))),
    }
}

#[inline(never)]
fn trap_construct_same_target(target: &JsObject, new_target: &JsObject) -> bool {
    if JsObject::equals(target, new_target) {
        return true;
    }
    new_target
        .downcast_ref::<BoaProxy>()
        .and_then(|proxy| {
            proxy.target_and_handler_ref().map(|(inner, handler)| {
                handler.is::<HostProxyTraps>() && JsObject::equals(target, inner)
            })
        })
        .unwrap_or(false)
}

fn construct_cold_value_to_boa(v: JsValue, ctx: &mut Context) -> BoaValue {
    if v.is_undefined() {
        return BoaValue::undefined();
    }
    if v.is_null() {
        return BoaValue::null();
    }
    if let Some(b) = v.as_bool() {
        return BoaValue::from(b);
    }
    if let Some(n) = v.as_f64() {
        return BoaValue::from(n);
    }
    if v.is_string() {
        return BoaValue::from(v8_string_to_boa(v.unchecked_ref()));
    }
    if v.is_symbol() {
        return BoaValue::from(v8_symbol_to_boa(v.unchecked_into(), ctx));
    }
    if v.is_function() {
        return v8_function_to_boa(&v, None, ctx);
    }
    if v.is_object() {
        return v8_plain_object_to_boa(v, true, ctx);
    }
    v8_object_to_boa(v, ctx)
}

fn cancel_construct_reservation(handle: u64, weak: u64) {
    V8.with(|t| {
        t.borrow_mut().cancel(handle);
    });
    WEAK_BOA.with(|t| {
        t.borrow_mut().cancel(weak);
    });
}

#[inline]
fn lazy_v8_try_get(lazy_id: u32, key_id: u32) -> Option<BoaValue> {
    let val = LAZY_V8_INSTANCES.with(|cell| -> Option<f64> {
        let table = cell.borrow();
        let inst = table.get(lazy_id)?;
        let epoch = V8_CTOR_CACHE_EPOCH.with(Cell::get);
        if epoch == 0 || inst.epoch != epoch {
            return None;
        }
        let count = usize::from(inst.field_count).min(MAX_THIS_PROPS);
        for i in 0..count {
            if inst.keys[i] == key_id {
                return Some(inst.vals[i]);
            }
        }
        None
    })?;
    Some(BoaValue::from(val))
}

#[inline]
fn lazy_v8_try_set(lazy_id: u32, key_id: u32, val: f64) -> Option<bool> {
    LAZY_V8_INSTANCES.with(|cell| {
        let mut table = cell.borrow_mut();
        let inst = table.get_mut(lazy_id)?;
        let epoch = V8_CTOR_CACHE_EPOCH.with(Cell::get);
        if epoch == 0 || inst.epoch != epoch {
            return None;
        }
        let count = usize::from(inst.field_count).min(MAX_THIS_PROPS);
        for i in 0..count {
            if inst.keys[i] == key_id {
                inst.vals[i] = val;
                return Some(true);
            }
        }
        None
    })
}

fn lazy_v8_try_call_hint_method(
    lazy_id: u32,
    key_id: u32,
    args: &[BoaValue],
) -> Option<JsResult<BoaValue>> {
    let epoch = V8_CTOR_CACHE_EPOCH.with(Cell::get);
    if epoch == 0 {
        return None;
    }
    let (field_count, hint_plan_id, keys, inst_vals) = LAZY_V8_INSTANCES.with(
        |cell| -> Option<(usize, u8, [u32; MAX_THIS_PROPS], [f64; MAX_THIS_PROPS])> {
            let table = cell.borrow();
            let inst = table.get(lazy_id)?;
            if inst.epoch != epoch || inst.hint_plan_id == 0 || inst.hint_key_id != key_id {
                return None;
            }
            Some((
                usize::from(inst.field_count).min(MAX_THIS_PROPS),
                inst.hint_plan_id,
                inst.keys,
                inst.vals,
            ))
        },
    )?;
    let outcome = V8_SCALAR_PLANS.with(
        |cell| -> Option<(
            BoaValue,
            u8,
            usize,
            [usize; MAX_THIS_PROPS],
            [f64; MAX_THIS_PROPS],
        )> {
            let plans = cell.borrow();
            let compiled = plans
                .get(hint_plan_id as usize)
                .and_then(|p| p.as_ref())
                .and_then(|p| p.as_ref())?;
            if !compiled.plan.is_pure_num
                || compiled.plan.has_call_param
                || compiled.plan.uses_str_slice
            {
                return None;
            }
            let prop_len = compiled.plan.this_props.len();
            if prop_len > MAX_THIS_PROPS || prop_len > field_count {
                return None;
            }
            let mut map = [0usize; MAX_THIS_PROPS];
            let mut plan_vals = [0.0f64; MAX_THIS_PROPS];
            for p in 0..prop_len {
                let prop_key = *compiled.this_key_ids.get(p)?;
                if prop_key == 0 {
                    return None;
                }
                let j = keys[..field_count].iter().position(|&k| k == prop_key)?;
                map[p] = j;
                plan_vals[p] = inst_vals[j];
            }
            let writable_mask = (1u8 << prop_len) - 1;
            let (val, dirty_mask) = exec_v8_pure_num_plan(
                &compiled.plan,
                args,
                &mut plan_vals,
                writable_mask,
                plan_v8_math_imul_ok(),
            )?;
            Some((val, dirty_mask, prop_len, map, plan_vals))
        },
    );
    let (val, dirty_mask, prop_len, map, plan_vals) = outcome?;
    if dirty_mask != 0 {
        LAZY_V8_INSTANCES.with(|cell| {
            let mut table = cell.borrow_mut();
            if let Some(inst) = table.get_mut(lazy_id) {
                for p in 0..prop_len {
                    if (dirty_mask & (1u8 << p)) != 0 {
                        inst.vals[map[p]] = plan_vals[p];
                    }
                }
            }
        });
    }
    Some(Ok(val))
}

#[inline(never)]
fn make_lazy_v8_proxy(lazy_id: u32, ctor_target: &JsObject, ctx: &mut Context) -> JsObject {
    let (handler, object_proto_shape) = proxy_handler(false, ctx);
    let handle = LAZY_V8_HANDLE_BIT | u64::from(lazy_id);
    let target = JsObject::from_shared_shape_and_data(
        object_proto_shape,
        KsV8Release {
            handle: Cell::new(handle),
            this_handle: None,
            receiver: Cell::new(Some(ctor_target.clone())),
        },
    );
    make_v8_proxy_object(target.upcast(), handler, ctx)
}

// A lazy TA view proxy keeps the parent target pinned in V8 through `receiver`.
#[inline(never)]
fn make_lazy_ta_proxy(lazy_id: u32, parent_target: &JsObject, ctx: &mut Context) -> JsObject {
    let (handler, object_proto_shape) = proxy_handler(false, ctx);
    let handle = LAZY_TA_HANDLE_BIT | u64::from(lazy_id);
    let target = JsObject::from_shared_shape_and_data(
        object_proto_shape,
        KsV8Release {
            handle: Cell::new(handle),
            this_handle: None,
            receiver: Cell::new(Some(parent_target.clone())),
        },
    );
    make_v8_proxy_object(target.upcast(), handler, ctx)
}

fn try_construct_lazy_v8_pure(
    slot: u32,
    target: &JsObject,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Option<JsObject> {
    if boa_state() & BOA_STATE_PURE_CTOR == 0 {
        return None;
    }
    let epoch = V8_CTOR_CACHE_EPOCH.with(Cell::get);
    if epoch == 0 {
        return None;
    }
    let (vals, field_count, hint_key_id, hint_plan_id, keys) = V8_PURE_CTOR_CACHE.with(
        |cell| -> Option<([f64; MAX_THIS_PROPS], u8, u32, u8, [u32; MAX_THIS_PROPS])> {
            let cache = cell.borrow();
            let entry = cache
                .iter()
                .flatten()
                .find(|e| e.ctor_slot == slot && e.epoch == epoch)?;
            let vals = exec_pure_v8_ctor_plan(&entry.plan, args, plan_v8_math_imul_ok())?;
            let field_count = u8::try_from(entry.plan.fields.len()).ok()?;
            Some((
                vals,
                field_count,
                entry.hint_key_id,
                entry.hint_plan_id,
                entry.field_key_ids,
            ))
        },
    )?;
    let lazy_id = LAZY_V8_INSTANCES.with(|cell| cell.borrow_mut().alloc());
    let proxy = make_lazy_v8_proxy(lazy_id, target, ctx);
    let inst = LazyV8Inst {
        ctor_slot: slot,
        epoch,
        field_count,
        hint_plan_id,
        hint_key_id,
        keys,
        vals,
        self_weak: proxy.downgrade(),
    };
    if !LAZY_V8_INSTANCES.with(|cell| cell.borrow_mut().fill(lazy_id, inst)) {
        return None;
    }
    Some(proxy)
}

fn record_pure_ctor_cache(
    ctor_slot: u32,
    prop_count: usize,
    field_key_ids: [u32; MAX_THIS_PROPS],
    hint_key_id: u32,
    hint_plan_id: u8,
    src_len: usize,
) {
    if src_len < 1 || src_len > MAX_PURE_CTOR_SRC || prop_count < 1 || prop_count > MAX_THIS_PROPS {
        return;
    }
    let mut bytes = [0u8; MAX_PURE_CTOR_SRC];
    for i in 0..src_len {
        let word = BRIDGE_PLAN_BUF[PURE_CTOR_SRC_BASE + (i >> 2)].load(Ordering::Relaxed);
        let byte = ((word >> ((i & 3) * 8)) & 0xff) as u8;
        if byte >= 0x80 {
            return;
        }
        bytes[i] = byte;
    }
    let Ok(src) = std::str::from_utf8(&bytes[..src_len]) else {
        return;
    };
    let Some(plan) = compile_pure_v8_ctor_plan(src) else {
        return;
    };
    if plan.param_count > 3 || plan.fields.len() != prop_count {
        return;
    }
    for i in 0..prop_count {
        let key = JsString::from(plan.fields[i].key.as_ref());
        if field_key_ids[i] == 0 || resolve_boa_key_id(&key) != Some(field_key_ids[i]) {
            return;
        }
    }
    let epoch = V8_CTOR_CACHE_EPOCH.with(Cell::get);
    if epoch == 0 {
        return;
    }
    store_v8_pure_ctor_entry(PureCtorCacheEntry {
        ctor_slot,
        epoch,
        plan,
        field_key_ids,
        hint_key_id,
        hint_plan_id,
    });
}

fn record_construct_pack_and_hint(pre_slot: u32, ctor_slot: u32) {
    let src_len = BRIDGE_PLAN_BUF[PURE_CTOR_SRC_WORD].swap(0, Ordering::Relaxed) as usize;
    BOA_TO_V8_STATE.with(|c| c.set(c.get() | BOA_STATE_LIVE | BOA_STATE_VALUE));
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return;
    }
    let prop_count = BRIDGE_PLAN_BUF[0].load(Ordering::Relaxed) as usize;
    if prop_count > MAX_THIS_PROPS {
        return;
    }
    let mut field_key_ids = [0u32; MAX_THIS_PROPS];
    if prop_count > 0 {
        let mut any = false;
        PROP_LEASES.with(|cell| {
            let table = cell.borrow();
            for i in 0..prop_count {
                let base = 4 + i * 4;
                let kid = BRIDGE_PLAN_BUF[base].load(Ordering::Relaxed);
                field_key_ids[i] = kid;
                let packed = BRIDGE_PLAN_BUF[base + 1].load(Ordering::Relaxed);
                let tag = (packed & 0xff) as u8;
                if kid == 0 || tag > LV_NUM {
                    continue;
                }
                let flags = (((packed >> 8) & 0xff) as u8)
                    & (PROP_FLAG_WRITABLE | PROP_FLAG_ENUMERABLE | PROP_FLAG_CONFIGURABLE);
                let lo = BRIDGE_PLAN_BUF[base + 2].load(Ordering::Relaxed);
                let hi = BRIDGE_PLAN_BUF[base + 3].load(Ordering::Relaxed);
                let val = LeaseVal {
                    tag,
                    aux: 0,
                    bits: u64::from(lo) | (u64::from(hi) << 32),
                };
                any |= prop_lease_record_table(table, epoch, pre_slot, kid, flags, pre_slot, val);
            }
        });
        if any {
            mark_positive_lease_live();
        }
    }
    let hint_key_id = BRIDGE_PLAN_BUF[1].load(Ordering::Relaxed);
    let hint_plan_id = BRIDGE_PLAN_BUF[2].load(Ordering::Relaxed);
    let probe_first = BRIDGE_PLAN_BUF[3].load(Ordering::Relaxed) != 0;
    let (key_id, plan_id) = if hint_key_id != 0
        && hint_plan_id != 0
        && hint_plan_id as usize <= V8_PLAN_MAX
        && v8_scalar_plan_usable(hint_plan_id as usize)
    {
        (hint_key_id, hint_plan_id as u8)
    } else {
        (0, 0)
    };
    record_pure_ctor_cache(
        ctor_slot,
        prop_count,
        field_key_ids,
        key_id,
        plan_id,
        src_len,
    );
    V8_CONSTRUCT_HINT.with(|c| {
        c.set(ConstructMethodHint {
            slot: pre_slot,
            ctor_slot,
            key_id,
            plan_id,
            probe_first,
            epoch,
        });
    });
}

#[inline(never)]
fn host_trap_construct(
    target: &JsObject,
    args: &[BoaValue],
    new_target: &JsObject,
    ctx: &mut Context,
) -> JsResult<JsObject> {
    flush_dirty_boa_to_v8_if_any();
    let handle =
        read_v8_handle(target, ctx).ok_or_else(|| trap_construct_error("construct: no handle"))?;
    if args.len() <= 3 && trap_construct_same_target(target, new_target) {
        if let Some(slot) = fast_v8_slot(handle) {
            if let Some(proxy) = try_construct_lazy_v8_pure(slot, target, args, ctx) {
                return Ok(proxy);
            }
            let mut tags = 0;
            let mut nums = [0.0; 3];
            let mut pins = [0; 3];
            let mut scalar = true;
            let mut plain = true;
            for (i, arg) in args.iter().enumerate() {
                match fast_plain_arg(arg) {
                    Some((tag, num)) => {
                        tags |= tag << (4 * i);
                        nums[i] = num;
                    }
                    None => {
                        plain = false;
                        break;
                    }
                }
            }
            if !plain {
                tags = 0;
                nums = [0.0; 3];
                pins = [0; 3];
                scalar = true;
                for (i, arg) in args.iter().enumerate() {
                    let (tag, num, _, pin) = classify_boa_value_parts(arg, ctx);
                    tags |= tag << (4 * i);
                    nums[i] = num;
                    pins[i] = pin;
                    scalar &= scalar_call_tag(tag);
                }
            }
            if scalar {
                let prehydrated =
                    !plain && maybe_prehydrate_call_args(args, &pins[..args.len()], ctx);
                let pre_handle = V8.with(|t| t.borrow_mut().reserve());
                let pre_weak = WEAK_BOA.with(|t| t.borrow_mut().reserve());
                let pre_slot = pre_handle as u32;
                let pre_weak_f = pre_weak as f64;
                BRIDGE_RET_META[V8_CONSTRUCT_WORD].store(0, Ordering::Relaxed);
                sync_plan_math_ok(ctx);
                if BRIDGE_PLAN_BUF[PLAN_WORD_V8_EPOCH].load(Ordering::Relaxed) == 0 {
                    BRIDGE_PLAN_BUF[PLAN_WORD_V8_EPOCH]
                        .store(V8_CTOR_CACHE_EPOCH.with(Cell::get), Ordering::Relaxed);
                }
                let (v, ran) = with_v8_flag(ctx, || match args.len() {
                    0 => __ks_v8_construct_s0(slot, pre_slot, pre_weak_f),
                    1 => __ks_v8_construct_s1(slot, tags, nums[0], pre_slot, pre_weak_f),
                    2 => __ks_v8_construct_s2(slot, tags, nums[0], nums[1], pre_slot, pre_weak_f),
                    _ => __ks_v8_construct_s3(
                        slot, tags, nums[0], nums[1], nums[2], pre_slot, pre_weak_f,
                    ),
                });
                if prehydrated {
                    clear_prehydrate();
                }
                let outcome = BRIDGE_RET_META[V8_CONSTRUCT_WORD].load(Ordering::Relaxed);
                BRIDGE_RET_META[V8_CONSTRUCT_WORD].store(0, Ordering::Relaxed);
                let ran = ran || outcome != 5;
                if ran {
                    if outcome != 5 {
                        bump_v8_ctor_cache_epoch();
                    }
                    let post = boa_state();
                    let non_live = post & !(BOA_STATE_LIVE | BOA_STATE_NEG);
                    if non_live != 0 {
                        post_v8_lease_invalidate(non_live);
                    } else {
                        let for_in_live = ENTRY.with(|c| c.get().flags & FLAG_FOR_IN_LIVE != 0);
                        if for_in_live || (post & BOA_STATE_ENUM != 0) {
                            bump_for_in_epoch();
                        }
                    }
                }
                match outcome {
                    1 | 4 | 5 => {
                        if !V8.with(|t| t.borrow_mut().fill(pre_handle, v)) {
                            cancel_construct_reservation(pre_handle, pre_weak);
                            return Err(trap_construct_error("construct: pin reservation lost"));
                        }
                        let proxy = make_v8_proxy(pre_handle, false, None, false, ctx);
                        let weak = proxy.downgrade();
                        if !WEAK_BOA.with(|t| t.borrow_mut().fill(pre_weak, weak)) {
                            WEAK_BOA.with(|t| {
                                t.borrow_mut().cancel(pre_weak);
                            });
                            release_v8_value(pre_handle);
                            return Err(trap_construct_error("construct: weak reservation lost"));
                        }
                        maybe_drain_v8_releases();
                        PIN_WEAK_BOA.with(|m| m.borrow_mut().insert(pre_handle, pre_weak));
                        if outcome == 4 || outcome == 5 {
                            record_construct_pack_and_hint(pre_slot, slot);
                        }
                        return Ok(proxy);
                    }
                    2 => {
                        cancel_construct_reservation(pre_handle, pre_weak);
                        return Err(v8_error_to_boa(v, ctx));
                    }
                    3 => {
                        cancel_construct_reservation(pre_handle, pre_weak);
                    }
                    _ => {
                        cancel_construct_reservation(pre_handle, pre_weak);
                        maybe_drain_v8_releases();
                        let value = construct_cold_value_to_boa(v, ctx);
                        return value.as_object().ok_or_else(|| {
                            trap_construct_error("Proxy constructor returned non-object")
                        });
                    }
                }
            }
        }
    }
    let ctor = trap_construct_ctor(handle);
    let out = Array::new();
    for arg in args {
        out.push(&boa_to_v8(arg, ctx));
    }
    let new_target_v8 = boa_to_v8(&BoaValue::from(new_target.clone()), ctx);
    let result = trap_construct_invoke(&ctor, &out, &new_target_v8, ctx);
    trap_construct_finish(result, ctx)?
        .as_object()
        .ok_or_else(|| trap_construct_error("Proxy constructor returned non-object"))
}

// Translating a pending V8 exception into a boa error crosses the whole value bridge; keep
// it off the traps' success path.
#[cold]
#[inline(never)]
fn v8_error_to_boa(e: JsValue, ctx: &mut Context) -> JsError {
    JsError::from_opaque(v8_to_boa(e, ctx))
}

// OrdinarySet writes inherited data to the receiver. Preserve V8 super-setters, the
// global-proxy exception, and foreign Proxy forwarding. Out of line: the prototype walk and
// receiver descriptor handling are cold next to a direct set.
#[cold]
#[inline(never)]
fn host_trap_set_inherited(
    handle: u64,
    key: &PropertyKey,
    value: &BoaValue,
    recv: JsObject,
    ctx: &mut Context,
) -> Option<JsResult<bool>> {
    if !receives_through(&recv, handle, ctx) {
        return None;
    }
    let key_val: BoaValue = key.clone().into();
    Some(set_on_receiver(handle, Some(&key_val), value.clone(), recv, ctx).map(|v| v.to_boolean()))
}

#[inline(never)]
fn v8_set_result(res: u32, ctx: &mut Context) -> JsResult<bool> {
    match res {
        1 => Ok(true),
        0 => Ok(false),
        _ => match host_throw_stashed() {
            Some(e) => Err(v8_error_to_boa(e, ctx)),
            None => Ok(false),
        },
    }
}

#[inline(never)]
fn host_trap_set_idx(slot: u32, idx: u32, value: &BoaValue, ctx: &mut Context) -> JsResult<bool> {
    if let Some(res) = super::index_lease::try_index_set(slot, idx, value, ctx) {
        return res;
    }
    let (tag, num, v8val) = classify_boa_value(value, ctx);
    let res = if tag == ARG_TAG_JSVAL {
        with_v8(ctx, || __ks_v8_set_idx_val(slot, idx, &v8val))
    } else {
        with_v8(ctx, || __ks_v8_set_idx(slot, idx, tag, num))
    };
    v8_set_result(res, ctx)
}

#[inline(never)]
fn host_trap_set_id(slot: u32, key_id: u32, value: &BoaValue, ctx: &mut Context) -> JsResult<bool> {
    if let Some(res) = try_prop_lease_set(slot, key_id, value, ctx) {
        return res;
    }
    host_trap_set_id_miss(slot, key_id, value, ctx)
}

#[inline(never)]
fn host_trap_set_id_miss(
    slot: u32,
    key_id: u32,
    value: &BoaValue,
    ctx: &mut Context,
) -> JsResult<bool> {
    if let Some(s) = value.as_string() {
        if let Some(res) = host_trap_set_string(slot, key_id, &s, ctx) {
            return res;
        }
    }
    let scalar = match value.variant() {
        JsVariant::Undefined => Some((HOST_TAG_UNDEFINED, 0.0)),
        JsVariant::Null => Some((HOST_TAG_NULL, 0.0)),
        JsVariant::Boolean(false) => Some((HOST_TAG_FALSE, 0.0)),
        JsVariant::Boolean(true) => Some((HOST_TAG_TRUE, 0.0)),
        JsVariant::Integer32(i) => Some((ARG_TAG_NUMBER, f64::from(i))),
        JsVariant::Float64(r) => Some((ARG_TAG_NUMBER, r)),
        _ => None,
    };
    if let Some((tag, num)) = scalar {
        let (res, ran) = with_v8_flag(ctx, || __ks_v8_set_id(slot, key_id, tag, num));
        let extra = BRIDGE_RET_META[V8_LEASE_EXTRA_WORD].load(Ordering::Relaxed);
        return finish_host_set_id(slot, key_id, res, ran, extra, ctx);
    }
    let (tag, num, v8val) = classify_boa_value(value, ctx);
    if tag == ARG_TAG_JSVAL {
        let res = with_v8(ctx, || __ks_v8_set_id_val(slot, key_id, &v8val));
        v8_plan_clear_key(key_id);
        return v8_set_result(res, ctx);
    }
    let (res, ran) = with_v8_flag(ctx, || __ks_v8_set_id(slot, key_id, tag, num));
    let extra = BRIDGE_RET_META[V8_LEASE_EXTRA_WORD].load(Ordering::Relaxed);
    finish_host_set_id(slot, key_id, res, ran, extra, ctx)
}

fn finish_host_set_id(
    slot: u32,
    key_id: u32,
    res: u32,
    ran: bool,
    extra: u32,
    ctx: &mut Context,
) -> JsResult<bool> {
    v8_plan_clear_key(key_id);
    if res == 2 {
        invalidate_value_leases();
        invalidate_proto_cache();
        if let Some(e) = host_throw_stashed() {
            return Err(v8_error_to_boa(e, ctx));
        }
        return Ok(false);
    }
    if ran {
        if boa_state() & !(BOA_STATE_LIVE | BOA_STATE_NEG) != 0 {
            invalidate_value_leases();
            invalidate_proto_cache();
        } else if ENTRY.with(|c| c.get().flags & FLAG_FOR_IN_LIVE != 0) {
            bump_for_in_epoch();
        }
    } else {
        prop_lease_remove(slot, key_id);
        invalidate_enum_leases();
        super::index_lease::invalidate_slot(slot);
        let is_proto = extra & V8_EXTRA_IS_PROTO != 0 || slot_is_proto(slot);
        if is_proto {
            invalidate_value_leases();
            invalidate_proto_cache();
        } else {
            bump_proto_key_gen(key_id);
            bump_has_key_gen(key_id);
            if res == 1 {
                let creatable = extra & V8_EXTRA_SAFE_EXTENSIBLE != 0;
                if HAS_TRAP_SEEN.with(Cell::get) {
                    has_lease_record(slot, key_id, true, creatable);
                }
            } else if boa_state() & BOA_STATE_HAS != 0 {
                has_lease_remove(slot, key_id);
            }
        }
    }
    Ok(res == 1)
}

fn record_clean_string_set_lease(
    slot: u32,
    key_id: u32,
    value: &JsString,
    id: Option<u32>,
    extra: u32,
) {
    if extra & (V8_EXTRA_SET_DATA | V8_EXTRA_WRITABLE) != (V8_EXTRA_SET_DATA | V8_EXTRA_WRITABLE) {
        return;
    }
    let mut flags = PROP_FLAG_WRITABLE;
    if extra & V8_EXTRA_ENUMERABLE != 0 {
        flags |= PROP_FLAG_ENUMERABLE;
    }
    if extra & V8_EXTRA_CONFIGURABLE != 0 {
        flags |= PROP_FLAG_CONFIGURABLE;
    }
    if let Some(id) = id.filter(|&id| id != 0 && id <= STR_ID_TOTAL_CAP) {
        prop_lease_prepare(slot, key_id);
        if prop_lease_record(
            slot,
            key_id,
            flags,
            slot,
            LeaseVal {
                tag: LV_STR,
                aux: 0,
                bits: u64::from(id),
            },
        ) {
            prop_lease_mark_hit(slot, key_id);
        }
        return;
    }
    if value.len() > PROP_LEASE_STRING_MAX {
        return;
    }
    prop_lease_prepare(slot, key_id);
    if let Some(aux) = boa_lease_string_push(value.clone()) {
        if prop_lease_record(
            slot,
            key_id,
            flags,
            slot,
            LeaseVal {
                tag: LV_BOA_STR,
                aux,
                bits: 0,
            },
        ) {
            prop_lease_mark_hit(slot, key_id);
        }
    }
}

fn host_trap_set_string(
    slot: u32,
    key_id: u32,
    value: &JsString,
    ctx: &mut Context,
) -> Option<JsResult<bool>> {
    let id = boa_string_intern_id(value);
    let repr = value.as_str();
    let flag = match repr.variant() {
        JsStrVariant::Latin1(bytes)
            if !bytes.is_empty() && bytes.len() <= 2048 && bytes.is_ascii() =>
        {
            bytes.len() as u32
        }
        JsStrVariant::Latin1(bytes) if !bytes.is_empty() && bytes.len() <= 1024 => {
            0x8000 | bytes.len() as u32
        }
        JsStrVariant::Utf16(units) if !units.is_empty() && units.len() <= 1024 => {
            0x8000 | units.len() as u32
        }
        _ if id.is_some() => 0,
        _ => return None,
    };
    let (res, ran) = with_v8_flag(ctx, || {
        if let Some(id) = id {
            return __ks_v8_set_id_str_id(slot, key_id, id);
        }
        match repr.variant() {
            JsStrVariant::Latin1(bytes) if flag & 0x8000 == 0 => {
                for (i, chunk) in bytes.chunks(4).enumerate() {
                    let mut word = [0u8; 4];
                    word[..chunk.len()].copy_from_slice(chunk);
                    BRIDGE_STR_BUF[512 + i].store(u32::from_le_bytes(word), Ordering::Relaxed);
                }
            }
            JsStrVariant::Latin1(bytes) => {
                for (i, chunk) in bytes.chunks(2).enumerate() {
                    let word =
                        u32::from(chunk[0]) | (chunk.get(1).copied().map_or(0, u32::from) << 16);
                    BRIDGE_STR_BUF[512 + i].store(word, Ordering::Relaxed);
                }
            }
            JsStrVariant::Utf16(units) => {
                for (i, chunk) in units.chunks(2).enumerate() {
                    let word =
                        u32::from(chunk[0]) | (chunk.get(1).copied().map_or(0, u32::from) << 16);
                    BRIDGE_STR_BUF[512 + i].store(word, Ordering::Relaxed);
                }
            }
        }
        let mut send_flag = flag;
        if value.len() <= STR_INTERN_AUTO_MAX_LEN
            && str_intern_has_room()
            && str_seen_twice_rust(value)
        {
            let new_id = alloc_rust_str_id(value).unwrap_or(0);
            send_flag |= new_id << 17;
        }
        __ks_v8_set_id_str_buf(slot, key_id, send_flag)
    });
    let status = if res.is_nan() {
        2
    } else if res < 2.0 {
        1
    } else {
        0
    };
    let extra = BRIDGE_RET_META[V8_LEASE_EXTRA_WORD].load(Ordering::Relaxed);
    let outcome = finish_host_set_id(slot, key_id, status, ran, extra, ctx);
    if status == 1 && !ran {
        record_clean_string_set_lease(slot, key_id, value, id, extra);
    }
    Some(outcome)
}

/// Direct indexed `[[Set]]` hook: skips constructing a `PropertyKey` for the hot index store.
#[inline(never)]
fn host_trap_set_index_direct(
    target: &JsObject,
    idx: u32,
    value: &BoaValue,
    receiver: &BoaValue,
    ctx: &mut Context,
) -> JsResult<bool> {
    if try_lazy_ta_set_index_trap(target, idx, value, receiver) {
        return Ok(true);
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(false);
    };
    if receiver
        .with_object(|r| !r.is::<BoaProxy>())
        .unwrap_or(false)
    {
        if let Some(recv) = receiver.as_object() {
            let key = PropertyKey::from(idx);
            if let Some(result) = host_trap_set_inherited(handle, &key, value, recv, ctx) {
                return result;
            }
        }
    }
    if let Some(slot) = fast_v8_slot(handle) {
        return host_trap_set_idx(slot, idx, value, ctx);
    }
    let v8val = boa_to_v8(value, ctx);
    let v8 = get_v8(handle);
    let v8key = JsValue::from_f64(f64::from(idx));
    let res = with_v8(ctx, || Reflect::set(&v8, &v8key, &v8val));
    match res {
        Ok(ok) => Ok(ok),
        Err(e) => Err(v8_error_to_boa(e, ctx)),
    }
}

fn host_trap_set(
    target: &JsObject,
    key: &PropertyKey,
    value: &BoaValue,
    receiver: &BoaValue,
    ctx: &mut Context,
) -> JsResult<bool> {
    if let PropertyKey::Index(idx) = key {
        if try_lazy_ta_set_index_trap(target, idx.get(), value, receiver) {
            return Ok(true);
        }
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(false);
    };
    // A Proxy receiver rejects receives_through before any walk; skip the clone for it.
    if receiver
        .with_object(|r| !r.is::<BoaProxy>())
        .unwrap_or(false)
    {
        if let Some(recv) = receiver.as_object() {
            if let Some(result) = host_trap_set_inherited(handle, key, value, recv, ctx) {
                return result;
            }
        }
    }
    if let Some(slot) = fast_v8_slot(handle) {
        match key {
            PropertyKey::Index(idx) => return host_trap_set_idx(slot, idx.get(), value, ctx),
            PropertyKey::String(key_js) => {
                maybe_drain_v8_releases();
                if let Some(key_id) = resolve_boa_key_id(key_js) {
                    return host_trap_set_id(slot, key_id, value, ctx);
                }
            }
            PropertyKey::Symbol(_) => {}
        }
    }
    let v8val = boa_to_v8(value, ctx);
    let v8 = get_v8(handle);
    // Marshal the key BEFORE the excursion: a V8 setter can re-enter boa,
    // so `ctx` must be free by the time we call into V8 (see `with_v8`).
    let v8key = property_key_to_v8(key, ctx);
    let res = with_v8(ctx, || Reflect::set(&v8, &v8key, &v8val));
    match res {
        Ok(ok) => Ok(ok),
        Err(e) => Err(v8_error_to_boa(e, ctx)),
    }
}

// Scalar writes to existing leases need no V8 excursion or target mutation.
fn host_trap_set_named_pure(
    target: &JsObject,
    _key: &JsString,
    cached_key_id: &Cell<u32>,
    value: &BoaValue,
) -> Option<bool> {
    use crate::js::lease_table::ScalarUpdate;
    let key_id = cached_key_id.get();
    if key_id == 0 {
        return None;
    }
    let raw = read_v8_handle_raw_slots(target);
    if let Some(raw) = raw {
        if raw & LAZY_TA_HANDLE_BIT != 0 {
            return None;
        }
        if raw & LAZY_V8_HANDLE_BIT != 0 {
            let lazy_id = (raw & !LAZY_V8_HANDLE_BIT) as u32;
            let Some(n) = value.as_number() else {
                return None;
            };
            return lazy_v8_try_set(lazy_id, key_id, n);
        }
    }
    if V8_RELEASE_PENDING.with(Cell::get) {
        return None;
    }
    let state = boa_state();
    if state & (BOA_STATE_VALUE | BOA_STATE_STRINGS) == 0 {
        return None;
    }
    let (tag, bits) = if let Some(n) = value.as_number() {
        (LV_NUM, n.to_bits())
    } else if let Some(b) = value.as_boolean() {
        (if b { LV_TRUE } else { LV_FALSE }, 0)
    } else if value.is_undefined() {
        (LV_UNDEF, 0)
    } else if value.is_null() {
        (LV_NULL, 0)
    } else if let Some(s) = value.as_string() {
        if state & BOA_STATE_STRINGS != 0 && s.len() <= PROP_LEASE_STRING_MAX {
            let handle = match raw {
                Some(raw) => raw,
                None => read_v8_handle_slots(target)?,
            };
            let slot = lease_slot(handle)?;
            let epoch = boa_to_v8_epoch();
            if epoch != 0 {
                let replaced = PROP_LEASES.with(|table| {
                    table.try_boa_str_replace_slot(slot, key_id, epoch, |aux| {
                        boa_lease_string_replace(aux, s)
                    })
                });
                if replaced.is_some() {
                    if state & (BOA_STATE_DIRTY | BOA_STATE_LIVE)
                        != (BOA_STATE_DIRTY | BOA_STATE_LIVE)
                    {
                        BOA_TO_V8_STATE.with(|c| {
                            c.set(state | BOA_STATE_DIRTY | BOA_STATE_LIVE);
                        });
                    }
                    if state & BOA_STATE_INHERITED != 0 {
                        bump_proto_key_gen(key_id);
                    }
                    v8_plan_clear_key(key_id);
                    return Some(true);
                }
            }
        }
        return None;
    } else {
        return None;
    };
    let handle = match raw {
        Some(raw) => raw,
        None => read_v8_handle_slots(target)?,
    };
    let slot = lease_slot(handle)?;
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    let outcome = PROP_LEASES.with(|table| {
        match table.try_update_scalar(slot, key_id, tag, 0, bits, epoch) {
            ScalarUpdate::Updated => 1u8,
            ScalarUpdate::ReadOnly => 0,
            ScalarUpdate::Declined => 3,
            ScalarUpdate::Miss => {
                if has_lease_lookup(slot, key_id)
                    .is_some_and(|(present, creatable)| !present && creatable)
                    && table
                        .create_scalar(slot, key_id, tag, 0, bits, epoch)
                        .is_some()
                {
                    2
                } else {
                    3
                }
            }
        }
    });
    match outcome {
        0 => Some(false),
        1 => {
            if state & (BOA_STATE_DIRTY | BOA_STATE_LIVE) != (BOA_STATE_DIRTY | BOA_STATE_LIVE) {
                BOA_TO_V8_STATE.with(|c| {
                    c.set(state | BOA_STATE_DIRTY | BOA_STATE_LIVE);
                });
            }
            if state & BOA_STATE_INHERITED != 0 {
                bump_proto_key_gen(key_id);
            }
            v8_plan_clear_key(key_id);
            Some(true)
        }
        2 => {
            BOA_TO_V8_STATE.with(|c| {
                c.set(state | BOA_STATE_DIRTY | BOA_STATE_LIVE | BOA_STATE_VALUE);
            });
            if state & BOA_STATE_INHERITED != 0 {
                bump_proto_key_gen(key_id);
            }
            bump_has_key_gen(key_id);
            has_lease_record(slot, key_id, true, true);
            v8_plan_clear_key(key_id);
            Some(true)
        }
        _ => None,
    }
}

// Named direct `[[Set]]`: `SetPropertyByName` on a proxy has the proxy as receiver,
// so no inherited-receiver walk is possible; the key id comes from the caller's IC.
#[inline(never)]
fn host_trap_set_named_direct(
    target: &JsObject,
    key_js: &JsString,
    cached_key_id: &Cell<u32>,
    value: &BoaValue,
    ctx: &mut Context,
) -> JsResult<bool> {
    let mut key_id = cached_key_id.get();
    if key_id == 0 {
        if let Some(id) = resolve_boa_key_id(key_js) {
            cached_key_id.set(id);
            key_id = id;
        }
    }
    let raw = read_v8_handle_raw_slots(target);
    if let Some(raw) = raw {
        if raw & LAZY_V8_HANDLE_BIT != 0 {
            let lazy_id = (raw & !LAZY_V8_HANDLE_BIT) as u32;
            if key_id != 0 {
                if let Some(n) = value.as_number() {
                    if let Some(res) = lazy_v8_try_set(lazy_id, key_id, n) {
                        return Ok(res);
                    }
                }
            }
        }
    }
    let handle = match raw {
        Some(raw) if raw & LAZY_ANY_HANDLE_MASK == 0 => raw,
        _ => match read_v8_handle(target, ctx) {
            Some(handle) => handle,
            None => return Ok(false),
        },
    };
    maybe_drain_v8_releases();
    let mut checked_lease = false;
    let mut negative_lease = false;
    if key_id != 0 {
        if let Some(slot) = lease_slot(handle) {
            checked_lease = true;
            negative_lease = prop_lease_lookup_negative(slot, key_id);
            if !negative_lease {
                if let Some(res) = try_prop_lease_set(slot, key_id, value, ctx) {
                    return res;
                }
            }
        }
    }
    if let Some(slot) = fast_v8_slot(handle) {
        if key_id != 0 {
            if negative_lease {
                if let Some(res) = try_exec_v8_scalar_plan(
                    slot,
                    key_id,
                    2,
                    handle,
                    target,
                    std::slice::from_ref(value),
                    ctx,
                ) {
                    return res.map(|_| true);
                }
                if let Some(s) = value.as_string() {
                    if let Some(id) = boa_string_intern_id(&s) {
                        let (res, ran) = with_v8_flag(ctx, || {
                            __ks_v8_set_id_direct(slot, key_id, ARG_TAG_CACHED_STR, f64::from(id))
                        });
                        return finish_host_set_id(slot, key_id, res, ran, 0, ctx);
                    }
                    let eligible = match s.as_str().variant() {
                        JsStrVariant::Latin1(bytes) if bytes.is_ascii() => {
                            !bytes.is_empty() && bytes.len() <= 2048
                        }
                        JsStrVariant::Latin1(bytes) => !bytes.is_empty() && bytes.len() <= 1024,
                        JsStrVariant::Utf16(units) => !units.is_empty() && units.len() <= 1024,
                    };
                    if !eligible {
                        return host_trap_set_id_miss(slot, key_id, value, ctx);
                    }
                    let (res, ran) = with_v8_flag(ctx, || {
                        let (scratch_tag, len) = write_boa_string_buf(&s, 2048);
                        let mut send_flag = if scratch_tag == ARG_SCRATCH_ASCII {
                            len
                        } else {
                            0x8000 | len
                        };
                        if s.len() <= STR_INTERN_AUTO_MAX_LEN
                            && str_intern_has_room()
                            && str_seen_twice_rust(&s)
                        {
                            let new_id = alloc_rust_str_id(&s).unwrap_or(0);
                            send_flag |= new_id << 17;
                        }
                        __ks_v8_set_id_str_buf_direct(slot, key_id, send_flag)
                    });
                    return finish_host_set_id(slot, key_id, res, ran, 0, ctx);
                }
                let scalar = match value.variant() {
                    JsVariant::Undefined => Some((HOST_TAG_UNDEFINED, 0.0)),
                    JsVariant::Null => Some((HOST_TAG_NULL, 0.0)),
                    JsVariant::Boolean(false) => Some((HOST_TAG_FALSE, 0.0)),
                    JsVariant::Boolean(true) => Some((HOST_TAG_TRUE, 0.0)),
                    JsVariant::Integer32(i) => Some((ARG_TAG_NUMBER, f64::from(i))),
                    JsVariant::Float64(r) => Some((ARG_TAG_NUMBER, r)),
                    _ => None,
                };
                if let Some((tag, num)) = scalar {
                    let (res, ran) =
                        with_v8_flag(ctx, || __ks_v8_set_id_direct(slot, key_id, tag, num));
                    return finish_host_set_id(slot, key_id, res, ran, 0, ctx);
                }
            } else {
                v8_plan_clear_key(key_id);
            }
            return if checked_lease {
                host_trap_set_id_miss(slot, key_id, value, ctx)
            } else {
                host_trap_set_id(slot, key_id, value, ctx)
            };
        }
    }
    let v8val = boa_to_v8(value, ctx);
    let v8 = get_v8(handle);
    let v8key = boa_key_str_to_v8(key_js);
    let res = with_v8(ctx, || Reflect::set(&v8, &v8key, &v8val));
    if key_id != 0 {
        v8_plan_clear_key(key_id);
    }
    match res {
        Ok(ok) => Ok(ok),
        Err(e) => Err(v8_error_to_boa(e, ctx)),
    }
}

// Whether OrdinaryGet/OrdinarySet reached `handle` through `recv`'s own boa prototype chain. A
// Proxy receiver forwards as before, and boa's global stays out: V8 natives need V8's global.
fn receives_through(recv: &JsObject, handle: u64, ctx: &mut Context) -> bool {
    !recv.is::<boa_engine::builtins::proxy::Proxy>()
        && !JsObject::equals(recv, &ctx.global_object())
        && inherits_from_bridged(recv, handle, ctx)
}

fn inherits_from_bridged(recv: &JsObject, handle: u64, ctx: &mut Context) -> bool {
    let mut cur = recv.prototype().clone();
    for _ in 0..64 {
        let Some(p) = cur else { return false };
        if bridged_v8_handle(&p, ctx) == Some(handle) {
            return true;
        }
        cur = p.prototype().clone();
    }
    false
}

#[cold]
#[inline(never)]
fn set_on_receiver_find_desc(
    handle: u64,
    key: Option<&BoaValue>,
    ctx: &mut Context,
) -> Option<Object> {
    let v8key = trap_key_to_v8(key, ctx);
    let mut cur = get_v8(handle);
    for _ in 0..32 {
        let Some(obj) = with_v8(ctx, || cur.dyn_ref::<Object>().cloned()) else {
            break;
        };
        if let Ok(d) = with_v8(ctx, || Reflect::get_own_property_descriptor(&obj, &v8key)) {
            if !d.is_undefined() {
                return Some(d.unchecked_into());
            }
        }
        cur = match with_v8(ctx, || Reflect::get_prototype_of(&obj)) {
            Ok(p) => p.into(),
            Err(_) => JsValue::NULL,
        };
    }
    None
}

#[cold]
#[inline(never)]
fn v8_setter_error(e: JsValue) -> JsError {
    let msg = Reflect::get(&e, &JsValue::from_str("message"))
        .ok()
        .and_then(|m| m.as_string())
        .unwrap_or_else(|| "V8 setter threw".to_string());
    JsNativeError::typ().with_message(msg).into()
}

#[cold]
#[inline(never)]
fn set_on_receiver_invoke_setter(
    recv: &JsObject,
    value: &BoaValue,
    setter: Function,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let recv_v8 = boa_to_v8(&(*recv).clone().into(), ctx);
    let v8val = boa_to_v8(value, ctx);
    match with_v8(ctx, || setter.call1(&recv_v8, &v8val)) {
        Ok(_) => Ok(BoaValue::from(true)),
        Err(e) => Err(v8_setter_error(e)),
    }
}

#[cold]
#[inline(never)]
fn set_on_receiver_desc(
    d: &Object,
    recv: &JsObject,
    value: &BoaValue,
    ctx: &mut Context,
) -> Option<JsResult<BoaValue>> {
    let get = |k: &str| Reflect::get(d, &JsValue::from_str(k)).ok();
    let setter = get("set").filter(|s| s.is_function());
    let is_accessor = setter.is_some() || get("get").is_some_and(|g| !g.is_undefined());
    if is_accessor {
        let Some(setter) = setter else {
            return Some(Ok(BoaValue::from(false)));
        };
        let f: Function = setter.unchecked_into();
        return Some(set_on_receiver_invoke_setter(recv, value, f, ctx));
    }
    if get("writable").and_then(|w| w.as_bool()) == Some(false) {
        return Some(Ok(BoaValue::from(false)));
    }
    None
}

#[cold]
#[inline(never)]
fn set_on_receiver_define(
    recv: &JsObject,
    pk: PropertyKey,
    value: BoaValue,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let desc = PropertyDescriptor::builder().value(value).build();
    let ok = recv.define_property_or_throw(pk, desc, ctx).is_ok();
    Ok(BoaValue::from(ok))
}

#[cold]
#[inline(never)]
fn set_on_receiver_create(
    recv: &JsObject,
    pk: PropertyKey,
    value: BoaValue,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    Ok(BoaValue::from(recv.create_data_property(pk, value, ctx)?))
}

#[cold]
#[inline(never)]
fn set_on_receiver_data(
    recv: &JsObject,
    key: Option<&BoaValue>,
    value: BoaValue,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let pk = match key {
        Some(k) => k.to_property_key(ctx)?,
        None => return Ok(BoaValue::from(false)),
    };
    if recv.has_own_property(pk.clone(), ctx)? {
        return set_on_receiver_define(recv, pk, value, ctx);
    }
    set_on_receiver_create(recv, pk, value, ctx)
}

#[cold]
#[inline(never)]
fn set_on_receiver_resolve(
    handle: u64,
    key: Option<&BoaValue>,
    value: BoaValue,
    recv: &JsObject,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    if let Some(d) = set_on_receiver_find_desc(handle, key, ctx) {
        if let Some(result) = set_on_receiver_desc(&d, recv, &value, ctx) {
            return result;
        }
    }
    set_on_receiver_data(recv, key, value, ctx)
}

#[cold]
#[inline(never)]
fn set_on_receiver(
    handle: u64,
    key: Option<&BoaValue>,
    value: BoaValue,
    recv: JsObject,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    set_on_receiver_resolve(handle, key, value, &recv, ctx)
}

#[inline(never)]
fn host_own_keys_fallback(v8: &JsValue, ctx: &mut Context) -> JsResult<Vec<PropertyKey>> {
    let keys = match with_v8(ctx, || Reflect::own_keys(v8)) {
        Ok(keys) => keys,
        Err(e) => return Err(JsError::from_opaque(v8_to_boa(e, ctx))),
    };
    let mut out = Vec::with_capacity(keys.length() as usize);
    for k in keys.iter() {
        if let Some(s) = k.as_string() {
            out.push(PropertyKey::from(JsString::from(s.as_str())));
        } else if k.is_symbol() {
            out.push(PropertyKey::from(v8_symbol_to_boa(
                k.unchecked_into::<Symbol>(),
                ctx,
            )));
        }
    }
    Ok(out)
}

#[inline(never)]
fn host_trap_own_property_keys(target: &JsObject, ctx: &mut Context) -> JsResult<Vec<PropertyKey>> {
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(Vec::new());
    };
    let v8 = get_v8(handle);
    if !v8.is_object() && !v8.is_function() {
        return Ok(Vec::new());
    }
    let packed = match fast_v8_slot(handle) {
        Some(slot) => match with_v8(ctx, || __ks_v8_own_keys_str_slot(slot)) {
            Ok(v) => v,
            Err(e) => return Err(JsError::from_opaque(v8_to_boa(e, ctx))),
        },
        None => match with_v8(ctx, || __ks_v8_own_keys_str(&v8)) {
            Ok(v) => v,
            Err(e) => return Err(JsError::from_opaque(v8_to_boa(e, ctx))),
        },
    };
    if packed.is_null() {
        return host_own_keys_fallback(&v8, ctx);
    }
    let Some(s) = packed.as_string() else {
        return Ok(Vec::new());
    };
    if s.is_empty() {
        return Ok(Vec::new());
    }
    let rest = s.get(1..).unwrap_or("");
    let mut keys = Vec::new();
    for part in rest.split('\0') {
        keys.push(PropertyKey::from(JsString::from(part)));
    }
    Ok(keys)
}

#[inline(never)]
fn try_batched_own_enum_keys(v8: &JsValue, ctx: &mut Context) -> JsResult<Option<Vec<JsString>>> {
    if KEY_BUF_BUSY.with(Cell::get) {
        return Ok(None);
    }
    KEY_BUF_BUSY.with(|c| c.set(true));
    let r = with_v8(ctx, || __ks_v8_own_enum_keys_buf(v8));
    let outcome = if r == 1.0 {
        let count = KEY_BUF[0].load(Ordering::Relaxed) as usize;
        if count > KEY_BUF_CAP {
            Ok(None)
        } else {
            let mut keys = Vec::with_capacity(count);
            let mut complete = true;
            for i in 0..count {
                let id = KEY_BUF[1 + i].load(Ordering::Relaxed);
                match boa_key_string_by_id(id) {
                    Some(key) => keys.push(key),
                    None => {
                        complete = false;
                        break;
                    }
                }
            }
            Ok(complete.then_some(keys))
        }
    } else if r < 0.0 {
        let e = host_throw_stashed().unwrap_or(JsValue::UNDEFINED);
        Err(JsError::from_opaque(v8_to_boa(e, ctx)))
    } else {
        Ok(None)
    };
    KEY_BUF_BUSY.with(|c| c.set(false));
    outcome
}

#[inline(never)]
fn host_trap_own_enumerable_string_keys(
    target: &JsObject,
    ctx: &mut Context,
) -> JsResult<Vec<JsString>> {
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(Vec::new());
    };
    if let Some((_proto_kind, keys)) = try_enum_lease_keys(handle, ctx) {
        return Ok(keys.as_ref().to_vec());
    }
    let v8 = get_v8(handle);
    if !v8.is_object() && !v8.is_function() {
        return Ok(Vec::new());
    }
    if let Some(keys) = try_batched_own_enum_keys(&v8, ctx)? {
        return Ok(keys);
    }
    let keys = host_trap_own_property_keys(target, ctx)?;
    let mut out = Vec::new();
    for pk in keys {
        let string = match &pk {
            PropertyKey::String(s) => s.clone(),
            PropertyKey::Index(i) => JsString::from(i.get()),
            PropertyKey::Symbol(_) => continue,
        };
        if matches!(
            host_trap_is_own_property_enumerable(target, &pk, ctx)?,
            Some(true)
        ) {
            out.push(string);
        }
    }
    Ok(out)
}

#[inline(never)]
fn trap_key_to_v8(key: Option<&BoaValue>, ctx: &mut Context) -> JsValue {
    if let Some(sym) = key.and_then(|k| k.as_symbol()) {
        return boa_symbol_to_v8(&sym, ctx).into();
    }
    let s = match key {
        Some(k) => match k.as_string() {
            Some(s) => s,
            None => k.to_string(ctx).unwrap_or_default(),
        },
        None => JsString::default(),
    };
    boa_key_str_to_v8(&s)
}

#[inline(never)]
fn trap_define_target(args: &[BoaValue]) -> Option<JsObject> {
    args.first().and_then(|v| v.as_object())
}

#[inline(never)]
fn trap_define_lookup_handle(target: &JsObject, ctx: &mut Context) -> Option<u64> {
    read_v8_handle(target, ctx)
}

#[inline(never)]
fn trap_define_desc(v: &BoaValue, ctx: &mut Context) -> JsResult<PropertyDescriptor> {
    v.to_property_descriptor(ctx)
}

#[inline(never)]
fn trap_define_get_v8(handle: u64) -> JsValue {
    get_v8(handle)
}

#[inline(never)]
fn trap_define_set_flag(out: &Object, name: &str, val: bool) {
    let _ = Reflect::set(out, &JsValue::from_str(name), &JsValue::from_bool(val));
}

#[inline(never)]
fn trap_define_set_v8(out: &Object, name: &str, val: &JsValue) {
    let _ = Reflect::set(out, &JsValue::from_str(name), val);
}

#[inline(never)]
fn trap_define_accessor_desc(desc: &PropertyDescriptor, out: &Object, ctx: &mut Context) {
    if let Some(g) = desc.get() {
        let gv = boa_to_v8(g, ctx);
        trap_define_set_v8(out, "get", &gv);
    }
    if let Some(s) = desc.set() {
        let sv = boa_to_v8(s, ctx);
        trap_define_set_v8(out, "set", &sv);
    }
}

#[inline(never)]
fn trap_define_data_desc(desc: &PropertyDescriptor, out: &Object, ctx: &mut Context) {
    let value = desc.value().cloned().unwrap_or(BoaValue::undefined());
    let vv = boa_to_v8(&value, ctx);
    trap_define_set_v8(out, "value", &vv);
    trap_define_set_flag(out, "writable", desc.writable().unwrap_or(false));
}

#[inline(never)]
fn trap_define_v8_desc(desc: &PropertyDescriptor, ctx: &mut Context) -> Object {
    let out = Object::new();
    if desc.is_accessor_descriptor() {
        trap_define_accessor_desc(desc, &out, ctx);
    } else {
        trap_define_data_desc(desc, &out, ctx);
    }
    trap_define_set_flag(&out, "enumerable", desc.enumerable().unwrap_or(false));
    trap_define_set_flag(&out, "configurable", true);
    out
}

#[inline(never)]
fn trap_define_apply_v8(v8: &JsValue, v8key: &JsValue, out: &Object, ctx: &mut Context) -> bool {
    let v8obj: Object = v8.clone().unchecked_into();
    with_v8(ctx, || Reflect::define_property(&v8obj, v8key, out)).is_ok()
}

#[inline(never)]
fn trap_define_v8(
    handle: u64,
    key: Option<&BoaValue>,
    desc: &PropertyDescriptor,
    ctx: &mut Context,
) -> bool {
    let v8 = trap_define_get_v8(handle);
    let v8key = trap_key_to_v8(key, ctx);
    let out = trap_define_v8_desc(desc, ctx);
    trap_define_apply_v8(&v8, &v8key, &out, ctx)
}

#[inline(never)]
fn trap_define_key(key: Option<&BoaValue>, ctx: &mut Context) -> JsResult<PropertyKey> {
    key.cloned()
        .unwrap_or(BoaValue::undefined())
        .to_property_key(ctx)
}

#[inline(never)]
fn trap_define_or_throw(
    target: &JsObject,
    key: PropertyKey,
    desc: PropertyDescriptor,
    ctx: &mut Context,
) -> JsResult<()> {
    target.define_property_or_throw(key, desc, ctx)?;
    Ok(())
}

#[inline(never)]
fn trap_define_boa(
    target: &JsObject,
    key: Option<&BoaValue>,
    desc: PropertyDescriptor,
    ctx: &mut Context,
) -> JsResult<()> {
    let key = trap_define_key(key, ctx)?;
    trap_define_or_throw(target, key, desc, ctx)
}

#[inline(never)]
fn trap_define_apply(
    target: &JsObject,
    handle: u64,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let Some(desc_val) = args.get(2) else {
        return Ok(BoaValue::from(false));
    };
    let desc = trap_define_desc(desc_val, ctx)?;
    let data_desc = !desc.is_accessor_descriptor();
    if !trap_define_v8(handle, args.get(1), &desc, ctx) {
        return Ok(BoaValue::from(false));
    }
    if data_desc {
        if let Some(slot) = fast_v8_slot(handle) {
            if let Some(key_id) = args
                .get(1)
                .and_then(|k| k.as_string())
                .and_then(|s| resolve_boa_key_id(&s))
            {
                prop_lease_clear_negative(slot, key_id);
            }
        }
    }
    trap_define_boa(target, args.get(1), desc, ctx)?;
    Ok(BoaValue::from(true))
}

fn trap_define_property(
    _this: &BoaValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    flush_dirty_boa_to_v8_if_any();
    let Some(target) = trap_define_target(args) else {
        return Ok(BoaValue::from(false));
    };
    let Some(handle) = trap_define_lookup_handle(&target, ctx) else {
        return Ok(BoaValue::from(false));
    };
    trap_define_apply(&target, handle, args, ctx)
}

fn trap_delete_property(
    _this: &BoaValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let Some(target) = args.first().and_then(|v| v.as_object()) else {
        return Ok(BoaValue::from(false));
    };
    let Some(handle) = read_v8_handle(&target, ctx) else {
        return Ok(BoaValue::from(false));
    };
    let key = match args.get(1) {
        Some(value) => value.to_property_key(ctx)?,
        None => BoaValue::undefined().to_property_key(ctx)?,
    };
    let key_id = property_key_v8_id(&key);
    let is_index = matches!(key, PropertyKey::Index(_));
    let special_target = is_internal_target_key(&key) || target.is::<BoaProxy>();
    let mut force_target_delete = special_target;
    let mirrored = if special_target {
        mirrored_descriptor_direct(&target, &key, ctx)?
    } else {
        match target.try_borrow() {
            Ok(borrowed) => borrowed.properties().get(&key),
            Err(_) => {
                force_target_delete = true;
                mirrored_descriptor_direct(&target, &key, ctx)?
            }
        }
    };
    if let Some(desc) = &mirrored {
        if desc.configurable() != Some(true) {
            return Ok(BoaValue::from(false));
        }
    }
    if force_target_delete || mirrored.is_some() {
        let _ = target.delete_property_or_throw(key, ctx);
    }
    if let Some(slot) = fast_v8_slot(handle) {
        if let Some(key_id) = key_id {
            if let Some(creatable) = prop_lease_take_new(slot, key_id) {
                v8_plan_clear_key(key_id);
                bump_for_in_epoch();
                prop_lease_clear_negative(slot, key_id);
                bump_proto_key_gen(key_id);
                bump_has_key_gen(key_id);
                has_lease_record(slot, key_id, false, creatable);
                if is_index {
                    invalidate_enum_leases();
                    invalidate_index_leases();
                }
                return Ok(BoaValue::from(true));
            }
            let (r, ran) = with_v8_flag(ctx, || __ks_v8_del_id(slot, key_id));
            if r.is_nan() {
                if let Some(e) = host_throw_stashed() {
                    invalidate_value_leases();
                    invalidate_proto_cache();
                    return Err(JsError::from_opaque(v8_to_boa(e, ctx)));
                }
                return Ok(BoaValue::from(false));
            }
            let extra = BRIDGE_RET_META[V8_LEASE_EXTRA_WORD].load(Ordering::Relaxed);
            let deleted = r != 0.0;
            let still_present = extra & V8_EXTRA_STILL_PRESENT != 0;
            let creatable = extra & V8_EXTRA_SAFE_EXTENSIBLE != 0;
            let is_proto = extra & V8_EXTRA_IS_PROTO != 0 || slot_is_proto(slot);
            if deleted {
                v8_plan_clear_key(key_id);
                prop_lease_remove(slot, key_id);
                if !ran {
                    prop_lease_clear_negative(slot, key_id);
                }
                invalidate_enum_leases();
                bump_proto_key_gen(key_id);
                bump_has_key_gen(key_id);
                has_lease_record(slot, key_id, still_present, creatable && !still_present);
                if is_index {
                    invalidate_index_leases();
                }
            }
            if ran {
                invalidate_value_leases();
                invalidate_proto_cache();
            } else if deleted && is_proto {
                invalidate_value_leases();
                invalidate_proto_cache();
            }
            return Ok(BoaValue::from(deleted));
        }
    }
    let v8 = get_v8(handle);
    let v8key = trap_key_to_v8(args.get(1), ctx);
    let v8obj: Object = v8.clone().unchecked_into();
    let deleted = with_v8(ctx, || Reflect::delete_property(&v8obj, &v8key)).unwrap_or(false);
    if deleted {
        if let Some(key_id) = key_id {
            v8_plan_clear_key(key_id);
        }
    }
    Ok(BoaValue::from(deleted))
}

// Internal bridge keys are stored outside page visibility and never mirror.
fn is_internal_target_key(key: &PropertyKey) -> bool {
    let PropertyKey::String(s) = key else {
        return false;
    };
    let len = s.len();
    (len == 6 && *s == "__ks_h") || (len == 8 && *s == "__ks_rel")
}

#[cold]
#[inline(never)]
fn mirrored_descriptor_via_object(
    target: &JsObject,
    key: &PropertyKey,
    ctx: &mut Context,
) -> JsResult<Option<PropertyDescriptor>> {
    let object_ctor = ctx.intrinsics().constructors().object().constructor();
    let gopd = object_ctor.get(js_string!("getOwnPropertyDescriptor"), ctx)?;
    let Some(gopd) = gopd.as_callable() else {
        return Ok(None);
    };
    let key_val = BoaValue::from(key.clone());
    let res = gopd.call(
        &BoaValue::undefined(),
        &[target.clone().into(), key_val],
        ctx,
    )?;
    let Some(desc) = res.as_object() else {
        return Ok(None);
    };
    Ok(Some(desc.to_property_descriptor(ctx)?))
}

// Mirrored defines are authoritative because V8 checks proxy invariants against the
// target descriptor. Bridge targets use ordinary [[GetOwnProperty]], so the property
// map is the answer; a Proxy target still needs its trap.
#[inline(never)]
fn mirrored_descriptor_direct(
    target: &JsObject,
    key: &PropertyKey,
    ctx: &mut Context,
) -> JsResult<Option<PropertyDescriptor>> {
    if is_internal_target_key(key) {
        return Ok(None);
    }
    if target.is::<BoaProxy>() {
        return mirrored_descriptor_via_object(target, key, ctx);
    }
    Ok(target
        .try_borrow()
        .ok()
        .and_then(|b| b.properties().get(key)))
}

#[inline(never)]
fn host_trap_get_own_property(
    target: &JsObject,
    key: &PropertyKey,
    ctx: &mut Context,
) -> JsResult<Option<PropertyDescriptor>> {
    if let Some(desc) = mirrored_descriptor_direct(target, key, ctx)? {
        return Ok(Some(desc));
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(None);
    };
    let fast = fast_v8_slot(handle);
    if let Some(slot) = fast {
        if let PropertyKey::String(key_js) = key {
            if let Some(key_id) = resolve_boa_key_id(key_js) {
                if let Some(desc) =
                    prop_lease_descriptor(slot, key_id, Some(key_js), handle, target, ctx)?
                {
                    return Ok(Some(desc));
                }
            }
        }
    }
    let v8 = get_v8(handle);
    if !v8.is_object() && !v8.is_function() {
        return Ok(None);
    }
    let fast_packed = if let Some(slot) = fast {
        match key {
            PropertyKey::Index(idx) => {
                Some(with_v8(ctx, || __ks_v8_gopd_pack_idx(slot, idx.get())))
            }
            PropertyKey::String(key_js) => resolve_boa_key_id(key_js)
                .map(|key_id| with_v8(ctx, || __ks_v8_gopd_pack_id(slot, key_id))),
            PropertyKey::Symbol(_) => None,
        }
    } else {
        None
    };
    let packed = match fast_packed {
        Some(p) => {
            if p.is_undefined() {
                if let Some(e) = host_throw_stashed() {
                    return Err(JsError::from_opaque(v8_to_boa(e, ctx)));
                }
                return Ok(None);
            }
            p
        }
        None => {
            let v8key = property_key_to_v8(key, ctx);
            match with_v8(ctx, || __ks_v8_gopd_pack(&v8, &v8key)) {
                Ok(p) => p,
                Err(e) => return Err(JsError::from_opaque(v8_to_boa(e, ctx))),
            }
        }
    };
    if packed.is_null() || packed.is_undefined() {
        return Ok(None);
    }
    let arr: Array = packed.unchecked_into();
    let flags = arr.get(0).as_f64().unwrap_or(0.0) as u32;
    let enumerable = flags & 1 != 0;
    let is_accessor = flags & 2 != 0;
    let mut b = PropertyDescriptor::builder()
        .enumerable(enumerable)
        .configurable(true);
    if is_accessor {
        let get = v8_to_boa(arr.get(1), ctx);
        let set = v8_to_boa(arr.get(2), ctx);
        b = b.get(get).set(set);
    } else {
        let val = v8_to_boa(arr.get(1), ctx);
        b = b.value(val).writable(true);
    }
    Ok(Some(b.build()))
}

fn enum_result_f64(n: f64, ctx: &mut Context) -> JsResult<Option<bool>> {
    if n.is_nan() {
        if let Some(e) = host_throw_stashed() {
            return Err(JsError::from_opaque(v8_to_boa(e, ctx)));
        }
        return Ok(None);
    }
    if n == 1.0 {
        Ok(Some(true))
    } else if n == 0.0 {
        Ok(Some(false))
    } else {
        Ok(None)
    }
}

fn enum_result(res: Result<f64, JsValue>, ctx: &mut Context) -> JsResult<Option<bool>> {
    match res {
        Ok(n) => enum_result_f64(n, ctx),
        Err(e) => Err(JsError::from_opaque(v8_to_boa(e, ctx))),
    }
}

#[inline(never)]
fn host_trap_is_own_property_enumerable(
    target: &JsObject,
    key: &PropertyKey,
    ctx: &mut Context,
) -> JsResult<Option<bool>> {
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(None);
    };
    let v8 = get_v8(handle);
    if !v8.is_object() && !v8.is_function() {
        return Ok(None);
    }
    if let Some(slot) = fast_v8_slot(handle) {
        if let PropertyKey::String(key_js) = key {
            if let Some(key_id) = resolve_boa_key_id(key_js) {
                if let Some((_lv, flags)) = prop_lease_lookup(slot, key_id) {
                    if flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) == 0 {
                        return Ok(Some(flags & PROP_FLAG_ENUMERABLE != 0));
                    }
                }
            }
        }
        let fast = match key {
            PropertyKey::Index(idx) => Some(enum_result_f64(
                with_v8(ctx, || __ks_v8_is_enum_idx(slot, idx.get())),
                ctx,
            )),
            PropertyKey::String(key_js) => resolve_boa_key_id(key_js).map(|key_id| {
                enum_result_f64(with_v8(ctx, || __ks_v8_is_enum_id(slot, key_id)), ctx)
            }),
            PropertyKey::Symbol(_) => None,
        };
        if let Some(res) = fast {
            return res;
        }
    }
    let v8key = property_key_to_v8(key, ctx);
    enum_result(with_v8(ctx, || __ks_v8_is_enum(&v8, &v8key)), ctx)
}

/// Direct `for..in` snapshot for a bridged V8 object: one crossing returns every own
/// enumerable string key plus a marker for a `null` or `Object.prototype` V8 prototype.
#[inline(never)]
fn host_trap_for_in_keys(target: &JsObject, ctx: &mut Context) -> JsResult<Option<Vec<JsString>>> {
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(None);
    };
    if let Some((proto_kind, keys)) = try_enum_lease_keys(handle, ctx) {
        if proto_kind == 2 {
            let object_proto = ctx.intrinsics().constructors().object().prototype();
            if !boa_engine::builtins::proxy::for_in_chain_has_no_enumerable_property(&object_proto)
            {
                return Ok(None);
            }
        }
        mark_for_in_live();
        return Ok(Some(keys.as_ref().to_vec()));
    }
    let Some(slot) = fast_v8_slot(handle) else {
        return Ok(None);
    };
    let v8 = get_v8(handle);
    if !v8.is_object() && !v8.is_function() {
        return Ok(None);
    }
    let packed = with_v8(ctx, || __ks_v8_for_in_keys(slot));
    if packed.is_undefined() {
        if let Some(e) = host_throw_stashed() {
            return Err(JsError::from_opaque(v8_to_boa(e, ctx)));
        }
        return Ok(None);
    }
    maybe_drain_v8_releases();
    if packed.is_null() {
        return Ok(None);
    }
    let Some(s) = packed.as_string() else {
        return Ok(None);
    };
    let marker = match s.as_bytes().first().copied() {
        Some(1) => 1u8,
        Some(2) => 2u8,
        _ => return Ok(None),
    };
    if marker == 2 {
        let object_proto = ctx.intrinsics().constructors().object().prototype();
        if !boa_engine::builtins::proxy::for_in_chain_has_no_enumerable_property(&object_proto) {
            return Ok(None);
        }
    }
    let rest = s.get(1..).unwrap_or("");
    let keys = if rest.is_empty() {
        Vec::new()
    } else {
        rest.split('\0').map(JsString::from).collect()
    };
    mark_for_in_live();
    Ok(Some(keys))
}

// A proxy's release slot: the native data that queues the V8 pin's release when boa collects
// the proxy, and for a method proxy the receiver pin and target too. Minted straight from a
// cached shared shape so each proxy skips the root-shape prototype transition lookup.
fn release_sentinel(
    shape: boa_engine::object::shape::SharedShape,
    handle: u64,
    this: Option<(u64, &JsObject)>,
) -> JsObject<KsV8Release> {
    JsObject::from_shared_shape_and_data(
        shape,
        KsV8Release {
            handle: Cell::new(handle),
            this_handle: this.map(|(h, _)| h),
            receiver: Cell::new(this.map(|(_, o)| o.clone())),
        },
    )
}

// A callable target carries boa's Function.prototype and a hidden release sentinel. Out of
// line so the plain-object arm, which every bridged object takes, keeps no function-builder
// unwind path of its own.
#[inline(never)]
fn make_v8_callable_target(
    value_handle: u64,
    this: Option<(u64, &JsObject)>,
    ctx: &mut Context,
) -> JsObject {
    let t = JsObject::from(
        FunctionObjectBuilder::new(ctx.realm(), NativeFunction::from_fn_ptr(noop))
            .constructor(true)
            .build(),
    );
    let sentinel = release_sentinel(ctx.root_shape().shape().clone(), value_handle, this);
    KS_REL_KEY.with(|k| hide_on_target(&t, k, sentinel.into()));
    t
}

// An array target so boa's IsArray (JSON.stringify / Array checks) sees an array; the get trap
// still forwards indices to V8. The sentinel rides as a hidden property, since traps forward to
// V8 and target properties never leak into enumeration.
#[cold]
#[inline(never)]
fn make_v8_array_target(
    value_handle: u64,
    this: Option<(u64, &JsObject)>,
    ctx: &mut Context,
) -> JsObject {
    let t = JsObject::from(JsArray::new(ctx).expect("an empty array always allocates"));
    let sentinel = release_sentinel(ctx.root_shape().shape().clone(), value_handle, this);
    KS_REL_KEY.with(|k| hide_on_target(&t, k, sentinel.into()));
    t
}

#[inline(never)]
fn make_v8_proxy_target(
    value_handle: u64,
    array_target: bool,
    this: Option<(u64, &JsObject)>,
    callable: bool,
    object_proto_shape: boa_engine::object::shape::SharedShape,
    ctx: &mut Context,
) -> JsObject {
    if callable {
        make_v8_callable_target(value_handle, this, ctx)
    } else if array_target {
        make_v8_array_target(value_handle, this, ctx)
    } else {
        // The plain-object target itself carries the release data: when
        // boa GC collects the proxy, Drop queues the V8 pin's release.
        release_sentinel(object_proto_shape, value_handle, this).upcast()
    }
}

// One borrow for both pins: a function's is shared by every (fn, receiver) proxy and the
// receiver's by its method proxies, so each proxy holds a reference and the pin goes with
// the last one. Immortal pins leaked every closure a V8 page handed to boa, and each
// closure kept its scope (DOM nodes, props) alive.
#[inline(never)]
fn retain_proxy_pins(value_handle: u64, callable: bool, this_handle: Option<u64>) {
    if !callable && this_handle.is_none() && PROXY_FN_PIN_COUNT.with(Cell::get) == 0 {
        return;
    }
    FN_PIN_REFS.with(|r| {
        let mut refs = r.borrow_mut();
        if callable {
            match refs.entry(value_handle) {
                std::collections::hash_map::Entry::Occupied(mut e) => *e.get_mut() += 1,
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(1);
                    PROXY_FN_PIN_COUNT.with(|c| c.set(c.get() + 1));
                }
            }
        } else if let Some(n) = refs.get_mut(&value_handle) {
            // An object pin a method proxy shares counts every proxy holding it; an
            // unshared object pin keeps no count at all.
            *n += 1;
        }
        if let Some(t) = this_handle {
            // Start at the receiver's own holder, then count this method proxy.
            match refs.entry(t) {
                std::collections::hash_map::Entry::Occupied(mut e) => *e.get_mut() += 1,
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(2);
                    PROXY_FN_PIN_COUNT.with(|c| c.set(c.get() + 1));
                }
            }
        }
    });
}

// Not the Proxy constructor: calling it ran a VM frame per mint, and its stack
// check threw (and panicked here) once a deep page neared boa's limit.
#[inline(never)]
fn make_v8_proxy_object(target: JsObject, handler: JsObject, ctx: &mut Context) -> JsObject {
    boa_engine::builtins::proxy::Proxy::from_target_and_handler(target, handler, ctx)
}

// `array_target` comes from the caller, which already holds the V8 value: reading it back
// through `get_v8` only to ask `Array::is_array` re-entered the pin slab per mint.
#[inline(never)]
fn make_v8_proxy(
    value_handle: u64,
    array_target: bool,
    this: Option<(u64, &JsObject)>,
    callable: bool,
    ctx: &mut Context,
) -> JsObject {
    // The realm's handlers also carry its cached plain-object shape, so a target
    // mints without walking intrinsics or looking up a prototype transition.
    let (handler, object_proto_shape) = proxy_handler(callable, ctx);
    let target = make_v8_proxy_target(
        value_handle,
        array_target,
        this,
        callable,
        object_proto_shape,
        ctx,
    );
    retain_proxy_pins(value_handle, callable, this.map(|(h, _)| h));
    make_v8_proxy_object(target, handler, ctx)
}

// Proxy traps forward to the target, so each realm can share two handlers and
// the shared shape its plain targets take.
struct BridgeProxyHandlers {
    plain: JsObject,
    callable: JsObject,
    object_proto_shape: boa_engine::object::shape::SharedShape,
}
impl boa_engine::gc::Finalize for BridgeProxyHandlers {}
// SAFETY: traces both handlers and the shared shape, the only GC-managed fields.
unsafe impl boa_engine::gc::Trace for BridgeProxyHandlers {
    boa_engine::gc::custom_trace!(this, mark, {
        mark(&this.plain);
        mark(&this.callable);
        mark(&this.object_proto_shape);
    });
}
impl boa_engine::JsData for BridgeProxyHandlers {}

#[inline(never)]
fn build_trap_function(f: NativeFunctionPointer, len: usize, ctx: &mut Context) -> JsFunction {
    FunctionObjectBuilder::new(ctx.realm(), NativeFunction::from_fn_ptr(f))
        .length(len)
        .build()
}

#[inline(never)]
fn add_handler_trap(handler: &JsObject, name: &str, func: JsFunction) {
    let desc = PropertyDescriptor::builder()
        .value(func)
        .writable(true)
        .enumerable(true)
        .configurable(true)
        .build();
    let _ = handler.insert_property(JsString::from(name), desc);
}

#[inline(never)]
fn install_proxy_trap(
    handler: &JsObject,
    name: &str,
    f: NativeFunctionPointer,
    len: usize,
    ctx: &mut Context,
) {
    let func = build_trap_function(f, len, ctx);
    add_handler_trap(handler, name, func);
}

#[inline(never)]
fn make_proxy_handler(callable: bool, proto: &Option<JsObject>) -> JsObject {
    JsObject::from_proto_and_data(
        proto.clone(),
        HostProxyTraps {
            get: Some(host_trap_get),
            set: Some(host_trap_set),
            get_named_direct: Some(host_trap_get_named_direct),
            set_named_direct: Some(host_trap_set_named_direct),
            get_named_pure: Some(host_trap_get_named_pure),
            set_named_pure: Some(host_trap_set_named_pure),
            has: Some(host_trap_has),
            call: callable.then_some(host_trap_call),
            construct: callable.then_some(host_trap_construct),
            get_prototype_of: (!callable).then_some(host_trap_get_prototype_of),
            get_own_property: Some(host_trap_get_own_property),
            own_property_keys: Some(host_trap_own_property_keys),
            is_own_property_enumerable: Some(host_trap_is_own_property_enumerable),
            call_method: Some(host_trap_call_method),
            call_method_eligible: Some(host_trap_call_method_eligible),
            call_method_named: Some(host_trap_call_method_named),
            call_method_named_eligible: Some(host_trap_call_method_named_eligible),
            own_enumerable_string_keys: Some(host_trap_own_enumerable_string_keys),
            get_index: Some(host_trap_get_index_direct),
            set_index: Some(host_trap_set_index_direct),
            for_in_keys: Some(host_trap_for_in_keys),
            for_in_epoch: Some(boa_to_v8_for_in_epoch),
            with_numeric_leases: Some(super::index_lease::with_numeric_leases),
            read_prop_lease: Some(host_trap_read_prop_lease),
            write_prop_lease_num: Some(host_trap_write_prop_lease_num),
            instance_of: Some(host_trap_instance_of),
            ..HostProxyTraps::default()
        },
    )
}

#[cold]
#[inline(never)]
fn build_proxy_handler(callable: bool, proto: &Option<JsObject>, ctx: &mut Context) -> JsObject {
    let handler = make_proxy_handler(callable, proto);
    // HostProxyTraps handles get/set/has/apply, prototype, own-property and own-keys.
    let common_traps: &[(&str, NativeFunctionPointer, usize)] = &[
        ("defineProperty", trap_define_property, 3),
        ("deleteProperty", trap_delete_property, 2),
    ];
    for &(name, f, len) in common_traps {
        install_proxy_trap(&handler, name, f, len, ctx);
    }
    handler
}

// Returns the realm's handler for this kind of target, plus the realm's cached
// plain-object shared shape so targets mint with no prototype transition lookup.
#[inline(never)]
fn proxy_handler(
    callable: bool,
    ctx: &mut Context,
) -> (JsObject, boa_engine::object::shape::SharedShape) {
    // The hit path reads the realm in place: cloning it per mint was a GC handle round trip.
    if let Some(h) = ctx.realm().host_defined().get::<BridgeProxyHandlers>() {
        let handler = if callable {
            h.callable.clone()
        } else {
            h.plain.clone()
        };
        return (handler, h.object_proto_shape.clone());
    }
    let realm = ctx.realm().clone();
    let object_proto = Some(ctx.intrinsics().constructors().object().prototype());
    let object_proto_shape = ctx
        .root_shape()
        .shape()
        .change_prototype_transition(object_proto.clone());
    let handlers = BridgeProxyHandlers {
        plain: build_proxy_handler(false, &object_proto, ctx),
        callable: build_proxy_handler(true, &object_proto, ctx),
        object_proto_shape: object_proto_shape.clone(),
    };
    let h = if callable {
        handlers.callable.clone()
    } else {
        handlers.plain.clone()
    };
    realm.host_defined_mut().insert(handlers);
    (h, object_proto_shape)
}

thread_local! {
    static TRAMP_SHIMS: RefCell<Option<(
        JsValue,
        JsValue,
        JsValue,
    )>> = const { RefCell::new(None) };
}

// The outermost entry clears residual values when no Boa frame is live;
// MessageChannel-driven pages may never reach idle recovery.
fn heal_at_entry(ctx: &mut Context) {
    let state = ENTRY.with(Cell::get);
    if state.flags & FLAG_NEEDS_HEAL == 0 {
        return;
    }
    // Do not clear stack values held by an outer native call without a VM frame.
    if state.depth != 1 || !crate::js::boa_eval::boa_lock_idle() {
        return;
    }
    ENTRY.with(|cell| {
        let mut s = cell.get();
        s.flags &= !FLAG_NEEDS_HEAL;
        cell.set(s);
    });
    let (frames, stack) = ctx.ks_vm_stats();
    if frames == 0 && stack > 0 {
        let cleared = ctx.ks_clear_residual_stack();
        HEALED_AT_ENTRY.with(|h| h.set(h.get() + cleared as u64));
    }
}

thread_local! {
    static HEALED_AT_ENTRY: Cell<u64> = const { Cell::new(0) };
}

pub(crate) fn healed_at_entry() -> u64 {
    HEALED_AT_ENTRY.with(Cell::get)
}

const V8_RET_UNDEFINED: u32 = 0;
const V8_RET_NULL: u32 = 1;
const V8_RET_FALSE: u32 = 2;
const V8_RET_TRUE: u32 = 3;
const V8_RET_NAN: u32 = 4;
const V8_RET_V8_SLOT: u32 = 5;
const V8_RET_BOA_PROXY: u32 = 6;
const V8_RET_COMPLEX: u32 = 7;
const V8_RET_THROW: u32 = 8;
const V8_RET_CACHED_STR: u32 = 9;
// Pure-scalar V8->Boa call hit a collected weak cache entry; caller retries with JS values.
const V8_RET_SCALAR_MISS: u32 = 10;
const V8_RET_NEW_BOA_OBJ: u32 = 11;
const V8_RET_NEW_BOA_METHOD: u32 = 12;
const V8_RET_SCRATCH_STR: u32 = 13;

fn new_obj_scalar(v: &BoaValue) -> Option<(u32, u32, u32)> {
    match v.variant() {
        JsVariant::Undefined => Some((0, 0, 0)),
        JsVariant::Null => Some((1, 0, 0)),
        JsVariant::Boolean(false) => Some((2, 0, 0)),
        JsVariant::Boolean(true) => Some((3, 0, 0)),
        JsVariant::Integer32(n) => {
            let bits = f64::from(n).to_bits();
            Some((4, bits as u32, (bits >> 32) as u32))
        }
        JsVariant::Float64(n) => {
            let bits = n.to_bits();
            Some((4, bits as u32, (bits >> 32) as u32))
        }
        JsVariant::String(s) => boa_string_intern_id(&s).map(|id| (5, id, 0)),
        _ => None,
    }
}

// Key word flags: 0x8000_0000 is an interned string id, 0x4000_0000 a Boa key id.
const NEW_OBJ_KEY_ID_FLAG: u32 = 0x4000_0000;

fn write_new_obj_key(base: usize, key: &JsString) {
    let len = key.len() as u32;
    let key_word = if let Some(id) = boa_string_intern_id(key) {
        0x8000_0000 | (id << 7) | len
    } else if let Some(id) = resolve_boa_key_id(key) {
        NEW_OBJ_KEY_ID_FLAG | (id << 7) | len
    } else {
        len
    };
    BRIDGE_NEW_OBJ[base + 3].store(key_word, Ordering::Relaxed);
    match key.as_str().variant() {
        JsStrVariant::Latin1(bytes) => {
            for (i, chunk) in bytes.chunks(2).enumerate() {
                let word = u32::from(chunk[0]) | (chunk.get(1).copied().map_or(0, u32::from) << 16);
                BRIDGE_NEW_OBJ[base + 4 + i].store(word, Ordering::Relaxed);
            }
        }
        JsStrVariant::Utf16(units) => {
            for (i, chunk) in units.chunks(2).enumerate() {
                let word = u32::from(chunk[0]) | (chunk.get(1).copied().map_or(0, u32::from) << 16);
                BRIDGE_NEW_OBJ[base + 4 + i].store(word, Ordering::Relaxed);
            }
        }
    }
}

fn prepare_new_obj_props(o: &JsObject) -> usize {
    if !o.is_ordinary() || o.is_array() {
        return 0;
    }
    let mut count = 0;
    let ok = o.ks_visit_plain_data_properties(PREHYDRATE_MAX_PROPS, |key, value, writable| {
        let PropertyKey::String(key) = key else {
            return false;
        };
        if !writable || key.len() > NEW_OBJ_KEY_WORDS * 2 {
            return false;
        }
        let Some((tag, lo, hi)) = new_obj_scalar(value) else {
            return false;
        };
        let base = 6 + count * NEW_OBJ_ENTRY_WORDS;
        BRIDGE_NEW_OBJ[base].store(tag, Ordering::Relaxed);
        BRIDGE_NEW_OBJ[base + 1].store(lo, Ordering::Relaxed);
        BRIDGE_NEW_OBJ[base + 2].store(hi, Ordering::Relaxed);
        write_new_obj_key(base, key);
        mark_leased_key(key);
        count += 1;
        true
    });
    if ok {
        count
    } else {
        0
    }
}

// Prototype method layouts hold only key ids and slots, validated per sweep epoch.
const PROTO_METHOD_CACHE_SLOTS: usize = 8;
const PROTO_METHOD_CACHE_KEYS: usize = 8;

#[derive(Clone, Copy)]
struct ProtoMethodKey {
    key_id: u32,
    slot: u32,
}

impl ProtoMethodKey {
    const EMPTY: Self = Self { key_id: 0, slot: 0 };
}

#[derive(Clone, Copy)]
struct ProtoMethodLayout {
    proto_addr: usize,
    shape_addr: usize,
    shape_ver: u32,
    epoch: u32,
    count: u8,
    keys: [ProtoMethodKey; PROTO_METHOD_CACHE_KEYS],
}

struct ProtoMethodCache {
    slots: [Option<ProtoMethodLayout>; PROTO_METHOD_CACHE_SLOTS],
    next: usize,
}

impl ProtoMethodCache {
    const fn new() -> Self {
        Self {
            slots: [None; PROTO_METHOD_CACHE_SLOTS],
            next: 0,
        }
    }
}

thread_local! {
    static PROTO_METHOD_CACHE: RefCell<ProtoMethodCache> =
        const { RefCell::new(ProtoMethodCache::new()) };
}

fn proto_method_cache_get(
    proto: &JsObject,
    shape_addr: usize,
    shape_ver: u32,
    epoch: u32,
) -> Option<(usize, usize)> {
    let proto_addr = proto.as_ref() as *const _ as usize;
    PROTO_METHOD_CACHE.with(|cell| {
        let cache = cell.borrow();
        for (idx, slot) in cache.slots.iter().enumerate() {
            let Some(layout) = slot else { continue };
            if layout.proto_addr == proto_addr
                && layout.shape_addr == shape_addr
                && layout.shape_ver == shape_ver
                && layout.epoch == epoch
            {
                return Some((idx, usize::from(layout.count)));
            }
        }
        None
    })
}

fn proto_method_cache_key(idx: usize, pos: usize) -> Option<ProtoMethodKey> {
    PROTO_METHOD_CACHE.with(|cell| {
        let cache = cell.borrow();
        let layout = cache.slots[idx].as_ref()?;
        (pos < usize::from(layout.count)).then_some(layout.keys[pos])
    })
}

fn proto_method_cache_clear(idx: usize) {
    PROTO_METHOD_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.slots[idx] = None;
    });
}

fn proto_method_cache_store(
    proto: &JsObject,
    shape_addr: usize,
    shape_ver: u32,
    epoch: u32,
    keys: &[PropertyKey],
) {
    if keys.len() > PROTO_METHOD_CACHE_KEYS {
        return;
    }
    let mut out = [ProtoMethodKey::EMPTY; PROTO_METHOD_CACHE_KEYS];
    let mut count = 0usize;
    for key in keys {
        let PropertyKey::String(key_str) = key else {
            continue;
        };
        if key_str.len() > NEW_OBJ_KEY_WORDS * 2 {
            return;
        }
        let Some((_, _, slot, _, value)) = proto.ks_own_data_slot(key) else {
            return;
        };
        let method = value
            .as_object()
            .is_some_and(|f| f.is_callable() && !f.is_constructor());
        if !method {
            continue;
        }
        let Some(key_id) = resolve_boa_key_id(key_str) else {
            return;
        };
        out[count] = ProtoMethodKey { key_id, slot };
        count += 1;
    }
    let proto_addr = proto.as_ref() as *const _ as usize;
    PROTO_METHOD_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        let slot = cache.next & (PROTO_METHOD_CACHE_SLOTS - 1);
        cache.next = cache.next.wrapping_add(1);
        cache.slots[slot] = Some(ProtoMethodLayout {
            proto_addr,
            shape_addr,
            shape_ver,
            epoch,
            count: count as u8,
            keys: out,
        });
    });
}

// Whole-pack cache: the encoded BRIDGE_NEW_OBJ method entries for an instance shape,
// validated by primitive prototype stamps, slot values and method pin handles.
const PROTO_METHOD_PACK_CACHE_SLOTS: usize = 8;
const PROTO_METHOD_PACK_ENTRIES: usize = 8;
const PROTO_METHOD_PACK_PROTOS: usize = 8;
const PROTO_METHOD_PACK_WORDS_MAX: usize = PROTO_METHOD_PACK_ENTRIES * NEW_OBJ_ENTRY_WORDS;

#[derive(Clone, Copy)]
struct ProtoMethodPackKey {
    inst_shape_addr: usize,
    inst_shape_ver: u32,
    proto_shape_addr: usize,
    proto_shape_ver: u32,
    epoch: u32,
    start: u8,
}

impl ProtoMethodPackKey {
    #[inline]
    fn matches(&self, other: &Self) -> bool {
        self.inst_shape_addr == other.inst_shape_addr
            && self.inst_shape_ver == other.inst_shape_ver
            && self.proto_shape_addr == other.proto_shape_addr
            && self.proto_shape_ver == other.proto_shape_ver
            && self.epoch == other.epoch
            && self.start == other.start
    }
}

#[derive(Clone, Copy)]
struct ProtoPackStamp {
    addr: usize,
    shape_addr: usize,
    shape_ver: u32,
}

impl ProtoPackStamp {
    const EMPTY: Self = Self {
        addr: 0,
        shape_addr: 0,
        shape_ver: 0,
    };
}

#[derive(Clone, Copy)]
struct ProtoPackCheck {
    proto_idx: u8,
    tag: u8,
    slot: u32,
    fn_addr: usize,
    payload: u64,
}

impl ProtoPackCheck {
    const EMPTY: Self = Self {
        proto_idx: 0,
        tag: 0,
        slot: 0,
        fn_addr: 0,
        payload: 0,
    };
}

struct ProtoMethodPack {
    key: ProtoMethodPackKey,
    proto_count: u8,
    count: u8,
    bound_handle: u64,
    words: Vec<u32>,
    key_hashes: [u64; PROTO_METHOD_PACK_ENTRIES],
    checks: [ProtoPackCheck; PROTO_METHOD_PACK_ENTRIES],
    protos: [ProtoPackStamp; PROTO_METHOD_PACK_PROTOS],
}

struct ProtoMethodPackCache {
    slots: [Option<ProtoMethodPack>; PROTO_METHOD_PACK_CACHE_SLOTS],
    next: usize,
}

impl ProtoMethodPackCache {
    const fn new() -> Self {
        Self {
            slots: [const { None }; PROTO_METHOD_PACK_CACHE_SLOTS],
            next: 0,
        }
    }
}

thread_local! {
    static PROTO_METHOD_PACK_CACHE: RefCell<ProtoMethodPackCache> =
        const { RefCell::new(ProtoMethodPackCache::new()) };
}

fn proto_method_pack_cache_clear() {
    PROTO_METHOD_PACK_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        for slot in &mut cache.slots {
            *slot = None;
        }
        cache.next = 0;
    });
}

struct ProtoPackBuilder {
    words: Vec<u32>,
    key_hashes: [u64; PROTO_METHOD_PACK_ENTRIES],
    checks: [ProtoPackCheck; PROTO_METHOD_PACK_ENTRIES],
    protos: [ProtoPackStamp; PROTO_METHOD_PACK_PROTOS],
    proto_count: usize,
    count: usize,
    bound_handle: u64,
    cacheable: bool,
}

impl ProtoPackBuilder {
    fn new() -> Self {
        Self {
            words: Vec::new(),
            key_hashes: [0; PROTO_METHOD_PACK_ENTRIES],
            checks: [ProtoPackCheck::EMPTY; PROTO_METHOD_PACK_ENTRIES],
            protos: [ProtoPackStamp::EMPTY; PROTO_METHOD_PACK_PROTOS],
            proto_count: 0,
            count: 0,
            bound_handle: 0,
            cacheable: true,
        }
    }

    fn record_proto(&mut self, c: &JsObject) -> u8 {
        if !self.cacheable || self.proto_count >= PROTO_METHOD_PACK_PROTOS {
            self.cacheable = false;
            return 0;
        }
        let (shape_addr, shape_ver) = c.ks_shape_id().unwrap_or((0, 0));
        let idx = self.proto_count;
        self.protos[idx] = ProtoPackStamp {
            addr: c.as_ref() as *const _ as usize,
            shape_addr,
            shape_ver,
        };
        self.proto_count += 1;
        idx as u8
    }

    fn record_entry(
        &mut self,
        proto_idx: u8,
        base: usize,
        slot: u32,
        handle: u64,
        key: &JsString,
        val: &BoaValue,
    ) {
        if !self.cacheable {
            return;
        }
        let Some(fobj) = val.as_object() else {
            self.cacheable = false;
            return;
        };
        let fn_addr = fobj.as_ref() as *const _ as usize;
        let tag = BRIDGE_NEW_OBJ[base].load(Ordering::Relaxed);
        let payload = u64::from(BRIDGE_NEW_OBJ[base + 1].load(Ordering::Relaxed))
            | (u64::from(BRIDGE_NEW_OBJ[base + 2].load(Ordering::Relaxed)) << 32);
        let key_word = BRIDGE_NEW_OBJ[base + 3].load(Ordering::Relaxed);
        let key_units = if key_word & 0xc000_0000 != 0 {
            0
        } else {
            ((key_word as usize) + 1) / 2
        };
        let word_count = 4 + key_units;
        if self.count >= PROTO_METHOD_PACK_ENTRIES
            || self.words.len() + word_count > PROTO_METHOD_PACK_WORDS_MAX
        {
            self.cacheable = false;
            return;
        }
        if tag == 6 {
            self.bound_handle = handle;
        }
        for i in 0..word_count {
            self.words
                .push(BRIDGE_NEW_OBJ[base + i].load(Ordering::Relaxed));
        }
        let idx = self.count;
        self.checks[idx] = ProtoPackCheck {
            proto_idx,
            tag: tag as u8,
            slot,
            fn_addr,
            payload,
        };
        self.key_hashes[idx] = leased_key_hash(key);
        self.count += 1;
    }
}

fn proto_method_pack_replay(pack: &ProtoMethodPack, start: usize) -> Option<()> {
    let count = usize::from(pack.count);
    let mut pos = 0usize;
    for i in 0..count {
        let dst = 6 + (start + i) * NEW_OBJ_ENTRY_WORDS;
        if pos + 4 > pack.words.len() {
            return None;
        }
        let key_word = pack.words[pos + 3];
        let key_units = if key_word & 0xc000_0000 != 0 {
            0
        } else {
            ((key_word as usize) + 1) / 2
        };
        let len = 4 + key_units;
        if pos + len > pack.words.len() || dst + len > BRIDGE_NEW_OBJ.len() {
            return None;
        }
        for (j, word) in pack.words[pos..pos + len].iter().enumerate() {
            BRIDGE_NEW_OBJ[dst + j].store(*word, Ordering::Relaxed);
        }
        pos += len;
    }
    for &hash in &pack.key_hashes[..count] {
        mark_leased_key_hash(hash);
    }
    Some(())
}

fn proto_method_pack_validate_and_replay(
    pack: &ProtoMethodPack,
    o: &JsObject,
    handle: u64,
    ctx: &mut Context,
) -> Option<usize> {
    if pack.bound_handle != 0 && pack.bound_handle != handle {
        return None;
    }
    let count = usize::from(pack.count);
    let proto_count = usize::from(pack.proto_count);
    let obj_proto = ctx.intrinsics().constructors().object().prototype();
    let arr_proto = ctx.intrinsics().constructors().array().prototype();
    let fn_proto = ctx.intrinsics().constructors().function().prototype();
    let mut cur = o.prototype();
    let mut proto_idx = 0usize;
    let mut check_idx = 0usize;
    for _ in 0..PROTO_METHOD_PACK_PROTOS {
        let Some(c) = cur else { break };
        if JsObject::equals(&c, &obj_proto)
            || JsObject::equals(&c, &arr_proto)
            || JsObject::equals(&c, &fn_proto)
            || !c.is_ordinary()
            || bridged_v8_handle(&c, ctx).is_some()
        {
            break;
        }
        if proto_idx >= proto_count {
            return None;
        }
        let stamp = pack.protos[proto_idx];
        let (shape_addr, shape_ver) = c.ks_shape_id()?;
        if stamp.addr != c.as_ref() as *const _ as usize
            || stamp.shape_addr != shape_addr
            || stamp.shape_ver != shape_ver
        {
            return None;
        }
        while check_idx < count && usize::from(pack.checks[check_idx].proto_idx) == proto_idx {
            let check = pack.checks[check_idx];
            let val = c.ks_ic_get(shape_addr, shape_ver, check.slot)?;
            let fobj = val.as_object()?;
            if fobj.as_ref() as *const _ as usize != check.fn_addr {
                return None;
            }
            if check.tag == 7 {
                let pinned = METHOD_FN_PINS
                    .with(|m| m.borrow().get(&check.fn_addr).copied() == Some(check.payload));
                if !pinned || !get_boa(check.payload).is_some_and(|p| JsObject::equals(&p, &fobj)) {
                    return None;
                }
            } else if check.tag == 6 {
                let cached_slot = METHOD_TRAMP_CACHE.with(|m| {
                    m.borrow()
                        .get(&(handle, check.fn_addr))
                        .is_some_and(|&(_, slot)| slot == check.payload)
                });
                if !cached_slot || boa_v8_get(check.payload).is_none() {
                    return None;
                }
            } else {
                return None;
            }
            check_idx += 1;
        }
        proto_idx += 1;
        cur = c.prototype();
    }
    if proto_idx != proto_count || check_idx != count {
        return None;
    }
    proto_method_pack_replay(pack, usize::from(pack.key.start))?;
    for check in &pack.checks[..count] {
        if check.tag == 7 {
            retain_method_fn_pin(check.payload);
        }
    }
    Some(count)
}

fn proto_method_pack_try_hit(
    o: &JsObject,
    handle: u64,
    key: ProtoMethodPackKey,
    ctx: &mut Context,
) -> Option<usize> {
    let mut candidates = [0usize; PROTO_METHOD_PACK_CACHE_SLOTS];
    let n = PROTO_METHOD_PACK_CACHE.with(|cell| {
        let cache = cell.borrow();
        let mut n = 0usize;
        for (idx, slot) in cache.slots.iter().enumerate() {
            if let Some(pack) = slot.as_ref() {
                if pack.key.matches(&key) {
                    candidates[n] = idx;
                    n += 1;
                }
            }
        }
        n
    });
    for &idx in &candidates[..n] {
        let hit = PROTO_METHOD_PACK_CACHE.with(|cell| {
            let cache = cell.borrow();
            let pack = cache.slots[idx].as_ref()?;
            proto_method_pack_validate_and_replay(pack, o, handle, ctx)
        });
        if let Some(count) = hit {
            return Some(count);
        }
        PROTO_METHOD_PACK_CACHE.with(|cell| {
            cell.borrow_mut().slots[idx] = None;
        });
    }
    None
}

fn emit_proto_method_entry(
    handle: u64,
    base: usize,
    key_str: &JsString,
    val: &BoaValue,
    ctx: &mut Context,
) -> bool {
    let Some(fobj) = val.as_object() else {
        return false;
    };
    if !fobj.is_callable() || fobj.is_constructor() {
        return false;
    }
    if bridged_v8_handle(&fobj, ctx).is_some() {
        return false;
    }
    let name_matches = NAME_PK
        .with(|k| own_data_with(&fobj, k, |v| v.as_string().is_some_and(|s| s == *key_str)))
        .unwrap_or(false);
    let (tag, payload) = if name_matches {
        (7u32, pin_method_fn(&fobj))
    } else {
        let (_, Some(slot)) = make_boa_method_trampoline(fobj, handle, ctx) else {
            return false;
        };
        (6u32, slot)
    };
    BRIDGE_NEW_OBJ[base].store(tag, Ordering::Relaxed);
    BRIDGE_NEW_OBJ[base + 1].store(payload as u32, Ordering::Relaxed);
    BRIDGE_NEW_OBJ[base + 2].store((payload >> 32) as u32, Ordering::Relaxed);
    write_new_obj_key(base, key_str);
    true
}

fn prepare_proto_method_entries(
    o: &JsObject,
    handle: u64,
    start: usize,
    ctx: &mut Context,
) -> usize {
    if !o.is_ordinary() || o.is_array() || start >= PREHYDRATE_MAX_PROPS {
        return 0;
    }
    let max = PREHYDRATE_MAX_PROPS - start;
    let mut count = 0usize;
    let mut seen: [Option<JsString>; PREHYDRATE_MAX_PROPS] = [const { None }; PREHYDRATE_MAX_PROPS];
    let mut seen_len = 0usize;
    let obj_proto = ctx.intrinsics().constructors().object().prototype();
    let arr_proto = ctx.intrinsics().constructors().array().prototype();
    let fn_proto = ctx.intrinsics().constructors().function().prototype();
    let epoch = boa_engine::gc::sweep_epoch();
    let inst_shape = o.ks_shape_id();
    let mut cur = o.prototype();
    let proto_shape = cur.as_ref().and_then(|p| p.ks_shape_id()).unwrap_or((0, 0));
    if let Some((inst_shape_addr, inst_shape_ver)) = inst_shape {
        let key = ProtoMethodPackKey {
            inst_shape_addr,
            inst_shape_ver,
            proto_shape_addr: proto_shape.0,
            proto_shape_ver: proto_shape.1,
            epoch,
            start: start as u8,
        };
        if let Some(hit) = proto_method_pack_try_hit(o, handle, key, ctx) {
            return hit;
        }
    }
    let mut builder = ProtoPackBuilder::new();
    for _ in 0..8 {
        let Some(c) = cur else {
            break;
        };
        if JsObject::equals(&c, &obj_proto)
            || JsObject::equals(&c, &arr_proto)
            || JsObject::equals(&c, &fn_proto)
            || !c.is_ordinary()
            || bridged_v8_handle(&c, ctx).is_some()
        {
            break;
        }
        let proto_idx = builder.record_proto(&c);
        let shape_id = c.ks_shape_id();
        if let Some((shape_addr, shape_ver)) = shape_id {
            if let Some((cache_idx, cache_count)) =
                proto_method_cache_get(&c, shape_addr, shape_ver, epoch)
            {
                let mut cache_ok = true;
                for pos in 0..cache_count {
                    let Some(entry) = proto_method_cache_key(cache_idx, pos) else {
                        cache_ok = false;
                        break;
                    };
                    let Some(key_str) = boa_key_string_by_id(entry.key_id) else {
                        cache_ok = false;
                        break;
                    };
                    if seen[..seen_len]
                        .iter()
                        .any(|k| k.as_ref() == Some(&key_str))
                    {
                        continue;
                    }
                    if seen_len >= seen.len() {
                        return count;
                    }
                    seen[seen_len] = Some(key_str.clone());
                    seen_len += 1;
                    if count >= max {
                        return count;
                    }
                    let key = PropertyKey::String(key_str.clone());
                    let own_shadow = o
                        .try_borrow()
                        .map(|b| b.properties().get(&key).is_some())
                        .unwrap_or(true);
                    if own_shadow {
                        continue;
                    }
                    if key_str.len() > NEW_OBJ_KEY_WORDS * 2 {
                        continue;
                    }
                    let (val, slot) = match c.ks_ic_get(shape_addr, shape_ver, entry.slot) {
                        Some(v) => (v, entry.slot),
                        None => match c.ks_own_data_slot(&key) {
                            Some((_, _, slot, _, v)) => (v, slot),
                            None => continue,
                        },
                    };
                    let base = 6 + (start + count) * NEW_OBJ_ENTRY_WORDS;
                    if emit_proto_method_entry(handle, base, &key_str, &val, ctx) {
                        mark_leased_key(&key_str);
                        builder.record_entry(proto_idx, base, slot, handle, &key_str, &val);
                        count += 1;
                    }
                }
                if cache_ok {
                    cur = c.prototype();
                    continue;
                }
                proto_method_cache_clear(cache_idx);
            }
        }
        let keys = c.own_property_keys(ctx).unwrap_or_default();
        if keys.len() > 32 {
            break;
        }
        if let Some((shape_addr, shape_ver)) = shape_id {
            proto_method_cache_store(&c, shape_addr, shape_ver, epoch, &keys);
        }
        for key in keys {
            let PropertyKey::String(key_str) = &key else {
                continue;
            };
            if seen[..seen_len].iter().any(|k| k.as_ref() == Some(key_str)) {
                continue;
            }
            if seen_len >= seen.len() {
                return count;
            }
            seen[seen_len] = Some(key_str.clone());
            seen_len += 1;
            if count >= max {
                return count;
            }
            let own_shadow = o
                .try_borrow()
                .map(|b| b.properties().get(&key).is_some())
                .unwrap_or(true);
            if own_shadow {
                continue;
            }
            if key_str.len() > NEW_OBJ_KEY_WORDS * 2 {
                continue;
            }
            let Some((_, _, slot, _, val)) = c.ks_own_data_slot(&key) else {
                continue;
            };
            let base = 6 + (start + count) * NEW_OBJ_ENTRY_WORDS;
            if emit_proto_method_entry(handle, base, key_str, &val, ctx) {
                mark_leased_key(key_str);
                builder.record_entry(proto_idx, base, slot, handle, key_str, &val);
                count += 1;
            }
        }
        cur = c.prototype();
    }
    if let Some((inst_shape_addr, inst_shape_ver)) = inst_shape {
        if builder.cacheable && builder.count == count {
            let pack = ProtoMethodPack {
                key: ProtoMethodPackKey {
                    inst_shape_addr,
                    inst_shape_ver,
                    proto_shape_addr: proto_shape.0,
                    proto_shape_ver: proto_shape.1,
                    epoch,
                    start: start as u8,
                },
                proto_count: builder.proto_count as u8,
                count: count as u8,
                bound_handle: builder.bound_handle,
                words: std::mem::take(&mut builder.words),
                key_hashes: builder.key_hashes,
                checks: builder.checks,
                protos: builder.protos,
            };
            PROTO_METHOD_PACK_CACHE.with(|cell| {
                let mut cache = cell.borrow_mut();
                let slot = cache.next & (PROTO_METHOD_PACK_CACHE_SLOTS - 1);
                cache.next = cache.next.wrapping_add(1);
                cache.slots[slot] = Some(pack);
            });
        }
    }
    count
}

fn ensure_js_proxy_factory() -> bool {
    if !weak_available() || !JS_FACTORY_READY.with(Cell::get) {
        return false;
    }
    if SHARED_HANDLER.with(|c| c.borrow().is_some()) {
        return true;
    }
    shared_handler();
    true
}

fn finish_new_boa_object(o: &JsObject, ctx: &mut Context) -> f64 {
    invalidate_plan_env_weak(o);
    let handle = pin_boa(o.clone());
    let own_count = prepare_new_obj_props(o);
    let slot = boa_v8_push(JsValue::UNDEFINED);
    boa_v8_stamp(o, slot);
    BOA_V8_PIN.with(|m| m.borrow_mut().insert(slot, handle));
    PIN_WRAPPER.with(|m| m.borrow_mut().insert(handle, PinWrapper::Slot(slot)));
    CC.with(|s| s.borrow_mut().wrapper_gen += 1);
    let method_count = prepare_proto_method_entries(o, handle, own_count, ctx);
    let count = own_count + method_count;
    BRIDGE_NEW_OBJ[0].store(handle as u32, Ordering::Relaxed);
    BRIDGE_NEW_OBJ[1].store((handle >> 32) as u32, Ordering::Relaxed);
    BRIDGE_NEW_OBJ[2].store(slot as u32, Ordering::Relaxed);
    BRIDGE_NEW_OBJ[3].store((slot >> 32) as u32, Ordering::Relaxed);
    BRIDGE_NEW_OBJ[4].store(u32::from(o.is_array()), Ordering::Relaxed);
    BRIDGE_NEW_OBJ[5].store(count as u32, Ordering::Relaxed);
    BRIDGE_RET_META[2].store(V8_RET_NEW_BOA_OBJ, Ordering::Relaxed);
    BRIDGE_RET_META[3].store(BRIDGE_NEW_OBJ.as_ptr() as u32, Ordering::Relaxed);
    f64::NAN
}

thread_local! {
    static BRIDGE_RET_VAL: RefCell<JsValue> = const { RefCell::new(JsValue::UNDEFINED) };
}

pub(crate) fn bridge_take_ret() -> JsValue {
    BRIDGE_RET_VAL.with(|c| c.replace(JsValue::UNDEFINED))
}

#[inline]
fn store_bridge_ret_val(js: JsValue) {
    BRIDGE_RET_VAL.with(|c| *c.borrow_mut() = js);
}

#[inline]
fn finish_tramp_undefined() -> f64 {
    store_bridge_ret_val(JsValue::UNDEFINED);
    store_v8_ret_meta(V8_RET_UNDEFINED, 0)
}

#[inline]
fn boa_number_f64(v: &BoaValue) -> Option<f64> {
    v.as_number().filter(|n| !n.is_nan())
}

#[inline]
fn finish_v8_ret_js(js: JsValue, slot: Option<u32>) -> f64 {
    if js.is_undefined() {
        return store_v8_ret_meta(V8_RET_UNDEFINED, 0);
    }
    if js.is_null() {
        return store_v8_ret_meta(V8_RET_NULL, 0);
    }
    if let Some(b) = js.as_bool() {
        return store_v8_ret_meta(if b { V8_RET_TRUE } else { V8_RET_FALSE }, 0);
    }
    if let Some(n) = js.as_f64() {
        if !n.is_nan() {
            return n;
        }
        return store_v8_ret_meta(V8_RET_NAN, 0);
    }
    if let Some(slot) = slot {
        store_bridge_ret_val(js);
        return store_v8_ret_meta(V8_RET_V8_SLOT, u64::from(slot));
    }
    store_bridge_ret_val(js);
    store_v8_ret_meta(V8_RET_COMPLEX, 0)
}

#[inline]
fn finish_v8_ret_slot(slot: u64, js: JsValue) -> f64 {
    store_bridge_ret_val(js);
    store_v8_ret_meta(V8_RET_BOA_PROXY, slot)
}

#[inline(never)]
fn finish_v8_ret_v8_handle(h: u64) -> f64 {
    let js = get_v8(h);
    finish_v8_ret_js(js, fast_v8_slot(h))
}

#[inline(never)]
fn finish_v8_ret_object_general(o: &JsObject, ctx: &mut Context) -> f64 {
    maybe_drain_v8_releases();
    if let Some(h) = bridged_v8_handle(o, ctx) {
        return finish_v8_ret_v8_handle(h);
    }
    if let Some((slot, js)) = boa_v8_lookup_slot(o, ctx) {
        return finish_v8_ret_slot(slot, js);
    }
    if o.is_callable() {
        if let Some(v8) = boa_callable_intrinsic(o, ctx) {
            return finish_v8_ret_js(v8, None);
        }
        let (p, slot) = boa_callable_mint(o, ctx);
        return finish_v8_ret_slot(slot, p);
    }
    if (o.is_ordinary() || o.is_array())
        && boa_v8_slot_only(o, ctx).is_none()
        && ensure_js_proxy_factory()
    {
        flush_boa_to_v8_leases();
        return finish_new_boa_object(o, ctx);
    }
    let (p, slot) = boa_to_v8_object_with_slot(o, ctx);
    finish_v8_ret_slot(slot, p)
}

fn boa_str_to_v8_uses_buf(s: &JsString) -> bool {
    matches!(s.as_str().variant(), JsStrVariant::Latin1(bytes)
        if bytes.is_ascii() && (65..=BRIDGE_ASCII_MAX).contains(&bytes.len()))
}

#[inline(never)]
fn finish_string_ret(s: &JsString) -> f64 {
    drain_v8_releases();
    if let Some(id) = boa_string_intern_id(s) {
        return store_v8_ret_meta(V8_RET_CACHED_STR, u64::from(id));
    }
    if s.is_empty() {
        return store_v8_ret_meta(V8_RET_SCRATCH_STR, 0);
    }
    if s.len() <= V8_LEASE_STRING_MAX {
        flush_dirty_boa_to_v8_if_any();
        let (tag, len) = write_boa_string_buf(s, 0);
        let new_id = if s.len() <= STR_INTERN_AUTO_MAX_LEN
            && str_intern_has_room()
            && str_seen_twice_rust(s)
        {
            alloc_rust_str_id(s).unwrap_or(0)
        } else {
            0
        };
        return store_v8_ret_meta(
            V8_RET_SCRATCH_STR,
            u64::from((new_id << 20) | (tag << 16) | len),
        );
    }
    if boa_str_to_v8_uses_buf(s) {
        flush_dirty_boa_to_v8_if_any();
    }
    let js = boa_str_to_v8(s);
    store_bridge_ret_val(js);
    store_v8_ret_meta(V8_RET_COMPLEX, 0)
}

#[inline]
fn finish_v8_ret_scalar_variant(v: &BoaValue) -> Option<f64> {
    match v.variant() {
        JsVariant::Undefined => {
            drain_v8_releases();
            Some(store_v8_ret_meta(V8_RET_UNDEFINED, 0))
        }
        JsVariant::Null => {
            drain_v8_releases();
            Some(store_v8_ret_meta(V8_RET_NULL, 0))
        }
        JsVariant::Boolean(b) => {
            drain_v8_releases();
            Some(store_v8_ret_meta(
                if b { V8_RET_TRUE } else { V8_RET_FALSE },
                0,
            ))
        }
        JsVariant::Integer32(i) => Some(f64::from(i)),
        JsVariant::Float64(r) if !r.is_nan() => Some(r),
        JsVariant::Float64(_) => {
            drain_v8_releases();
            Some(store_v8_ret_meta(V8_RET_NAN, 0))
        }
        JsVariant::String(s) => Some(finish_string_ret(&s)),
        _ => None,
    }
}

#[inline(never)]
fn finish_v8_ret_get_value(bv: &BoaValue, inherited: bool, handle: u64, ctx: &mut Context) -> f64 {
    if let Some(r) = finish_v8_ret_scalar_variant(bv) {
        return r;
    }
    let Some(fobj) = bv.as_object() else {
        let js = boa_to_v8(bv, ctx);
        return finish_v8_ret_js(js, None);
    };
    if fobj.is_callable() {
        if let Some(h) = bridged_v8_handle(&fobj, ctx) {
            return finish_v8_ret_v8_handle(h);
        }
        if let Some(v8) = boa_intrinsic_ctor_name(&fobj, ctx).and_then(v8_intrinsic) {
            return finish_v8_ret_js(v8, None);
        }
        if inherited || fobj.is_constructor() {
            return finish_v8_ret_object_general(&fobj, ctx);
        }
        if let Some(r) = finish_new_boa_method(&fobj, handle) {
            return r;
        }
        let (js, slot) = make_boa_method_trampoline(fobj, handle, ctx);
        if let Some(slot) = slot {
            return store_v8_ret_meta(V8_RET_BOA_PROXY, slot);
        }
        return finish_v8_ret_js(js, None);
    }
    finish_v8_ret_object_general(&fobj, ctx)
}

#[inline(never)]
fn finish_tramp_num_or_val(v: BoaValue, ctx: &mut Context) -> f64 {
    if let Some(r) = finish_v8_ret_scalar_variant(&v) {
        return r;
    }
    match v.variant() {
        JsVariant::Object(o) => finish_v8_ret_object_general(&o, ctx),
        _ => {
            let js = boa_to_v8(&v, ctx);
            finish_v8_ret_js(js, None)
        }
    }
}

#[cold]
#[inline(never)]
fn finish_tramp_error(e: &JsError, ctx: &mut Context) -> Result<JsValue, JsValue> {
    mark_needs_heal();
    if boa_strict() {
        Err(error_to_v8(e, ctx))
    } else {
        Ok(JsValue::UNDEFINED)
    }
}

fn finish_tramp_call(res: JsResult<BoaValue>, ctx: &mut Context) -> Result<JsValue, JsValue> {
    match res {
        Ok(res) => Ok(boa_to_v8(&res, ctx)),
        Err(e) => finish_tramp_error(&e, ctx),
    }
}

#[inline(never)]
fn finish_tramp_num_call(res: JsResult<BoaValue>, ctx: &mut Context) -> Result<f64, JsValue> {
    match res {
        Ok(v) => Ok(finish_tramp_num_or_val(v, ctx)),
        Err(e) => match finish_tramp_error(&e, ctx) {
            Ok(v) => Ok(finish_v8_ret_js(v, None)),
            Err(e) => Err(e),
        },
    }
}

#[cold]
#[inline(never)]
fn finish_v8_ret_throw(err: JsValue) -> f64 {
    store_bridge_ret_val(err);
    store_v8_ret_meta(V8_RET_THROW, 0)
}

// Pure-scalar exports cannot use wasm-bindgen catch; errors ride meta tag 8 and take_ret.
#[inline(never)]
fn finish_scalar_call(res: JsResult<BoaValue>, ctx: &mut Context) -> f64 {
    match res {
        Ok(v) => finish_tramp_num_or_val(v, ctx),
        Err(e) => match finish_tramp_error(&e, ctx) {
            Ok(v) => finish_v8_ret_js(v, None),
            Err(err) => finish_v8_ret_throw(err),
        },
    }
}

thread_local! {
    static HAS_INSTANCE_PK: PropertyKey = PropertyKey::Symbol(JsSymbol::has_instance());
    static PROTOTYPE_PK: PropertyKey = PropertyKey::String(js_string!("prototype"));
}

fn is_boa_intrinsic_has_instance(jsfn: &JsObject, ctx: &Context) -> bool {
    if !jsfn.is::<boa_engine::native_function::NativeFunctionObject>() {
        return false;
    }
    let fproto = ctx.intrinsics().constructors().function().prototype();
    HAS_INSTANCE_PK.with(|pk| {
        own_data_with(&fproto, pk, |v| {
            v.as_object().is_some_and(|o| JsObject::equals(&o, jsfn))
        })
        .unwrap_or(false)
    })
}

// OrdinaryHasInstance only reads data prototypes and object links; skip the epoch bump when
// both operands are ordinary Boa objects with no accessor or proxy in the walked chain.
fn has_instance_call_cannot_mutate(this: &BoaValue, args: &[BoaValue]) -> bool {
    let Some(this_obj) = this.as_object() else {
        return false;
    };
    if this_obj.is::<BoaProxy>() || !this_obj.is_callable() {
        return false;
    }
    let own_proto = PROTOTYPE_PK
        .with(|pk| own_data_with(&this_obj, pk, |v| v.as_object().is_some()).unwrap_or(false));
    if !own_proto {
        return false;
    }
    let Some(arg) = args.first() else {
        return true;
    };
    let Some(obj) = arg.as_object() else {
        return true;
    };
    !boa_chain_has_proxy(&obj)
}

#[inline]
fn invalidate_v8_lease_key_chaperoned(ctx: &mut Context, key: &JsString) {
    let _g = set_context_ptr(ctx as *mut Context);
    let js_key = boa_str_to_v8(key);
    __ks_boa_lease_invalidate_key(&js_key);
}

#[inline]
fn apply_small_plan_mutation(
    mutated: bool,
    scoped: bool,
    keys: &[Option<JsString>; 2],
    ctx: &mut Context,
) {
    if !mutated {
        return;
    }
    if !scoped {
        flush_pending_and_bump_epoch_chaperoned(ctx);
        return;
    }
    let state = lease_state();
    if state == 0 {
        return;
    }
    if state & V8_LEASE_DIRTY != 0 {
        flush_pending_and_bump_epoch_chaperoned(ctx);
        return;
    }
    debug_assert!(state & V8_LEASE_LIVE != 0);
    for key in keys.iter().flatten() {
        if v8_lease_key_maybe_live(state, key) {
            invalidate_v8_lease_key_chaperoned(ctx, key);
        }
    }
}

#[inline]
fn finish_small_plan_hit(
    value: BoaValue,
    mutated: bool,
    scoped: bool,
    keys: &[Option<JsString>; 2],
    ctx: &mut Context,
) -> f64 {
    apply_small_plan_mutation(mutated, scoped, keys, ctx);
    match value.variant() {
        JsVariant::Integer32(i) => f64::from(i),
        JsVariant::Float64(r) if !r.is_nan() => r,
        _ => finish_scalar_call(Ok(value), ctx),
    }
}

// Pure small-plan calls keep V8->Boa leases alive; scoped writes drop only the touched keys.
#[inline(never)]
fn finish_scalar_boa_call(
    jsfn: &JsObject,
    this: &BoaValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> f64 {
    let mut mutation_keys: [Option<JsString>; 2] = [None, None];
    if let Some((value, mutated, scoped)) =
        jsfn.ks_try_call_small_scalar_plan_purity(this, args, ctx, &mut mutation_keys)
    {
        return finish_small_plan_hit(value, mutated, scoped, &mutation_keys, ctx);
    }
    if is_boa_intrinsic_has_instance(jsfn, ctx) && has_instance_call_cannot_mutate(this, args) {
        return finish_scalar_call(jsfn.call_fast(this, args, ctx), ctx);
    }
    flush_pending_and_bump_epoch_chaperoned(ctx);
    finish_scalar_call(jsfn.call_fast(this, args, ctx), ctx)
}

enum BorrowedSmallPlan {
    Hit {
        value: BoaValue,
        mutated: bool,
        scoped: bool,
    },
    ThisMiss,
    PlanMiss,
    NotCallable,
}

#[inline]
fn borrowed_small_plan(
    jsfn: &JsObject,
    args: &[BoaValue],
    ctx: &mut Context,
    keys: &mut [Option<JsString>; 2],
) -> BorrowedSmallPlan {
    if !jsfn.is_callable() {
        return BorrowedSmallPlan::NotCallable;
    }
    match jsfn.ks_try_call_small_scalar_plan_lazy_this(args, ctx, |_| None, keys) {
        SmallCallOutcome::Hit {
            value,
            mutated,
            scoped,
        } => BorrowedSmallPlan::Hit {
            value,
            mutated,
            scoped,
        },
        SmallCallOutcome::ThisMiss => BorrowedSmallPlan::ThisMiss,
        SmallCallOutcome::PlanMiss => BorrowedSmallPlan::PlanMiss,
    }
}

#[inline]
fn small_scalar_callable(handle: u64) -> bool {
    with_boa_ref(handle, |jsfn| jsfn.is_callable()).unwrap_or(false)
}

#[cold]
#[inline(never)]
fn finish_scalar_arg_miss(fn_handle: u64) -> f64 {
    if small_scalar_callable(fn_handle) {
        store_v8_ret_meta(V8_RET_SCALAR_MISS, 0)
    } else {
        finish_tramp_undefined()
    }
}

// Runs the small plan under a shared `BOA` borrow, dropping it before mutation or fallback.
#[inline(never)]
fn finish_bridge_scalar_plan(
    fn_handle: u64,
    args: &[BoaValue],
    resolve_this: impl FnOnce(&mut Context) -> Option<BoaValue>,
    ctx: &mut Context,
) -> f64 {
    let mut keys: [Option<JsString>; 2] = [None, None];
    let mut miss_jsfn: Option<JsObject> = None;
    let first = with_boa_ref(fn_handle, |jsfn| {
        match borrowed_small_plan(jsfn, args, ctx, &mut keys) {
            BorrowedSmallPlan::Hit {
                value,
                mutated,
                scoped,
            } => BorrowedSmallPlan::Hit {
                value,
                mutated,
                scoped,
            },
            BorrowedSmallPlan::ThisMiss => BorrowedSmallPlan::ThisMiss,
            BorrowedSmallPlan::NotCallable => BorrowedSmallPlan::NotCallable,
            BorrowedSmallPlan::PlanMiss => {
                miss_jsfn = Some(jsfn.clone());
                BorrowedSmallPlan::PlanMiss
            }
        }
    });
    match first {
        Some(BorrowedSmallPlan::Hit {
            value,
            mutated,
            scoped,
        }) => finish_small_plan_hit(value, mutated, scoped, &keys, ctx),
        Some(BorrowedSmallPlan::PlanMiss) => {
            let Some(this) = resolve_this(ctx) else {
                return store_v8_ret_meta(V8_RET_SCALAR_MISS, 0);
            };
            let Some(jsfn) = miss_jsfn else {
                return finish_tramp_undefined();
            };
            finish_scalar_boa_call(&jsfn, &this, args, ctx)
        }
        Some(BorrowedSmallPlan::ThisMiss) => {
            let Some(this) = resolve_this(ctx) else {
                return store_v8_ret_meta(V8_RET_SCALAR_MISS, 0);
            };
            let mut hit: Option<(BoaValue, bool, bool)> = None;
            let mut miss_jsfn2: Option<JsObject> = None;
            let _ = with_boa_ref(fn_handle, |jsfn| {
                if let Some((value, mutated, scoped)) =
                    jsfn.ks_try_call_small_scalar_plan_purity(&this, args, ctx, &mut keys)
                {
                    hit = Some((value, mutated, scoped));
                } else {
                    miss_jsfn2 = Some(jsfn.clone());
                }
            });
            if let Some((value, mutated, scoped)) = hit {
                return finish_small_plan_hit(value, mutated, scoped, &keys, ctx);
            }
            let Some(jsfn) = miss_jsfn2 else {
                return finish_tramp_undefined();
            };
            finish_scalar_boa_call(&jsfn, &this, args, ctx)
        }
        Some(BorrowedSmallPlan::NotCallable) | None => finish_tramp_undefined(),
    }
}

enum MethodPlanOutcome {
    Hit {
        value: BoaValue,
        mutated: bool,
        scoped: bool,
    },
    PlanMiss {
        jsfn: JsObject,
        direct_this: Option<BoaValue>,
    },
    ThisMiss,
    NotCallable,
}

// One BOA borrow resolves the callee, receiver and small plan; the borrow drops before
// mutation or fallback. Receiver resolution mirrors `method_receiver_scalar`.
#[inline(never)]
fn finish_bridge_method_plan(
    fn_handle: u64,
    recv_handle: u64,
    this_tag: u32,
    this_num: f64,
    args: &[BoaValue],
    ctx: &mut Context,
) -> f64 {
    let mut keys: [Option<JsString>; 2] = [None, None];
    let boa_this_handle = if this_tag == V8_KIND_UNDEFINED {
        Some(recv_handle)
    } else if this_tag == V8_KIND_OUR_BOA {
        Some(this_num as u64)
    } else {
        None
    };
    if HAS_WEAK_BOA.with(Cell::get) {
        cc_touch_pin(fn_handle);
        if let Some(th) = boa_this_handle {
            cc_touch_pin(th);
        }
    }
    let outcome = BOA.with(|cell| {
        let slab = cell.borrow();
        let Some(jsfn) = slab.get_ref(fn_handle) else {
            return MethodPlanOutcome::NotCallable;
        };
        if !jsfn.is_callable() {
            return MethodPlanOutcome::NotCallable;
        }
        let direct_this = boa_this_handle
            .and_then(|h| slab.get(h))
            .map(BoaValue::from);
        let plan = jsfn.ks_try_call_small_scalar_plan_lazy_this(
            args,
            ctx,
            |_| direct_this.clone(),
            &mut keys,
        );
        match plan {
            SmallCallOutcome::Hit {
                value,
                mutated,
                scoped,
            } => MethodPlanOutcome::Hit {
                value,
                mutated,
                scoped,
            },
            SmallCallOutcome::ThisMiss => MethodPlanOutcome::ThisMiss,
            SmallCallOutcome::PlanMiss => MethodPlanOutcome::PlanMiss {
                jsfn: jsfn.clone(),
                direct_this,
            },
        }
    });
    match outcome {
        MethodPlanOutcome::Hit {
            value,
            mutated,
            scoped,
        } => finish_small_plan_hit(value, mutated, scoped, &keys, ctx),
        MethodPlanOutcome::NotCallable => finish_tramp_undefined(),
        MethodPlanOutcome::PlanMiss { jsfn, direct_this } => {
            let this = match this_tag {
                V8_KIND_UNDEFINED => Some(direct_this.unwrap_or_else(BoaValue::undefined)),
                V8_KIND_OUR_BOA => direct_this,
                _ => method_receiver_scalar(this_tag, this_num, recv_handle, ctx),
            };
            let Some(this) = this else {
                return store_v8_ret_meta(V8_RET_SCALAR_MISS, 0);
            };
            finish_scalar_boa_call(&jsfn, &this, args, ctx)
        }
        MethodPlanOutcome::ThisMiss => {
            let Some(this) = method_receiver_scalar(this_tag, this_num, recv_handle, ctx) else {
                return store_v8_ret_meta(V8_RET_SCALAR_MISS, 0);
            };
            let mut hit: Option<(BoaValue, bool, bool)> = None;
            let mut miss_jsfn: Option<JsObject> = None;
            let _ = with_boa_ref(fn_handle, |jsfn| {
                if let Some((value, mutated, scoped)) =
                    jsfn.ks_try_call_small_scalar_plan_purity(&this, args, ctx, &mut keys)
                {
                    hit = Some((value, mutated, scoped));
                } else {
                    miss_jsfn = Some(jsfn.clone());
                }
            });
            if let Some((value, mutated, scoped)) = hit {
                return finish_small_plan_hit(value, mutated, scoped, &keys, ctx);
            }
            let Some(jsfn) = miss_jsfn else {
                return finish_tramp_undefined();
            };
            finish_scalar_boa_call(&jsfn, &this, args, ctx)
        }
    }
}

// Scalar call tags `this=undefined, a0=OUR_BOA` and optionally `a1=NUMBER`.
const SCALAR_TAGS_OUR_BOA_A0: u32 = V8_KIND_UNDEFINED | (V8_KIND_OUR_BOA << 4);
const SCALAR_TAGS_OUR_BOA_A0_NUM_A1: u32 = SCALAR_TAGS_OUR_BOA_A0 | (V8_KIND_NUMBER << 8);

enum OurBoaPlanOutcome {
    Hit {
        value: BoaValue,
        mutated: bool,
        scoped: bool,
    },
    Miss {
        jsfn: JsObject,
        a0: BoaValue,
    },
    ArgMiss,
    NotCallable,
}

// One `BOA` borrow resolves the callee and OUR_BOA argument and runs the small plan
// with undefined `this`; the borrow drops before mutation or fallback.
fn run_our_boa_small_plan(
    fn_handle: u64,
    a0_num: f64,
    a1_num: Option<f64>,
    ctx: &mut Context,
    keys: &mut [Option<JsString>; 2],
) -> OurBoaPlanOutcome {
    if HAS_WEAK_BOA.with(Cell::get) {
        cc_touch_pin(fn_handle);
    }
    maybe_drain_v8_releases();
    if HAS_WEAK_BOA.with(Cell::get) {
        cc_touch_pin(fn_handle);
        cc_touch_pin(a0_num as u64);
    }
    BOA.with(|t| {
        let slab = t.borrow();
        let Some(jsfn) = slab.get_ref(fn_handle) else {
            return OurBoaPlanOutcome::NotCallable;
        };
        if !jsfn.is_callable() {
            return OurBoaPlanOutcome::NotCallable;
        }
        let Some(a0_obj) = slab.get(a0_num as u64) else {
            return OurBoaPlanOutcome::ArgMiss;
        };
        let args = [
            BoaValue::from(a0_obj),
            BoaValue::from(a1_num.unwrap_or(0.0)),
        ];
        let args: &[BoaValue] = if a1_num.is_some() { &args } else { &args[..1] };
        match jsfn.ks_try_call_small_scalar_plan_lazy_this(
            args,
            ctx,
            |_| Some(BoaValue::undefined()),
            keys,
        ) {
            SmallCallOutcome::Hit {
                value,
                mutated,
                scoped,
            } => OurBoaPlanOutcome::Hit {
                value,
                mutated,
                scoped,
            },
            SmallCallOutcome::ThisMiss | SmallCallOutcome::PlanMiss => OurBoaPlanOutcome::Miss {
                jsfn: jsfn.clone(),
                a0: args[0].clone(),
            },
        }
    })
}

fn v8_to_boa_tagged_inner(tag: u32, num: f64, v: JsValue, ctx: &mut Context) -> BoaValue {
    match tag {
        V8_KIND_UNDEFINED => BoaValue::undefined(),
        V8_KIND_NULL => BoaValue::null(),
        V8_KIND_FALSE => BoaValue::from(false),
        V8_KIND_TRUE => BoaValue::from(true),
        V8_KIND_NUMBER => BoaValue::from(num),
        V8_KIND_CACHED_STR => match cached_boa_string(num as u32) {
            Some(s) => BoaValue::from(s),
            None => v8_to_boa_fallback_rest(v, None, ctx),
        },
        V8_KIND_OUR_BOA => match get_boa(num as u64) {
            Some(o) => o.into(),
            None => v8_to_boa_fallback_rest(v, None, ctx),
        },
        V8_KIND_WEAK_BOA => match weak_boa_get(num as u64) {
            Some(o) => {
                if CC_ACTIVE.with(Cell::get) {
                    if let Some(n) = bridged_v8_handle(&o, ctx) {
                        cc_touch_v8(n);
                    }
                }
                o.into()
            }
            None => v8_to_boa_fallback_rest(v, None, ctx),
        },
        V8_KIND_V8_FN => match validate_pinned_v8_fn(num as u64) {
            Some(h) => v8_fn_to_boa_proxy_with_handle(h, None, ctx).into(),
            None => v8_function_to_boa(&v, None, ctx),
        },
        _ => v8_to_boa_kind(tag, v, None, ctx),
    }
}

fn v8_to_boa_tagged(tag: u32, num: f64, v: JsValue, ctx: &mut Context) -> BoaValue {
    maybe_drain_v8_releases();
    v8_to_boa_tagged_inner(tag, num, v, ctx)
}

#[inline(never)]
pub(crate) fn bridge_call0(
    handle: f64,
    this_tag: u32,
    this_num: f64,
    this_v8: JsValue,
) -> Result<f64, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(jsfn) = get_boa(handle as u64).filter(|o| o.is_callable()) else {
            return Ok(finish_tramp_undefined());
        };
        let this_boa = v8_to_boa_tagged(this_tag, this_num, this_v8, ctx);
        let res = jsfn.call_fast(&this_boa, &[], ctx);
        finish_tramp_num_call(res, ctx)
    })
    .unwrap_or_else(|| Ok(finish_tramp_undefined()))
}

#[inline(never)]
pub(crate) fn bridge_call1(
    handle: f64,
    tags: u32,
    this_num: f64,
    this_v8: JsValue,
    a0_num: f64,
    a0: JsValue,
) -> Result<f64, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(jsfn) = get_boa(handle as u64).filter(|o| o.is_callable()) else {
            return Ok(finish_tramp_undefined());
        };
        let this_boa = v8_to_boa_tagged(tags & 0xf, this_num, this_v8, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let res = jsfn.call_fast(&this_boa, &[b0], ctx);
        finish_tramp_num_call(res, ctx)
    })
    .unwrap_or_else(|| Ok(finish_tramp_undefined()))
}

#[inline(never)]
pub(crate) fn bridge_call2(
    handle: f64,
    tags: u32,
    this_num: f64,
    this_v8: JsValue,
    a0_num: f64,
    a0: JsValue,
    a1_num: f64,
    a1: JsValue,
) -> Result<f64, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(jsfn) = get_boa(handle as u64).filter(|o| o.is_callable()) else {
            return Ok(finish_tramp_undefined());
        };
        let this_boa = v8_to_boa_tagged(tags & 0xf, this_num, this_v8, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let b1 = v8_to_boa_tagged((tags >> 8) & 0xf, a1_num, a1, ctx);
        let res = jsfn.call_fast(&this_boa, &[b0, b1], ctx);
        finish_tramp_num_call(res, ctx)
    })
    .unwrap_or_else(|| Ok(finish_tramp_undefined()))
}

#[inline(never)]
pub(crate) fn bridge_call3(
    handle: f64,
    tags: u32,
    this_num: f64,
    this_v8: JsValue,
    a0_num: f64,
    a0: JsValue,
    a1_num: f64,
    a1: JsValue,
    a2_num: f64,
    a2: JsValue,
) -> Result<f64, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(jsfn) = get_boa(handle as u64).filter(|o| o.is_callable()) else {
            return Ok(finish_tramp_undefined());
        };
        let this_boa = v8_to_boa_tagged(tags & 0xf, this_num, this_v8, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let b1 = v8_to_boa_tagged((tags >> 8) & 0xf, a1_num, a1, ctx);
        let b2 = v8_to_boa_tagged((tags >> 12) & 0xf, a2_num, a2, ctx);
        let res = jsfn.call_fast(&this_boa, &[b0, b1, b2], ctx);
        finish_tramp_num_call(res, ctx)
    })
    .unwrap_or_else(|| Ok(finish_tramp_undefined()))
}

#[inline]
fn v8_to_boa_scalar_arg(tag: u32, num: f64, ctx: &mut Context) -> Option<BoaValue> {
    match tag {
        V8_KIND_UNDEFINED => Some(BoaValue::undefined()),
        V8_KIND_NULL => Some(BoaValue::null()),
        V8_KIND_FALSE => Some(BoaValue::from(false)),
        V8_KIND_TRUE => Some(BoaValue::from(true)),
        V8_KIND_NUMBER => Some(BoaValue::from(num)),
        V8_KIND_CACHED_STR => cached_boa_string(num as u32).map(BoaValue::from),
        V8_KIND_OUR_BOA => get_boa(num as u64).map(BoaValue::from),
        V8_KIND_WEAK_BOA => weak_boa_get(num as u64).map(|o| {
            if CC_ACTIVE.with(Cell::get) {
                if let Some(n) = bridged_v8_handle(&o, ctx) {
                    cc_touch_v8(n);
                }
            }
            o.into()
        }),
        V8_KIND_V8_FN => validate_pinned_v8_fn(num as u64)
            .map(|h| v8_fn_to_boa_proxy_with_handle(h, None, ctx).into()),
        _ => None,
    }
}

#[inline]
fn method_receiver_scalar(
    this_tag: u32,
    this_num: f64,
    recv_handle: u64,
    ctx: &mut Context,
) -> Option<BoaValue> {
    if this_tag == V8_KIND_UNDEFINED {
        return Some(
            get_boa(recv_handle)
                .map(Into::into)
                .unwrap_or_else(BoaValue::undefined),
        );
    }
    v8_to_boa_scalar_arg(this_tag, this_num, ctx)
}

#[inline(never)]
pub(crate) fn bridge_call_s0(handle: f64, this_tag: u32, this_num: f64) -> f64 {
    with_context_keep_lease(|ctx| {
        heal_at_entry(ctx);
        let fn_handle = handle as u64;
        if HAS_WEAK_BOA.with(Cell::get) {
            cc_touch_pin(fn_handle);
        }
        maybe_drain_v8_releases();
        finish_bridge_scalar_plan(
            fn_handle,
            &[],
            |ctx| v8_to_boa_scalar_arg(this_tag, this_num, ctx),
            ctx,
        )
    })
    .unwrap_or_else(finish_tramp_undefined)
}

#[inline(never)]
pub(crate) fn bridge_call_s1(handle: f64, tags: u32, this_num: f64, a0_num: f64) -> f64 {
    with_context_keep_lease(|ctx| {
        heal_at_entry(ctx);
        let fn_handle = handle as u64;
        if tags == SCALAR_TAGS_OUR_BOA_A0 {
            let mut keys: [Option<JsString>; 2] = [None, None];
            return match run_our_boa_small_plan(fn_handle, a0_num, None, ctx, &mut keys) {
                OurBoaPlanOutcome::Hit {
                    value,
                    mutated,
                    scoped,
                } => finish_small_plan_hit(value, mutated, scoped, &keys, ctx),
                OurBoaPlanOutcome::Miss { jsfn, a0 } => {
                    let args = [a0];
                    finish_scalar_boa_call(&jsfn, &BoaValue::undefined(), &args, ctx)
                }
                OurBoaPlanOutcome::ArgMiss => store_v8_ret_meta(V8_RET_SCALAR_MISS, 0),
                OurBoaPlanOutcome::NotCallable => finish_tramp_undefined(),
            };
        }
        if HAS_WEAK_BOA.with(Cell::get) {
            cc_touch_pin(fn_handle);
        }
        maybe_drain_v8_releases();
        let Some(b0) = v8_to_boa_scalar_arg((tags >> 4) & 0xf, a0_num, ctx) else {
            return finish_scalar_arg_miss(fn_handle);
        };
        finish_bridge_scalar_plan(
            fn_handle,
            &[b0],
            |ctx| v8_to_boa_scalar_arg(tags & 0xf, this_num, ctx),
            ctx,
        )
    })
    .unwrap_or_else(finish_tramp_undefined)
}

#[inline(never)]
pub(crate) fn bridge_call_s2(
    handle: f64,
    tags: u32,
    this_num: f64,
    a0_num: f64,
    a1_num: f64,
) -> f64 {
    with_context_keep_lease(|ctx| {
        heal_at_entry(ctx);
        let fn_handle = handle as u64;
        if tags == SCALAR_TAGS_OUR_BOA_A0_NUM_A1 {
            let mut keys: [Option<JsString>; 2] = [None, None];
            let outcome = run_our_boa_small_plan(fn_handle, a0_num, Some(a1_num), ctx, &mut keys);
            return match outcome {
                OurBoaPlanOutcome::Hit {
                    value,
                    mutated,
                    scoped,
                } => finish_small_plan_hit(value, mutated, scoped, &keys, ctx),
                OurBoaPlanOutcome::Miss { jsfn, a0 } => {
                    let args = [a0, BoaValue::from(a1_num)];
                    finish_scalar_boa_call(&jsfn, &BoaValue::undefined(), &args, ctx)
                }
                OurBoaPlanOutcome::ArgMiss => store_v8_ret_meta(V8_RET_SCALAR_MISS, 0),
                OurBoaPlanOutcome::NotCallable => finish_tramp_undefined(),
            };
        }
        if HAS_WEAK_BOA.with(Cell::get) {
            cc_touch_pin(fn_handle);
        }
        maybe_drain_v8_releases();
        let Some(b0) = v8_to_boa_scalar_arg((tags >> 4) & 0xf, a0_num, ctx) else {
            return finish_scalar_arg_miss(fn_handle);
        };
        let Some(b1) = v8_to_boa_scalar_arg((tags >> 8) & 0xf, a1_num, ctx) else {
            return finish_scalar_arg_miss(fn_handle);
        };
        finish_bridge_scalar_plan(
            fn_handle,
            &[b0, b1],
            |ctx| v8_to_boa_scalar_arg(tags & 0xf, this_num, ctx),
            ctx,
        )
    })
    .unwrap_or_else(finish_tramp_undefined)
}

#[inline(never)]
pub(crate) fn bridge_call_s3(
    handle: f64,
    tags: u32,
    this_num: f64,
    a0_num: f64,
    a1_num: f64,
    a2_num: f64,
) -> f64 {
    with_context_keep_lease(|ctx| {
        heal_at_entry(ctx);
        let fn_handle = handle as u64;
        if HAS_WEAK_BOA.with(Cell::get) {
            cc_touch_pin(fn_handle);
        }
        maybe_drain_v8_releases();
        let Some(b0) = v8_to_boa_scalar_arg((tags >> 4) & 0xf, a0_num, ctx) else {
            return finish_scalar_arg_miss(fn_handle);
        };
        let Some(b1) = v8_to_boa_scalar_arg((tags >> 8) & 0xf, a1_num, ctx) else {
            return finish_scalar_arg_miss(fn_handle);
        };
        let Some(b2) = v8_to_boa_scalar_arg((tags >> 12) & 0xf, a2_num, ctx) else {
            return finish_scalar_arg_miss(fn_handle);
        };
        finish_bridge_scalar_plan(
            fn_handle,
            &[b0, b1, b2],
            |ctx| v8_to_boa_scalar_arg(tags & 0xf, this_num, ctx),
            ctx,
        )
    })
    .unwrap_or_else(finish_tramp_undefined)
}

fn bridge_call_many_scalar<const N: usize>(
    handle: f64,
    tags: u32,
    this_num: f64,
    nums: [f64; N],
) -> f64 {
    with_context_keep_lease(|ctx| {
        heal_at_entry(ctx);
        let fn_handle = handle as u64;
        if HAS_WEAK_BOA.with(Cell::get) {
            cc_touch_pin(fn_handle);
        }
        maybe_drain_v8_releases();
        let mut args = [const { BoaValue::undefined() }; N];
        for i in 0..N {
            let Some(value) = v8_to_boa_scalar_arg((tags >> (4 * (i + 1))) & 15, nums[i], ctx)
            else {
                return finish_scalar_arg_miss(fn_handle);
            };
            args[i] = value;
        }
        finish_bridge_scalar_plan(
            fn_handle,
            &args,
            |ctx| v8_to_boa_scalar_arg(tags & 15, this_num, ctx),
            ctx,
        )
    })
    .unwrap_or_else(finish_tramp_undefined)
}

pub(crate) fn bridge_call_s4(
    handle: f64,
    tags: u32,
    this_num: f64,
    a0: f64,
    a1: f64,
    a2: f64,
    a3: f64,
) -> f64 {
    bridge_call_many_scalar::<4>(handle, tags, this_num, [a0, a1, a2, a3])
}

pub(crate) fn bridge_call_s5(
    handle: f64,
    tags: u32,
    this_num: f64,
    a0: f64,
    a1: f64,
    a2: f64,
    a3: f64,
    a4: f64,
) -> f64 {
    bridge_call_many_scalar::<5>(handle, tags, this_num, [a0, a1, a2, a3, a4])
}

#[inline(never)]
pub(crate) fn bridge_call_var(
    handle: f64,
    this_v8: JsValue,
    args_v8: JsValue,
) -> Result<JsValue, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(jsfn) = get_boa(handle as u64).and_then(JsFunction::from_object) else {
            return Ok(JsValue::UNDEFINED);
        };
        let this_boa = v8_to_boa(this_v8, ctx);
        let args = unpack_args(&args_v8, ctx);
        let res = jsfn.call_fast(&this_boa, &args, ctx);
        finish_tramp_call(res, ctx)
    })
    .unwrap_or(Ok(JsValue::UNDEFINED))
}

#[inline(never)]
fn tramp_construct_args(args_v8: &JsValue, ctx: &mut Context) -> Vec<BoaValue> {
    unpack_args(args_v8, ctx)
}

#[inline(never)]
fn tramp_construct_raw(o: &JsObject, args: &[BoaValue], ctx: &mut Context) -> JsResult<JsObject> {
    o.construct(args, None, ctx)
}

#[inline(never)]
fn tramp_construct_success(inst: JsObject, ctx: &mut Context) -> JsValue {
    boa_to_v8(&BoaValue::from(inst), ctx)
}

#[inline(never)]
fn tramp_construct_failure(e: JsError, ctx: &mut Context) -> Result<JsValue, JsValue> {
    mark_needs_heal();
    if boa_strict() {
        return Err(error_to_v8(&e, ctx));
    }
    // Non-strict mode turns the throw into `undefined`; warn so
    // the failure can be traced.
    warn_swallowed_ctor_throw(&e);
    Ok(JsValue::UNDEFINED)
}

fn bridge_construct_scalar<const N: usize>(handle: f64, tags: u32, nums: [f64; N]) -> f64 {
    with_context_keep_lease(|ctx| {
        heal_at_entry(ctx);
        let Some(target) = get_boa(handle as u64) else {
            return finish_tramp_undefined();
        };
        maybe_drain_v8_releases();
        let mut args = [const { BoaValue::undefined() }; N];
        for i in 0..N {
            let Some(value) = v8_to_boa_scalar_arg((tags >> (4 * i)) & 15, nums[i], ctx) else {
                return store_v8_ret_meta(V8_RET_SCALAR_MISS, 0);
            };
            args[i] = value;
        }
        if lease_state() & V8_LEASE_DIRTY == 0 {
            if let Some(instance) = target.ks_try_construct_small_scalar_plan(&args, ctx) {
                if ensure_js_proxy_factory() {
                    return finish_new_boa_object(&instance, ctx);
                }
                return finish_scalar_call(Ok(instance.into()), ctx);
            }
        }
        flush_pending_and_bump_epoch_chaperoned(ctx);
        match tramp_construct_raw(&target, &args, ctx) {
            Ok(instance) => {
                maybe_drain_v8_releases();
                if instance.is_ordinary()
                    && !instance.is_array()
                    && !instance.is_callable()
                    && boa_v8_slot_only(&instance, ctx).is_none()
                    && ensure_js_proxy_factory()
                {
                    flush_boa_to_v8_leases();
                    finish_new_boa_object(&instance, ctx)
                } else {
                    finish_scalar_call(Ok(instance.into()), ctx)
                }
            }
            Err(error) => match tramp_construct_failure(error, ctx) {
                Ok(_) => finish_tramp_undefined(),
                Err(error) => finish_v8_ret_throw(error),
            },
        }
    })
    .unwrap_or_else(finish_tramp_undefined)
}

pub(crate) fn bridge_construct_s0(handle: f64) -> f64 {
    bridge_construct_scalar::<0>(handle, 0, [])
}

pub(crate) fn bridge_construct_s1(handle: f64, tags: u32, a0: f64) -> f64 {
    bridge_construct_scalar::<1>(handle, tags, [a0])
}

pub(crate) fn bridge_construct_s2(handle: f64, tags: u32, a0: f64, a1: f64) -> f64 {
    bridge_construct_scalar::<2>(handle, tags, [a0, a1])
}

pub(crate) fn bridge_construct_s3(handle: f64, tags: u32, a0: f64, a1: f64, a2: f64) -> f64 {
    bridge_construct_scalar::<3>(handle, tags, [a0, a1, a2])
}

#[inline(never)]
fn tramp_construct_invoke(
    o: &JsObject,
    args: &[BoaValue],
    ctx: &mut Context,
) -> Result<JsValue, JsValue> {
    match tramp_construct_raw(o, args, ctx) {
        Ok(inst) => Ok(tramp_construct_success(inst, ctx)),
        Err(e) => tramp_construct_failure(e, ctx),
    }
}

#[inline(never)]
pub(crate) fn bridge_construct_var(handle: f64, args_v8: JsValue) -> Result<JsValue, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(o) = get_boa(handle as u64) else {
            return Ok(JsValue::UNDEFINED);
        };
        let args = tramp_construct_args(&args_v8, ctx);
        tramp_construct_invoke(&o, &args, ctx)
    })
    .unwrap_or(Ok(JsValue::UNDEFINED))
}

#[inline(never)]
pub(crate) fn bridge_method0(
    fn_handle: f64,
    recv_handle: f64,
    this_tag: u32,
    this_num: f64,
    this_v8: JsValue,
) -> Result<f64, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(jsfn) = get_boa(fn_handle as u64).filter(|o| o.is_callable()) else {
            return Ok(finish_tramp_undefined());
        };
        let this = method_receiver_tagged(this_tag, this_num, this_v8, recv_handle as u64, ctx);
        let res = jsfn.call_fast(&this, &[], ctx);
        finish_tramp_num_call(res, ctx)
    })
    .unwrap_or_else(|| Ok(finish_tramp_undefined()))
}

#[inline(never)]
pub(crate) fn bridge_method1(
    fn_handle: f64,
    recv_handle: f64,
    tags: u32,
    this_num: f64,
    this_v8: JsValue,
    a0_num: f64,
    a0: JsValue,
) -> Result<f64, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(jsfn) = get_boa(fn_handle as u64).filter(|o| o.is_callable()) else {
            return Ok(finish_tramp_undefined());
        };
        let this = method_receiver_tagged(tags & 0xf, this_num, this_v8, recv_handle as u64, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let res = jsfn.call_fast(&this, &[b0], ctx);
        finish_tramp_num_call(res, ctx)
    })
    .unwrap_or_else(|| Ok(finish_tramp_undefined()))
}

#[inline(never)]
pub(crate) fn bridge_method2(
    fn_handle: f64,
    recv_handle: f64,
    tags: u32,
    this_num: f64,
    this_v8: JsValue,
    a0_num: f64,
    a0: JsValue,
    a1_num: f64,
    a1: JsValue,
) -> Result<f64, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(jsfn) = get_boa(fn_handle as u64).filter(|o| o.is_callable()) else {
            return Ok(finish_tramp_undefined());
        };
        let this = method_receiver_tagged(tags & 0xf, this_num, this_v8, recv_handle as u64, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let b1 = v8_to_boa_tagged((tags >> 8) & 0xf, a1_num, a1, ctx);
        let res = jsfn.call_fast(&this, &[b0, b1], ctx);
        finish_tramp_num_call(res, ctx)
    })
    .unwrap_or_else(|| Ok(finish_tramp_undefined()))
}

#[inline(never)]
pub(crate) fn bridge_method3(
    fn_handle: f64,
    recv_handle: f64,
    tags: u32,
    this_num: f64,
    this_v8: JsValue,
    a0_num: f64,
    a0: JsValue,
    a1_num: f64,
    a1: JsValue,
    a2_num: f64,
    a2: JsValue,
) -> Result<f64, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(jsfn) = get_boa(fn_handle as u64).filter(|o| o.is_callable()) else {
            return Ok(finish_tramp_undefined());
        };
        let this = method_receiver_tagged(tags & 0xf, this_num, this_v8, recv_handle as u64, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let b1 = v8_to_boa_tagged((tags >> 8) & 0xf, a1_num, a1, ctx);
        let b2 = v8_to_boa_tagged((tags >> 12) & 0xf, a2_num, a2, ctx);
        let res = jsfn.call_fast(&this, &[b0, b1, b2], ctx);
        finish_tramp_num_call(res, ctx)
    })
    .unwrap_or_else(|| Ok(finish_tramp_undefined()))
}

#[inline(never)]
pub(crate) fn bridge_method_s0(
    fn_handle: f64,
    recv_handle: f64,
    this_tag: u32,
    this_num: f64,
) -> f64 {
    with_context_keep_lease(|ctx| {
        heal_at_entry(ctx);
        let handle = fn_handle as u64;
        if HAS_WEAK_BOA.with(Cell::get) {
            cc_touch_pin(handle);
        }
        maybe_drain_v8_releases();
        finish_bridge_method_plan(handle, recv_handle as u64, this_tag, this_num, &[], ctx)
    })
    .unwrap_or_else(finish_tramp_undefined)
}

#[inline(never)]
pub(crate) fn bridge_method_s1(
    fn_handle: f64,
    recv_handle: f64,
    tags: u32,
    this_num: f64,
    a0_num: f64,
) -> f64 {
    with_context_keep_lease(|ctx| {
        heal_at_entry(ctx);
        let handle = fn_handle as u64;
        if HAS_WEAK_BOA.with(Cell::get) {
            cc_touch_pin(handle);
        }
        maybe_drain_v8_releases();
        let Some(b0) = v8_to_boa_scalar_arg((tags >> 4) & 0xf, a0_num, ctx) else {
            return finish_scalar_arg_miss(handle);
        };
        finish_bridge_method_plan(handle, recv_handle as u64, tags & 0xf, this_num, &[b0], ctx)
    })
    .unwrap_or_else(finish_tramp_undefined)
}

#[inline(never)]
pub(crate) fn bridge_method_s2(
    fn_handle: f64,
    recv_handle: f64,
    tags: u32,
    this_num: f64,
    a0_num: f64,
    a1_num: f64,
) -> f64 {
    with_context_keep_lease(|ctx| {
        heal_at_entry(ctx);
        let handle = fn_handle as u64;
        if HAS_WEAK_BOA.with(Cell::get) {
            cc_touch_pin(handle);
        }
        maybe_drain_v8_releases();
        let Some(b0) = v8_to_boa_scalar_arg((tags >> 4) & 0xf, a0_num, ctx) else {
            return finish_scalar_arg_miss(handle);
        };
        let Some(b1) = v8_to_boa_scalar_arg((tags >> 8) & 0xf, a1_num, ctx) else {
            return finish_scalar_arg_miss(handle);
        };
        finish_bridge_method_plan(
            handle,
            recv_handle as u64,
            tags & 0xf,
            this_num,
            &[b0, b1],
            ctx,
        )
    })
    .unwrap_or_else(finish_tramp_undefined)
}

#[inline(never)]
pub(crate) fn bridge_method_s3(
    fn_handle: f64,
    recv_handle: f64,
    tags: u32,
    this_num: f64,
    a0_num: f64,
    a1_num: f64,
    a2_num: f64,
) -> f64 {
    with_context_keep_lease(|ctx| {
        heal_at_entry(ctx);
        let handle = fn_handle as u64;
        if HAS_WEAK_BOA.with(Cell::get) {
            cc_touch_pin(handle);
        }
        maybe_drain_v8_releases();
        let Some(b0) = v8_to_boa_scalar_arg((tags >> 4) & 0xf, a0_num, ctx) else {
            return finish_scalar_arg_miss(handle);
        };
        let Some(b1) = v8_to_boa_scalar_arg((tags >> 8) & 0xf, a1_num, ctx) else {
            return finish_scalar_arg_miss(handle);
        };
        let Some(b2) = v8_to_boa_scalar_arg((tags >> 12) & 0xf, a2_num, ctx) else {
            return finish_scalar_arg_miss(handle);
        };
        finish_bridge_method_plan(
            handle,
            recv_handle as u64,
            tags & 0xf,
            this_num,
            &[b0, b1, b2],
            ctx,
        )
    })
    .unwrap_or_else(finish_tramp_undefined)
}

#[inline(never)]
pub(crate) fn bridge_method_var(
    fn_handle: f64,
    recv_handle: f64,
    args_v8: JsValue,
    this_v8: JsValue,
) -> Result<JsValue, JsValue> {
    with_context(|ctx| {
        heal_at_entry(ctx);
        let Some(jsfn) = get_boa(fn_handle as u64).and_then(JsFunction::from_object) else {
            return Ok(JsValue::UNDEFINED);
        };
        let this = method_receiver(this_v8, recv_handle as u64, ctx);
        let args = unpack_args(&args_v8, ctx);
        let res = jsfn.call_fast(&this, &args, ctx);
        finish_tramp_call(res, ctx)
    })
    .unwrap_or(Ok(JsValue::UNDEFINED))
}

thread_local! {
    static V8_GLOBAL: RefCell<Option<JsValue>> = const { RefCell::new(None) };
}

fn cached_v8_global() -> JsValue {
    if let Some(g) = V8_GLOBAL.with(|g| g.borrow().clone()) {
        return g;
    }
    let g: JsValue = js_sys::global().into();
    V8_GLOBAL.with(|c| *c.borrow_mut() = Some(g.clone()));
    g
}

// A method trampoline is bound to the object it was read from, which a detached call still
// uses. A call with a `this` (a wrapper's `original.call(this)` on an instance) runs on it.
fn method_receiver(this_v8: JsValue, recv_handle: u64, ctx: &mut Context) -> BoaValue {
    // A sloppy-mode detached call passes the global as `this`.
    if this_v8.is_undefined() || Object::is(&this_v8, &cached_v8_global()) {
        return get_boa(recv_handle)
            .map(Into::into)
            .unwrap_or_else(BoaValue::undefined);
    }
    // Our own V8 wrapper unwraps to its boa original without the Promise probe in v8_to_boa.
    if let Some(o) = boa_unwrap_handle(&this_v8).and_then(get_boa) {
        return o.into();
    }
    v8_to_boa(this_v8, ctx)
}

fn method_receiver_tagged(
    this_tag: u32,
    this_num: f64,
    this_v8: JsValue,
    recv_handle: u64,
    ctx: &mut Context,
) -> BoaValue {
    if this_tag == V8_KIND_UNDEFINED {
        return get_boa(recv_handle)
            .map(Into::into)
            .unwrap_or_else(BoaValue::undefined);
    }
    if this_tag == V8_KIND_OUR_BOA {
        if let Some(o) = get_boa(this_num as u64) {
            return o.into();
        }
    }
    if this_tag == V8_KIND_OBJECT || this_tag == V8_KIND_FUNCTION {
        if let Some(o) = boa_unwrap_handle(&this_v8).and_then(get_boa) {
            return o.into();
        }
    }
    v8_to_boa_tagged(this_tag, this_num, this_v8, ctx)
}

#[wasm_bindgen]
extern "C" {
    fn __ks_bridge_set_handler(handler: &JsValue);
    fn __ks_bridge_set_fr(registry: &JsValue) -> bool;
    fn __ks_v8_boa_slot_deref(slot: f64) -> JsValue;

    fn __ks_bridge_tramp_shims() -> JsValue;
    fn __ks_bridge_proxy_traps() -> JsValue;
    fn __ks_bridge_maps() -> JsValue;
    fn __ks_bridge_chain_unsafe() -> JsValue;
    fn __ks_boa_lease_flush();
    fn __ks_boa_lease_flush_dirty();
    fn __ks_boa_lease_delete_key(handle: f64, key: &JsValue) -> bool;
    fn __ks_boa_lease_invalidate_key(key: &JsValue);
    fn __ks_v8_hint_reset();
    fn __ks_v8_mirror_set(slot: u32, v: &JsValue) -> bool;
    fn __ks_bridge_set_intrinsic_protos(protos: &WeakMap);
    fn __ks_v8_take_and_pin(slot: u32, weak_slot: f64) -> JsValue;
    fn __ks_v8_mirror_del(slot: u32);
    fn __ks_v8_key_set(id: u32, key: &JsValue);
    fn __ks_v8_str_set(id: u32, s: &js_sys::JsString);
    fn __ks_v8_str_get(id: u32) -> JsValue;
    fn __ks_str_from_ascii_buf(len: u32) -> JsValue;
    fn __ks_str_from_buf(tag: u32, len: u32) -> JsValue;
    fn __ks_str_to_ascii_buf(s: &js_sys::JsString) -> u32;
    fn __ks_str_to_buf(s: &js_sys::JsString) -> u32;
    fn __ks_v8_boa_slot_set(slot: f64, v: &JsValue);
    fn __ks_host_take_val() -> JsValue;
    fn __ks_host_clear_val();

    fn __ks_v8_get_id(slot: u32, key_id: u32) -> f64;

    fn __ks_v8_get_id_direct(slot: u32, key_id: u32) -> f64;
    fn __ks_v8_get_id_direct_flush(slot: u32, key_id: u32, dirty_count: u32) -> f64;

    fn __ks_v8_get_id_lease(slot: u32, key_id: u32, allow_fallback: u32) -> f64;

    fn __ks_v8_probe_fn_plan(slot: u32, key_id: u32, mode: u32) -> i32;

    fn __ks_v8_revalidate_slot(slot: u32) -> u32;

    fn __ks_v8_flush_dirty_batch(count: u32) -> u32;

    fn __ks_v8_index_snapshot(slot: u32) -> f64;

    fn __ks_v8_ta_writeback(slot: u32, count: u32) -> f64;

    fn __ks_v8_ta_subarray(
        slot: u32,
        a0: f64,
        a1: f64,
        has_end: u32,
        pre_slot: u32,
        pre_weak: f64,
    ) -> JsValue;

    fn __ks_v8_ta_set(dst_slot: u32, src_slot: u32, offset: f64, has_offset: u32) -> u32;

    fn __ks_v8_arr_writeback(slot: u32, count: u32) -> f64;

    fn __ks_v8_enum_snapshot(slot: u32) -> f64;

    fn __ks_v8_has_id(slot: u32, key_id: u32) -> f64;

    fn __ks_v8_instanceof(lhs_slot: u32, rhs_slot: u32) -> f64;

    fn __ks_v8_del_id(slot: u32, key_id: u32) -> f64;

    fn __ks_v8_get_proto(slot: u32) -> f64;

    fn __ks_v8_get_idx(slot: u32, idx: u32) -> f64;

    fn __ks_v8_set_idx(slot: u32, idx: u32, tag: u32, num: f64) -> u32;

    fn __ks_v8_set_id(slot: u32, key_id: u32, tag: u32, num: f64) -> u32;
    fn __ks_v8_set_id_direct(slot: u32, key_id: u32, tag: u32, num: f64) -> u32;
    fn __ks_v8_set_id_str_id(slot: u32, key_id: u32, str_id: u32) -> f64;
    fn __ks_v8_set_id_str_buf(slot: u32, key_id: u32, len_flag: u32) -> f64;
    fn __ks_v8_set_id_str_buf_direct(slot: u32, key_id: u32, len_flag: u32) -> u32;

    fn __ks_v8_set_idx_val(slot: u32, idx: u32, val: &JsValue) -> u32;

    fn __ks_v8_set_id_val(slot: u32, key_id: u32, val: &JsValue) -> u32;

    fn __ks_v8_call0(fn_slot: u32, tags: u32, this_num: f64, this_v8: &JsValue) -> f64;

    fn __ks_v8_call1(
        fn_slot: u32,
        tags: u32,
        this_num: f64,
        this_v8: &JsValue,
        a0_num: f64,
        a0_v8: &JsValue,
    ) -> f64;

    fn __ks_v8_call2(
        fn_slot: u32,
        tags: u32,
        this_num: f64,
        this_v8: &JsValue,
        a0_num: f64,
        a0_v8: &JsValue,
        a1_num: f64,
        a1_v8: &JsValue,
    ) -> f64;

    fn __ks_v8_call3(
        fn_slot: u32,
        tags: u32,
        this_num: f64,
        this_v8: &JsValue,
        a0_num: f64,
        a0_v8: &JsValue,
        a1_num: f64,
        a1_v8: &JsValue,
        a2_num: f64,
        a2_v8: &JsValue,
    ) -> f64;

    fn __ks_v8_call_s0(fn_slot: u32, tags: u32, this_num: f64) -> f64;

    fn __ks_v8_call_s1(fn_slot: u32, tags: u32, this_num: f64, a0_num: f64) -> f64;

    fn __ks_v8_call_s2(fn_slot: u32, tags: u32, this_num: f64, a0_num: f64, a1_num: f64) -> f64;

    fn __ks_v8_call_s3(
        fn_slot: u32,
        tags: u32,
        this_num: f64,
        a0_num: f64,
        a1_num: f64,
        a2_num: f64,
    ) -> f64;

    fn __ks_v8_call_s4(
        slot: u32,
        tags: u32,
        this_num: f64,
        a0: f64,
        a1: f64,
        a2: f64,
        a3: f64,
    ) -> f64;
    fn __ks_v8_call_s5(
        slot: u32,
        tags: u32,
        this_num: f64,
        a0: f64,
        a1: f64,
        a2: f64,
        a3: f64,
        a4: f64,
    ) -> f64;
    fn __ks_v8_construct_s0(slot: u32, pre_slot: u32, pre_weak: f64) -> JsValue;
    fn __ks_v8_materialize_lazy(
        ctor_slot: u32,
        count: u32,
        pre_slot: u32,
        pre_weak: f64,
    ) -> JsValue;
    fn __ks_v8_construct_s1(slot: u32, tags: u32, a0: f64, pre_slot: u32, pre_weak: f64)
        -> JsValue;
    fn __ks_v8_construct_s2(
        slot: u32,
        tags: u32,
        a0: f64,
        a1: f64,
        pre_slot: u32,
        pre_weak: f64,
    ) -> JsValue;
    fn __ks_v8_construct_s3(
        slot: u32,
        tags: u32,
        a0: f64,
        a1: f64,
        a2: f64,
        pre_slot: u32,
        pre_weak: f64,
    ) -> JsValue;
    fn __ks_v8_call_method_s4(
        slot: u32,
        key_id: u32,
        tags: u32,
        a0: f64,
        a1: f64,
        a2: f64,
        a3: f64,
    ) -> f64;
    fn __ks_v8_call_method_s5(
        slot: u32,
        key_id: u32,
        tags: u32,
        a0: f64,
        a1: f64,
        a2: f64,
        a3: f64,
        a4: f64,
    ) -> f64;

    fn __ks_v8_call_method0(slot: u32, key_id: u32) -> f64;

    fn __ks_v8_call_method1(slot: u32, key_id: u32, t0: u32, n0: f64, v0: &JsValue) -> f64;

    fn __ks_v8_call_method2(
        slot: u32,
        key_id: u32,
        t0: u32,
        n0: f64,
        v0: &JsValue,
        t1: u32,
        n1: f64,
        v1: &JsValue,
    ) -> f64;

    fn __ks_v8_call_method3(
        slot: u32,
        key_id: u32,
        t0: u32,
        n0: f64,
        v0: &JsValue,
        t1: u32,
        n1: f64,
        v1: &JsValue,
        t2: u32,
        n2: f64,
        v2: &JsValue,
    ) -> f64;

    fn __ks_v8_call_method_s1(slot: u32, key_id: u32, t0: u32, n0: f64) -> f64;

    fn __ks_v8_call_method_s2(slot: u32, key_id: u32, tags: u32, n0: f64, n1: f64) -> f64;

    fn __ks_v8_call_method_s3(slot: u32, key_id: u32, tags: u32, n0: f64, n1: f64, n2: f64) -> f64;

    fn __ks_v8_own_enum_keys_buf(obj: &JsValue) -> f64;

    #[wasm_bindgen(catch)]
    fn __ks_v8_own_keys_str(obj: &JsValue) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_own_keys_str_slot(slot: u32) -> Result<JsValue, JsValue>;

    fn __ks_v8_for_in_keys(slot: u32) -> JsValue;

    #[wasm_bindgen(catch)]
    fn __ks_v8_is_enum(obj: &JsValue, key: &JsValue) -> Result<f64, JsValue>;

    fn __ks_v8_is_enum_id(slot: u32, key_id: u32) -> f64;

    fn __ks_v8_is_enum_idx(slot: u32, idx: u32) -> f64;

    #[wasm_bindgen(catch)]
    fn __ks_v8_gopd_pack(obj: &JsValue, key: &JsValue) -> Result<JsValue, JsValue>;

    fn __ks_v8_gopd_pack_id(slot: u32, key_id: u32) -> JsValue;

    fn __ks_v8_gopd_pack_idx(slot: u32, idx: u32) -> JsValue;
}

#[inline]
pub(crate) fn v8_index_snapshot(slot: u32) -> f64 {
    __ks_v8_index_snapshot(slot)
}

#[inline]
pub(crate) fn v8_ta_writeback(slot: u32, count: u32) -> f64 {
    __ks_v8_ta_writeback(slot, count)
}

#[inline]
pub(crate) fn v8_arr_writeback(slot: u32, count: u32) -> f64 {
    __ks_v8_arr_writeback(slot, count)
}

// Hot imports signal a thrown JS exception with a NaN/false sentinel and meta tag 15;
// the caught value waits on the host value channel until the caller drains it.
#[inline]
fn host_throw_stashed() -> Option<JsValue> {
    let (tag, _) = load_host_ret_meta();
    if tag == HOST_TAG_THROW {
        Some(__ks_host_take_val())
    } else {
        None
    }
}

fn tramp_shims() -> (JsValue, JsValue, JsValue) {
    if let Some(t) = TRAMP_SHIMS.with(|c| c.borrow().clone()) {
        return t;
    }
    let arr: Array = __ks_bridge_tramp_shims().unchecked_into();
    let t = (arr.get(0), arr.get(1), arr.get(2));
    TRAMP_SHIMS.with(|c| *c.borrow_mut() = Some(t.clone()));
    t
}

// PageScript helpers bind trampoline shims, read from the internals record at mint time so a test
// stub (boa-ctx-reentry) remains observable.
fn helper_wrap3(name: &'static str, a: &JsValue, b: &JsValue, c: &JsValue) -> JsValue {
    if let Some(helper) = crate::js::internals::get(name) {
        // typeof, not `instanceof Function`: this runs with boa's borrow
        // live, and an instanceof on a bridged function would fire its
        // getPrototypeOf trap and re-enter boa (the ctx-reentry hijack).
        if helper.is_function() {
            let func: &Function = helper.unchecked_ref();
            if let Ok(wrapped) = func.call3(&JsValue::UNDEFINED, a, b, c) {
                return wrapped;
            }
        }
    }
    a.clone()
}

#[inline(never)]
fn unpack_args(args_v8: &JsValue, ctx: &mut Context) -> Vec<BoaValue> {
    if let Some(arr) = args_v8.dyn_ref::<Array>() {
        arr.iter().map(|v| v8_to_boa(v, ctx)).collect()
    } else if args_v8.is_undefined() {
        Vec::new()
    } else {
        vec![v8_to_boa(args_v8.clone(), ctx)]
    }
}

thread_local! {
    static NAME_PK: PropertyKey = const { PropertyKey::String(js_string!("name")) };
}

fn stamp_fn_name(f: &JsValue, boa_fn: &JsObject, ctx: &mut Context) {
    // The common callback is anonymous (`(e) => ...`) and its own `name` is `""`: one raw
    // own-data read answers it with no PropertyDescriptor, no String and no V8 crossing.
    // Only an inherited or accessor `name`, or a Proxy's traps, needs [[Get]].
    let own = if boa_fn.is::<BoaProxy>() {
        None
    } else {
        NAME_PK.with(|k| {
            own_data_with(boa_fn, k, |v| {
                v.as_string()
                    .filter(|s| !s.is_empty())
                    .map(|s| key_string(&s))
            })
        })
    };
    let name = match own {
        Some(Some(name)) => name,
        Some(None) => return,
        None => {
            let Ok(n) = boa_fn.get(NAME_PK.with(|k| k.clone()), ctx) else {
                return;
            };
            let Some(s) = n.as_string() else {
                return;
            };
            if s.is_empty() {
                return;
            }
            key_string(&s)
        }
    };
    let desc = Object::new();
    let _ = Reflect::set(&desc, &v8_key("value"), &JsValue::from_str(&name));
    let _ = Reflect::set(&desc, &v8_key("configurable"), &JsValue::TRUE);
    if let Some(obj) = f.dyn_ref::<Object>() {
        let _ = Object::define_property(obj, &v8_key("name"), &desc);
    }
}

#[cold]
#[inline(never)]
fn make_boa_fn_trampoline(boa_fn: JsObject, ctx: &mut Context) -> (JsValue, u64) {
    let named = boa_fn.clone();
    let unwrap_handle = pin_boa(boa_fn);
    let (call, ctor, _) = tramp_shims();
    let f = helper_wrap3(
        "wrapBoaFunction",
        &call,
        &ctor,
        &JsValue::from_f64(unwrap_handle as f64),
    );
    let _ = Reflect::set(
        &f,
        &v8_key(BOA_UNWRAP_KEY),
        &JsValue::from_f64(unwrap_handle as f64),
    );
    stamp_fn_name(&f, &named, ctx);
    // Also the pin `target_handle_get` reads for this trampoline's proxy, so the mint needs
    // no second store in `boa_fn_to_v8_proxy`.
    our_v8_register(&f, unwrap_handle);
    (f, unwrap_handle)
}

thread_local! {
    static METHOD_TRAMP_CACHE: RefCell<rustc_hash::FxHashMap<(u64, usize), (u64, u64)>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
    static METHOD_TRAMP_BY_PIN: RefCell<rustc_hash::FxHashMap<u64, (u64, usize)>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
    static METHOD_FN_PINS: RefCell<rustc_hash::FxHashMap<usize, u64>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
    static METHOD_FN_REFS: RefCell<rustc_hash::FxHashMap<u64, u32>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
}

fn pin_method_fn(fobj: &JsObject) -> u64 {
    let key = fobj.as_ref() as *const _ as usize;
    if let Some(pin) = METHOD_FN_PINS.with(|m| m.borrow().get(&key).copied()) {
        METHOD_FN_REFS.with(|m| {
            *m.borrow_mut().entry(pin).or_insert(0) += 1;
        });
        return pin;
    }
    let pin = pin_boa(fobj.clone());
    METHOD_FN_PINS.with(|m| {
        m.borrow_mut().insert(key, pin);
    });
    METHOD_FN_REFS.with(|m| {
        m.borrow_mut().insert(pin, 1);
    });
    pin
}

fn retain_method_fn_pin(pin: u64) {
    METHOD_FN_REFS.with(|m| {
        *m.borrow_mut().entry(pin).or_insert(0) += 1;
    });
}

fn release_method_fn(pin: u64) {
    let refs = METHOD_FN_REFS.with(|m| {
        let mut m = m.borrow_mut();
        let Some(n) = m.get_mut(&pin) else {
            return 0;
        };
        *n = n.saturating_sub(1);
        if *n > 0 {
            return *n;
        }
        m.remove(&pin);
        0
    });
    if refs == 0 {
        METHOD_FN_PINS.with(|m| m.borrow_mut().retain(|_, v| *v != pin));
        proto_method_pack_cache_clear();
        finalize_boa_pin(pin);
    }
}

fn finish_new_boa_method(boa_fn: &JsObject, recv_handle: u64) -> Option<f64> {
    let key = (recv_handle, boa_fn.as_ref() as *const _ as usize);
    if let Some((fn_pin, slot)) = METHOD_TRAMP_CACHE.with(|c| c.borrow().get(&key).copied()) {
        if get_boa(fn_pin).is_some_and(|pinned| JsObject::equals(&pinned, boa_fn)) {
            if let Some(cached) = boa_v8_get(slot) {
                return Some(finish_v8_ret_slot(slot, cached));
            }
        }
    }
    if boa_fn.is::<BoaProxy>() || !ensure_js_proxy_factory() {
        return None;
    }
    flush_dirty_boa_to_v8_if_any();
    // Accessor and inherited names retain the original path and its observable [[Get]].
    let name = NAME_PK.with(|k| own_data_with(boa_fn, k, BoaValue::as_string))?;
    if name.as_ref().is_some_and(|s| {
        s.len() > 256
            || matches!(s.as_str().variant(), JsStrVariant::Utf16(u) if has_lone_surrogate(u))
    }) {
        return None;
    }
    let (tag, len) = name
        .filter(|s| !s.is_empty())
        .map_or((0, 0), |s| write_boa_string_buf(&s, 0));
    let pin = pin_boa(boa_fn.clone());
    let slot = boa_v8_push(JsValue::UNDEFINED);
    BOA_V8_PIN.with(|m| m.borrow_mut().insert(slot, pin));
    invalidate_boa_v8_slot_cache();
    PIN_WRAPPER.with(|m| m.borrow_mut().insert(pin, PinWrapper::Slot(slot)));
    METHOD_TRAMP_CACHE.with(|c| c.borrow_mut().insert(key, (pin, slot)));
    METHOD_TRAMP_BY_PIN.with(|m| m.borrow_mut().insert(pin, key));
    CC.with(|s| s.borrow_mut().wrapper_gen += 1);
    for (i, value) in [pin, recv_handle, slot].into_iter().enumerate() {
        BRIDGE_NEW_OBJ[i * 2].store(value as u32, Ordering::Relaxed);
        BRIDGE_NEW_OBJ[i * 2 + 1].store((value >> 32) as u32, Ordering::Relaxed);
    }
    BRIDGE_NEW_OBJ[6].store(tag, Ordering::Relaxed);
    BRIDGE_NEW_OBJ[7].store(len, Ordering::Relaxed);
    BRIDGE_RET_META[2].store(V8_RET_NEW_BOA_METHOD, Ordering::Relaxed);
    BRIDGE_RET_META[3].store(BRIDGE_NEW_OBJ.as_ptr() as u32, Ordering::Relaxed);
    Some(f64::NAN)
}

#[inline(never)]
fn make_boa_method_trampoline(
    boa_fn: JsObject,
    recv_handle: u64,
    ctx: &mut Context,
) -> (JsValue, Option<u64>) {
    let key = (recv_handle, boa_fn.as_ref() as *const _ as usize);
    if let Some((fn_pin, slot)) = METHOD_TRAMP_CACHE.with(|c| c.borrow().get(&key).copied()) {
        if get_boa(fn_pin).is_some_and(|pinned| JsObject::equals(&pinned, &boa_fn)) {
            if let Some(cached) = boa_v8_get(slot) {
                return (cached, Some(slot));
            }
        }
    }
    let named = boa_fn.clone();
    let unwrap_handle = pin_boa(boa_fn);
    let (_, _, method) = tramp_shims();
    let f = helper_wrap3(
        "wrapBoaMethod",
        &method,
        &JsValue::from_f64(unwrap_handle as f64),
        &JsValue::from_f64(recv_handle as f64),
    );
    let _ = Reflect::set(
        &f,
        &v8_key(BOA_UNWRAP_KEY),
        &JsValue::from_f64(unwrap_handle as f64),
    );
    stamp_fn_name(&f, &named, ctx);
    our_v8_register(&f, unwrap_handle);
    let weak_slot = make_weak(&f).map(|weak| {
        let slot = boa_v8_push(weak);
        __ks_v8_boa_slot_set(slot as f64, &f);
        slot
    });
    fr_register(&f, unwrap_handle, weak_slot);
    if let Some(slot) = weak_slot {
        METHOD_TRAMP_CACHE.with(|c| c.borrow_mut().insert(key, (unwrap_handle, slot)));
        METHOD_TRAMP_BY_PIN.with(|m| m.borrow_mut().insert(unwrap_handle, key));
    }
    (f, weak_slot)
}

thread_local! {
    static TARGET_HANDLES: RefCell<Option<WeakMap>> = const { RefCell::new(None) };
    static SHARED_HANDLER: RefCell<Option<Object>> = const { RefCell::new(None) };
}

fn target_handle_set(target: &Object, handle: u64) {
    ensure_bridge_maps();
    TARGET_HANDLES.with(|c| {
        let b = c.borrow();
        if let Some(m) = b.as_ref() {
            weakmap_set_u64(m, target, handle);
        }
    });
    chain_unsafe_mark(target);
}

#[inline(never)]
fn target_handle_get(target: &JsValue) -> Option<u64> {
    if !target.is_object() && !target.is_function() {
        return None;
    }
    // A function proxy's target is its trampoline, whose pin `make_boa_fn_trampoline` already
    // put in OUR_V8: read it there, so minting the proxy stores the pin once, not twice. An
    // object proxy's target is an empty shell that only TARGET_HANDLES knows.
    if target.is_function() {
        if let Some(handle) = our_v8_lookup_obj(target) {
            return Some(handle);
        }
    }
    ensure_bridge_maps();
    TARGET_HANDLES.with(|c| {
        let b = c.borrow();
        weakmap_get_u64(b.as_ref()?, target.unchecked_ref::<Object>())
    })
}

#[cold]
#[inline(never)]
fn shim_get_v8_super(sup: &JsValue, key: &JsValue, recv: &JsValue, ctx: &mut Context) -> f64 {
    let js =
        with_v8(ctx, || reflect_get_with_receiver(sup, key, recv)).unwrap_or(JsValue::UNDEFINED);
    finish_v8_ret_js(js, None)
}

#[cold]
#[inline(never)]
fn shim_get_inherited(
    o: &JsObject,
    pk: PropertyKey,
    recv: &JsValue,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let receiver = v8_to_boa(recv.clone(), ctx);
    boa_get_with_receiver(o, pk, receiver, ctx)
}

#[inline(never)]
fn shim_get_string_key(k: &str) -> PropertyKey {
    JsString::from(k).into()
}

// Bounded per-thread key-id cache shared with the glue's string-key map. Slot 0 is
// unused; the glue assigns ids 1..=2048 once per string and caches them here.
const BRIDGE_KEY_MAX: u32 = 2048;

thread_local! {
    static BRIDGE_KEY_TABLE: RefCell<Vec<Option<PropertyKey>>> = const { RefCell::new(Vec::new()) };
    static BRIDGE_KEY_NAMES: RefCell<rustc_hash::FxHashMap<JsString, u32>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
}

fn v8_lease_key_maybe_live(state: u32, key: &JsString) -> bool {
    if state & (V8_LEASE_LIVE | V8_LEASE_NEWVALS) == 0 {
        return false;
    }
    leased_key_maybe_live(key)
}

#[cold]
#[inline(never)]
fn store_bridge_key(key_id: u32, key: &JsValue) -> PropertyKey {
    let s = key.as_string().unwrap_or_default();
    let pk = shim_get_string_key(s.as_str());
    let idx = key_id as usize;
    if idx <= BRIDGE_KEY_MAX as usize {
        BRIDGE_KEY_TABLE.with(|t| {
            let mut t = t.borrow_mut();
            if t.len() <= idx {
                t.resize(idx + 1, None);
            }
            t[idx] = Some(pk.clone());
        });
        if let PropertyKey::String(name) = &pk {
            BRIDGE_KEY_NAMES.with(|m| {
                m.borrow_mut().insert(name.clone(), key_id);
            });
        }
    }
    pk
}

pub(crate) fn bridge_register_boa_key(js_key_id: u32, boa_key_id: u32) {
    let idx = js_key_id as usize;
    if js_key_id == 0 || idx > BRIDGE_KEY_MAX as usize || boa_key_id == 0 {
        return;
    }
    let Some(name) = boa_key_string_by_id(boa_key_id) else {
        return;
    };
    if name.is_empty() {
        return;
    }
    let pk = PropertyKey::from(name.clone());
    BRIDGE_KEY_TABLE.with(|t| {
        let mut t = t.borrow_mut();
        if t.len() <= idx {
            t.resize(idx + 1, None);
        }
        t[idx] = Some(pk);
    });
    BRIDGE_KEY_NAMES.with(|m| {
        m.borrow_mut().insert(name, js_key_id);
    });
}

fn resolve_bridge_key(key_id: u32, is_new: bool, key: &JsValue, ctx: &mut Context) -> PropertyKey {
    if key_id > 0 {
        if is_new {
            return store_bridge_key(key_id, key);
        }
        if let Some(pk) =
            BRIDGE_KEY_TABLE.with(|t| t.borrow().get(key_id as usize).cloned().flatten())
        {
            return pk;
        }
    }
    v8_key_to_boa(key, ctx)
}

// Cached key id -> V8 key without a Context borrow, for the inherited set path.
#[inline(never)]
fn bridge_key_v8_no_ctx(key_id: u32, key: &JsValue) -> JsValue {
    if !key.is_undefined() {
        return key.clone();
    }
    let Some(pk) = BRIDGE_KEY_TABLE.with(|t| t.borrow().get(key_id as usize).cloned().flatten())
    else {
        return JsValue::UNDEFINED;
    };
    match pk {
        PropertyKey::String(s) => boa_key_str_to_v8(&s),
        // Must match the trap's string key form; shim_set_inherited reads as_string().
        PropertyKey::Index(i) => v8_key(&i.get().to_string()),
        PropertyKey::Symbol(_) => JsValue::UNDEFINED,
    }
}

#[cold]
#[inline(never)]
fn shim_get_error() -> JsValue {
    JsValue::UNDEFINED
}

#[inline(never)]
fn shim_get_value_ret(
    res: JsResult<BoaValue>,
    inherited: bool,
    handle: u64,
    ctx: &mut Context,
) -> f64 {
    match res {
        Ok(bv) => finish_v8_ret_get_value(&bv, inherited, handle, ctx),
        Err(_) => finish_v8_ret_js(shim_get_error(), None),
    }
}

#[cold]
#[inline(never)]
fn shim_get_owned_value(o: &JsObject, pk: PropertyKey, handle: u64, ctx: &mut Context) -> f64 {
    let res = o.get(pk, ctx);
    shim_get_value_ret(res, false, handle, ctx)
}

#[cold]
#[inline(never)]
fn shim_get_inherited_value(
    o: &JsObject,
    recv: &JsValue,
    pk: PropertyKey,
    handle: u64,
    ctx: &mut Context,
) -> f64 {
    let res = shim_get_inherited(o, pk, recv, ctx);
    shim_get_value_ret(res, true, handle, ctx)
}

#[cold]
#[inline(never)]
fn shim_get_after_owner(
    o: &JsObject,
    recv: &JsValue,
    pk: PropertyKey,
    inherited: bool,
    handle: u64,
    ctx: &mut Context,
) -> f64 {
    if inherited {
        shim_get_inherited_value(o, recv, pk, handle, ctx)
    } else {
        shim_get_owned_value(o, pk, handle, ctx)
    }
}

// Bounded V8->Boa property inline cache: own data or accessor slots of ordinary objects,
// keyed by shape identity and key id, guarded by the GC sweep epoch.
const PROP_IC_LEN: usize = 64;

#[derive(Clone, Copy)]
struct PropIcEntry {
    shape_addr: usize,
    shape_ver: u32,
    epoch: u32,
    key_id: u32,
    slot: u32,
    attrs: u8,
    valid: bool,
}

const PROP_ATTR_WRITABLE: u8 = 1;
const PROP_ATTR_ENUMERABLE: u8 = 2;
const PROP_ATTR_CONFIGURABLE: u8 = 4;
const PROP_ATTR_ACCESSOR: u8 = 8;

impl PropIcEntry {
    const EMPTY: Self = Self {
        shape_addr: 0,
        shape_ver: 0,
        epoch: 0,
        key_id: 0,
        slot: 0,
        attrs: 0,
        valid: false,
    };
}

thread_local! {
    static PROP_IC: RefCell<[PropIcEntry; PROP_IC_LEN]> =
        const { RefCell::new([PropIcEntry::EMPTY; PROP_IC_LEN]) };
}

#[inline]
fn prop_ic_index(shape_addr: usize, key_id: u32) -> usize {
    ((shape_addr >> 3) ^ (shape_addr >> 9) ^ (key_id as usize)) & (PROP_IC_LEN - 1)
}

fn prop_ic_store(key_id: u32, shape_addr: usize, shape_ver: u32, slot: u32, attrs: u8) {
    let idx = prop_ic_index(shape_addr, key_id);
    let epoch = boa_engine::gc::sweep_epoch();
    PROP_IC.with(|ic| {
        ic.borrow_mut()[idx] = PropIcEntry {
            shape_addr,
            shape_ver,
            epoch,
            key_id,
            slot,
            attrs,
            valid: true,
        };
    });
}

#[inline]
fn prop_ic_lookup(o: &JsObject, key_id: u32) -> Option<PropIcEntry> {
    if key_id == 0 || !o.is_ordinary() {
        return None;
    }
    let (shape_addr, shape_ver) = o.ks_shape_id()?;
    let epoch = boa_engine::gc::sweep_epoch();
    let idx = prop_ic_index(shape_addr, key_id);
    PROP_IC.with(|ic| {
        let ic = ic.borrow();
        let entry = ic[idx];
        (entry.valid
            && entry.epoch == epoch
            && entry.key_id == key_id
            && entry.shape_addr == shape_addr
            && entry.shape_ver == shape_ver)
            .then_some(entry)
    })
}

// Own accessor slot marker: a shape version bump guards both a real storage slot and a
// fresh descriptor read fallback for non-cacheable accessors.
const PROP_IC_ACCESSOR_SLOT: u32 = u32::MAX;

fn prop_ic_record_accessor(o: &JsObject, key_id: u32, pk: &PropertyKey) {
    if key_id == 0 || !o.is_ordinary() {
        return;
    }
    if let Some((shape_addr, shape_ver, slot)) = o.ks_own_accessor_slot(pk) {
        prop_ic_store(key_id, shape_addr, shape_ver, slot, PROP_ATTR_ACCESSOR);
    } else if let Some((shape_addr, shape_ver)) = o.ks_shape_id() {
        prop_ic_store(
            key_id,
            shape_addr,
            shape_ver,
            PROP_IC_ACCESSOR_SLOT,
            PROP_ATTR_ACCESSOR,
        );
    }
}

#[inline(never)]
fn own_desc_by_key_id(
    o: &JsObject,
    key_id: u32,
    key: &JsValue,
    ctx: &mut Context,
) -> Option<PropertyDescriptor> {
    if key_id > 0 {
        let (found, desc) = BRIDGE_KEY_TABLE.with(|t| {
            let table = t.borrow();
            let Some(pk) = table.get(key_id as usize).and_then(|p| p.as_ref()) else {
                return (false, None);
            };
            (true, boa_own_desc(o, pk))
        });
        if found {
            return desc;
        }
    }
    let pk = resolve_bridge_key(key_id, false, key, ctx);
    boa_own_desc(o, &pk)
}

fn accessor_parts(d: &PropertyDescriptor) -> (Option<JsFunction>, Option<JsFunction>) {
    let getter = d
        .get()
        .and_then(|v| v.as_callable())
        .and_then(JsFunction::from_object);
    let setter = d
        .set()
        .and_then(|v| v.as_callable())
        .and_then(JsFunction::from_object);
    (getter, setter)
}

fn finish_accessor_get(
    o: &JsObject,
    getter: Option<JsFunction>,
    handle: u64,
    ctx: &mut Context,
) -> f64 {
    if lease_state() & V8_LEASE_DIRTY == 0 {
        if let Some(getter_fn) = getter.as_ref() {
            let mut mutation_keys: [Option<JsString>; 2] = [None, None];
            if let SmallCallOutcome::Hit {
                value,
                mutated,
                scoped,
            } = getter_fn.ks_try_call_small_scalar_plan_lazy_this(
                &[],
                ctx,
                |_| Some(BoaValue::from(o.clone())),
                &mut mutation_keys,
            ) {
                apply_small_plan_mutation(mutated, scoped, &mutation_keys, ctx);
                let out = match value.variant() {
                    JsVariant::Integer32(i) => f64::from(i),
                    JsVariant::Float64(r) if !r.is_nan() => r,
                    JsVariant::String(s) => finish_string_ret(&s),
                    _ => finish_v8_ret_get_value(&value, false, handle, ctx),
                };
                BRIDGE_RET_META[V8_LEASE_FLAGS_WORD]
                    .store(V8_LEASE_ACCESSOR | V8_LEASE_CLEAN, Ordering::Relaxed);
                return out;
            }
        }
    }
    flush_pending_and_bump_epoch_chaperoned(ctx);
    let res = match getter {
        Some(getter) => {
            let recv = BoaValue::from(o.clone());
            getter.call_fast(&recv, &[], ctx)
        }
        None => Ok(BoaValue::undefined()),
    };
    let ok = res.is_ok();
    let out = shim_get_value_ret(res, false, handle, ctx);
    if ok {
        BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(V8_LEASE_ACCESSOR, Ordering::Relaxed);
    }
    out
}

fn finish_accessor_set(
    o: &JsObject,
    setter: Option<JsFunction>,
    value: BoaValue,
    ctx: &mut Context,
) -> Result<(bool, u32), JsValue> {
    if lease_state() & V8_LEASE_DIRTY == 0 {
        if let Some(setter_fn) = setter.as_ref() {
            let mut mutation_keys: [Option<JsString>; 2] = [None, None];
            if let SmallCallOutcome::Hit {
                mutated, scoped, ..
            } = setter_fn.ks_try_call_small_scalar_plan_lazy_this(
                std::slice::from_ref(&value),
                ctx,
                |_| Some(BoaValue::from(o.clone())),
                &mut mutation_keys,
            ) {
                apply_small_plan_mutation(mutated, scoped, &mutation_keys, ctx);
                return Ok((true, V8_LEASE_ACCESSOR | V8_LEASE_CLEAN));
            }
        }
    }
    flush_pending_and_bump_epoch_chaperoned(ctx);
    let Some(setter) = setter else {
        return Ok((false, V8_LEASE_ACCESSOR));
    };
    let recv = BoaValue::from(o.clone());
    match setter.call_fast(&recv, &[value], ctx) {
        Ok(_) => Ok((true, V8_LEASE_ACCESSOR)),
        Err(e) => match finish_tramp_error(&e, ctx) {
            Ok(_) => Ok((false, V8_LEASE_ACCESSOR)),
            Err(err) => Err(err),
        },
    }
}

fn own_prop_attrs(o: &JsObject, pk: &PropertyKey, writable: bool) -> u8 {
    let mut attrs = if writable { PROP_ATTR_WRITABLE } else { 0 };
    if let Some(d) = boa_own_desc(o, pk) {
        if d.enumerable() == Some(true) {
            attrs |= PROP_ATTR_ENUMERABLE;
        }
        if d.configurable() == Some(true) {
            attrs |= PROP_ATTR_CONFIGURABLE;
        }
    }
    attrs
}

fn lease_flags_from_attrs(attrs: u8) -> u32 {
    let mut flags = V8_LEASE_OWN;
    if attrs & PROP_ATTR_WRITABLE != 0 {
        flags |= V8_LEASE_WRITABLE;
    }
    if attrs & PROP_ATTR_ENUMERABLE != 0 {
        flags |= V8_LEASE_ENUMERABLE;
    }
    if attrs & PROP_ATTR_CONFIGURABLE != 0 {
        flags |= V8_LEASE_CONFIGURABLE;
    }
    flags
}

fn plain_scalar_value(v: &BoaValue) -> bool {
    match v.variant() {
        JsVariant::Undefined
        | JsVariant::Null
        | JsVariant::Boolean(_)
        | JsVariant::Integer32(_)
        | JsVariant::Float64(_)
        | JsVariant::String(_) => true,
        _ => false,
    }
}

fn index_lease_value_ok(v: &BoaValue) -> bool {
    match v.variant() {
        JsVariant::Undefined
        | JsVariant::Null
        | JsVariant::Boolean(_)
        | JsVariant::Integer32(_)
        | JsVariant::Float64(_) => true,
        JsVariant::String(s) => s.len() <= V8_LEASE_STRING_MAX,
        _ => false,
    }
}

fn boa_index_lease_get(o: &JsObject, idx: u32, ctx: &mut Context) -> Option<(BoaValue, u32)> {
    let pk = PropertyKey::from(idx);
    if o.is_array() {
        let desc = boa_own_desc(o, &pk)?;
        if desc.is_accessor_descriptor() {
            return None;
        }
        let value = desc.value()?.clone();
        if !index_lease_value_ok(&value) {
            return None;
        }
        let mut flags = V8_LEASE_OWN;
        if desc.writable() == Some(true) {
            flags |= V8_LEASE_WRITABLE;
        }
        if desc.enumerable() == Some(true) {
            flags |= V8_LEASE_ENUMERABLE;
        }
        if desc.configurable() == Some(true) {
            flags |= V8_LEASE_CONFIGURABLE;
        }
        return Some((value, flags));
    }
    if boa_engine::object::builtins::JsTypedArray::from_object(o.clone()).is_ok() {
        let value = o.get(pk, ctx).ok()?;
        if !matches!(
            value.variant(),
            JsVariant::Integer32(_) | JsVariant::Float64(_)
        ) {
            return None;
        }
        let flags = V8_LEASE_OWN | V8_LEASE_WRITABLE | V8_LEASE_ENUMERABLE | V8_LEASE_CONFIGURABLE;
        return Some((value, flags));
    }
    None
}

fn boa_index_lease_set(
    o: &JsObject,
    idx: u32,
    value: &BoaValue,
    ctx: &mut Context,
) -> Option<Result<bool, JsValue>> {
    let pk = PropertyKey::from(idx);
    if o.is_array() {
        let desc = boa_own_desc(o, &pk)?;
        if desc.is_accessor_descriptor() || desc.writable() != Some(true) {
            return None;
        }
        if !plain_scalar_value(value) {
            return None;
        }
    } else if boa_engine::object::builtins::JsTypedArray::from_object(o.clone()).is_ok() {
        if !matches!(
            value.variant(),
            JsVariant::Integer32(_) | JsVariant::Float64(_)
        ) {
            return None;
        }
    } else {
        return None;
    }
    Some(match o.set(pk, value.clone(), false, ctx) {
        Ok(ok) => Ok(ok),
        Err(e) => match finish_tramp_error(&e, ctx) {
            Ok(_) => Ok(false),
            Err(err) => Err(err),
        },
    })
}

#[inline]
fn shim_idx_store_bits(i: usize, bits: u64) {
    BRIDGE_SHIM_IDX_BUF[i * 2].store(bits as u32, Ordering::Relaxed);
    BRIDGE_SHIM_IDX_BUF[i * 2 + 1].store((bits >> 32) as u32, Ordering::Relaxed);
}

#[inline]
fn shim_idx_load_bits(i: usize) -> u64 {
    let lo = BRIDGE_SHIM_IDX_BUF[i * 2].load(Ordering::Relaxed);
    let hi = BRIDGE_SHIM_IDX_BUF[i * 2 + 1].load(Ordering::Relaxed);
    (u64::from(hi) << 32) | u64::from(lo)
}

fn shim_idx_ta_kind(kind: boa_engine::builtins::typed_array::TypedArrayKind) -> u8 {
    use boa_engine::builtins::typed_array::TypedArrayKind as K;
    match kind {
        K::Float32 => super::index_lease::IDX_KIND_F32,
        K::Int32 => super::index_lease::IDX_KIND_I32,
        K::Uint8 => super::index_lease::IDX_KIND_U8,
        K::Uint32 => super::index_lease::IDX_KIND_U32,
        K::Float64 => super::index_lease::IDX_KIND_F64,
        K::Int8 => super::index_lease::IDX_KIND_I8,
        K::Uint16 => super::index_lease::IDX_KIND_U16,
        K::Int16 => super::index_lease::IDX_KIND_I16,
        K::Uint8Clamped => super::index_lease::IDX_KIND_CLAMP,
        _ => 0,
    }
}

fn shim_idx_proto_numeric_key(s: &JsString) -> bool {
    let len = s.len();
    if len == 0 || len > 10 {
        return false;
    }
    match s.as_str().variant() {
        JsStrVariant::Latin1(bytes) => bytes.iter().all(u8::is_ascii_digit),
        JsStrVariant::Utf16(units) => units.iter().all(|&u| (48..=57).contains(&u)),
    }
}

fn shim_idx_proto_has_numeric(o: &JsObject, ctx: &mut Context) -> bool {
    let mut cur = o.prototype();
    for _ in 0..16 {
        let Some(c) = cur else {
            return false;
        };
        if c.is::<BoaProxy>() {
            return true;
        }
        for k in c.own_property_keys(ctx).unwrap_or_default() {
            match &k {
                PropertyKey::Index(_) => return true,
                PropertyKey::String(s) if shim_idx_proto_numeric_key(s) => return true,
                _ => {}
            }
        }
        cur = c.prototype();
    }
    true
}

fn shim_index_snapshot_ctx(handle: u64, ctx: &mut Context) -> f64 {
    let Some(o) = get_boa(handle) else {
        return 0.0;
    };
    if o.is::<BoaProxy>() {
        return 0.0;
    }
    if let Ok(ta) = boa_engine::object::builtins::JsTypedArray::from_object(o.clone()) {
        let Some(kind) = ta.kind() else {
            return 0.0;
        };
        let kind = shim_idx_ta_kind(kind);
        if kind == 0 {
            return 0.0;
        }
        let Ok(len) = ta.length(ctx) else {
            return 0.0;
        };
        if len == 0 || len > super::index_lease::IDX_LEASE_MAX {
            return 0.0;
        }
        if shim_idx_proto_has_numeric(&o, ctx) {
            return 0.0;
        }
        for i in 0..len {
            let Ok(v) = o.get(PropertyKey::from(i as u32), ctx) else {
                return 0.0;
            };
            let bits = match v.variant() {
                JsVariant::Integer32(n) => f64::from(n).to_bits(),
                JsVariant::Float64(n) => n.to_bits(),
                _ => return 0.0,
            };
            shim_idx_store_bits(i, bits);
        }
        return f64::from(u32::from(kind) | ((len as u32) << 8));
    }
    if !o.is_array() || !o.is_extensible(ctx).unwrap_or(false) {
        return 0.0;
    }
    if shim_idx_proto_has_numeric(&o, ctx) {
        return 0.0;
    }
    let Ok(len_val) = o.get(js_string!("length"), ctx) else {
        return 0.0;
    };
    let len = match len_val.variant() {
        JsVariant::Integer32(n) if n > 0 => n as usize,
        JsVariant::Float64(r)
            if r.is_finite() && r.fract() == 0.0 && (1.0..=256.0).contains(&r) =>
        {
            r as usize
        }
        _ => return 0.0,
    };
    if len == 0 || len > super::index_lease::IDX_LEASE_MAX {
        return 0.0;
    }
    for i in 0..len {
        let pk = PropertyKey::from(i as u32);
        let Some(d) = boa_own_desc(&o, &pk) else {
            return 0.0;
        };
        if d.is_accessor_descriptor() || d.writable() != Some(true) {
            return 0.0;
        }
        let Some(v) = d.value() else {
            return 0.0;
        };
        let bits = match v.variant() {
            JsVariant::Integer32(n) => f64::from(n).to_bits(),
            JsVariant::Float64(n) => n.to_bits(),
            _ => return 0.0,
        };
        shim_idx_store_bits(i, bits);
    }
    let kind = super::index_lease::IDX_KIND_ARRAY;
    f64::from(u32::from(kind) | ((len as u32) << 8))
}

fn shim_index_flush_ctx(handle: u64, kind: u8, len: usize, ctx: &mut Context) -> u32 {
    let Some(o) = get_boa(handle) else {
        return 0;
    };
    if o.is::<BoaProxy>() {
        return 0;
    }
    if kind == super::index_lease::IDX_KIND_ARRAY {
        if !o.is_array() {
            return 0;
        }
        for i in 0..len {
            let pk = PropertyKey::from(i as u32);
            let Some(d) = boa_own_desc(&o, &pk) else {
                return 0;
            };
            if d.is_accessor_descriptor() || d.writable() != Some(true) {
                return 0;
            }
        }
        for i in 0..len {
            let pk = PropertyKey::from(i as u32);
            let v = f64::from_bits(shim_idx_load_bits(i));
            if !matches!(o.set(pk, BoaValue::from(v), false, ctx), Ok(true)) {
                return 0;
            }
        }
        return 1;
    }
    let Ok(ta) = boa_engine::object::builtins::JsTypedArray::from_object(o.clone()) else {
        return 0;
    };
    let Some(cur_kind) = ta.kind() else {
        return 0;
    };
    if shim_idx_ta_kind(cur_kind) != kind {
        return 0;
    }
    let cur_len = ta.length(ctx).unwrap_or(0);
    if cur_len == 0 {
        return 1;
    }
    for i in 0..len {
        if i >= cur_len {
            continue;
        }
        let pk = PropertyKey::from(i as u32);
        let v = f64::from_bits(shim_idx_load_bits(i));
        if !matches!(o.set(pk, BoaValue::from(v), false, ctx), Ok(true)) {
            return 0;
        }
    }
    1
}

pub(crate) fn bridge_shim_index_snapshot(handle: f64) -> f64 {
    with_context_keep_lease(|ctx| shim_index_snapshot_ctx(handle as u64, ctx)).unwrap_or(0.0)
}

pub(crate) fn bridge_shim_index_flush(handle: f64, kind: u32, len: u32) -> u32 {
    let max = super::index_lease::IDX_LEASE_MAX;
    let max_kind = u32::from(super::index_lease::IDX_KIND_ARRAY);
    if len == 0 || len as usize > max || kind < 1 || kind > max_kind {
        return 0;
    }
    let count = len as usize;
    with_context_keep_lease(|ctx| shim_index_flush_ctx(handle as u64, kind as u8, count, ctx))
        .unwrap_or(0)
}

struct GetTrapArgs<'a> {
    target: &'a JsValue,
    key: &'a JsValue,
    recv: &'a JsValue,
}

#[cold]
#[inline(never)]
fn shim_get_function_owner(
    o: &JsObject,
    trap: &GetTrapArgs<'_>,
    pk: PropertyKey,
    inherited: bool,
    handle: u64,
    ctx: &mut Context,
) -> f64 {
    let GetTrapArgs { target, key, recv } = *trap;
    match boa_fn_carries(o, &pk, ctx) {
        FnKeyOwner::Boa => shim_get_after_owner(o, recv, pk, inherited, handle, ctx),
        FnKeyOwner::V8Super(sup) => shim_get_v8_super(&sup, key, recv, ctx),
        FnKeyOwner::FunctionProto => {
            let js = Reflect::get(target, key).unwrap_or(JsValue::UNDEFINED);
            if key.is_symbol() && is_v8_has_instance_symbol(key) && v8_has_instance_is_standard(&js)
            {
                BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(V8_LEASE_READ, Ordering::Relaxed);
            }
            finish_v8_ret_js(js, None)
        }
    }
}

#[cold]
#[inline(never)]
fn shim_get_proto_owner(
    o: &JsObject,
    key: &JsValue,
    recv: &JsValue,
    pk: PropertyKey,
    inherited: bool,
    handle: u64,
    ctx: &mut Context,
) -> f64 {
    match boa_chain_owner(o, &pk, None, ctx) {
        FnKeyOwner::Boa => shim_get_after_owner(o, recv, pk, inherited, handle, ctx),
        FnKeyOwner::V8Super(sup) => shim_get_v8_super(&sup, key, recv, ctx),
        FnKeyOwner::FunctionProto => shim_get_after_owner(o, recv, pk, inherited, handle, ctx),
    }
}

// Slow get arms: symbol or non-string keys, function targets, prototype-chain walks,
// accessor getters and inherited receivers. One cold entry keeps the hot own-data read
// free of their branches.
#[cold]
#[inline(never)]
fn shim_get_slow(
    o: &JsObject,
    trap: &GetTrapArgs<'_>,
    pk: PropertyKey,
    inherited: bool,
    handle: u64,
    ctx: &mut Context,
) -> f64 {
    let GetTrapArgs { target, key, recv } = *trap;
    if target.is_function() {
        return shim_get_function_owner(o, trap, pk, inherited, handle, ctx);
    }
    if !o.has_own_property(pk.clone(), ctx).unwrap_or(false) {
        return shim_get_proto_owner(o, key, recv, pk, inherited, handle, ctx);
    }
    if inherited {
        return shim_get_inherited_value(o, recv, pk, handle, ctx);
    }
    shim_get_owned_value(o, pk, handle, ctx)
}

// Own plain data return: marks leaseability when the value is a scalar, short string,
// or cached Boa proxy; `lease_flags` carries the descriptor attributes when own data.
#[inline]
fn finish_shim_get_own_data(
    v: &BoaValue,
    may_lease: bool,
    lease_flags: u32,
    handle: u64,
    ctx: &mut Context,
) -> f64 {
    let scalar = may_lease
        && match v.variant() {
            JsVariant::Undefined
            | JsVariant::Null
            | JsVariant::Boolean(_)
            | JsVariant::Integer32(_)
            | JsVariant::Float64(_) => true,
            JsVariant::String(s) => s.len() <= V8_LEASE_STRING_MAX,
            _ => false,
        };
    if let Some(n) = boa_number_f64(v) {
        if scalar {
            BRIDGE_RET_META[V8_LEASE_FLAGS_WORD]
                .store(V8_LEASE_READ | lease_flags, Ordering::Relaxed);
        }
        return n;
    }
    let r = finish_v8_ret_get_value(v, false, handle, ctx);
    let tag = BRIDGE_RET_META[2].load(Ordering::Relaxed) & RET_TAG_MASK;
    let leaseable = scalar
        || (may_lease && r.is_nan() && (tag == V8_RET_BOA_PROXY || tag == V8_RET_NEW_BOA_METHOD));
    if leaseable {
        BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(V8_LEASE_READ | lease_flags, Ordering::Relaxed);
    } else if may_lease && matches!(v.variant(), JsVariant::String(_)) {
        BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(V8_LEASE_CLEAN, Ordering::Relaxed);
    }
    r
}

fn boa_inherited_ordinary_data(
    o: &JsObject,
    pk: &PropertyKey,
    ctx: &mut Context,
) -> Option<BoaValue> {
    let own_absent = o
        .try_borrow()
        .map(|b| b.properties().get(pk).is_none())
        .unwrap_or(false);
    if !own_absent {
        return None;
    }
    let mut cur = o.prototype();
    for _ in 0..8 {
        let Some(c) = cur else {
            break;
        };
        if !c.is_ordinary() || bridged_v8_handle(&c, ctx).is_some() {
            break;
        }
        if let Some((_, _, _, _, v)) = c.ks_own_data_slot(pk) {
            return Some(v);
        }
        let has_own = c
            .try_borrow()
            .map(|b| b.properties().get(pk).is_some())
            .unwrap_or(true);
        if has_own {
            break;
        }
        cur = c.prototype();
    }
    None
}

fn own_data_lease_eligible(o: &JsObject, ctx: &Context) -> bool {
    if o.is_ordinary() {
        return true;
    }
    o.is_callable()
        && !o.is::<BoaProxy>()
        && !JsObject::equals(o, &ctx.intrinsics().constructors().function().prototype())
}

#[inline(never)]
fn shim_get_ctx(
    handle: u64,
    key_id: u32,
    flags: u32,
    key: &JsValue,
    target: &JsValue,
    recv: &JsValue,
    ctx: &mut Context,
) -> f64 {
    let inherited = flags & 2 != 0;
    let is_new = flags & 4 != 0;
    let Some(o) = get_boa(handle) else {
        return finish_tramp_undefined();
    };
    let is_fn_proto = (flags & 1 != 0)
        && JsObject::equals(&o, &ctx.intrinsics().constructors().function().prototype());
    if !inherited && !is_fn_proto {
        if let Some(entry) = prop_ic_lookup(&o, key_id) {
            if entry.attrs & PROP_ATTR_ACCESSOR != 0 {
                if entry.slot != PROP_IC_ACCESSOR_SLOT {
                    if let Some((getter, _setter)) =
                        o.ks_ic_accessor_get(entry.shape_addr, entry.shape_ver, entry.slot)
                    {
                        let getter = getter.as_callable().and_then(JsFunction::from_object);
                        return finish_accessor_get(&o, getter, handle, ctx);
                    }
                }
            } else if let Some(v) = o.ks_ic_get(entry.shape_addr, entry.shape_ver, entry.slot) {
                let r = finish_shim_get_own_data(
                    &v,
                    own_data_lease_eligible(&o, ctx),
                    lease_flags_from_attrs(entry.attrs),
                    handle,
                    ctx,
                );
                mark_get_lease_key_id(key_id);
                return r;
            }
        }
    }
    let pk = resolve_bridge_key(key_id, is_new, key, ctx);
    if target.is_function() && key_id == 0 && is_v8_has_instance_symbol(key) {
        let trap = GetTrapArgs { target, key, recv };
        return shim_get_function_owner(&o, &trap, pk, inherited, handle, ctx);
    }
    if !inherited && !is_fn_proto {
        if let Some((shape_addr, shape_ver, slot, writable, v)) = o.ks_own_data_slot(&pk) {
            let ordinary = own_data_lease_eligible(&o, ctx);
            let attrs = if ordinary {
                own_prop_attrs(&o, &pk, writable)
            } else if writable {
                PROP_ATTR_WRITABLE
            } else {
                0
            };
            if key_id > 0 && ordinary {
                prop_ic_store(key_id, shape_addr, shape_ver, slot, attrs);
            }
            let r =
                finish_shim_get_own_data(&v, ordinary, lease_flags_from_attrs(attrs), handle, ctx);
            mark_get_lease_property_key(&pk);
            return r;
        }
        if let PropertyKey::Index(idx) = pk {
            if let Some((v, lf)) = boa_index_lease_get(&o, idx.get(), ctx) {
                let r = finish_shim_get_own_data(&v, true, lf, handle, ctx);
                mark_get_lease_property_key(&pk);
                return r;
            }
        }
        if o.is_ordinary() {
            if let Some(v) = boa_inherited_ordinary_data(&o, &pk, ctx) {
                let r = finish_shim_get_own_data(&v, true, 0, handle, ctx);
                mark_get_lease_property_key(&pk);
                return r;
            }
        }
        if !matches!(pk, PropertyKey::Index(_)) {
            if let Some(desc) = own_desc_by_key_id(&o, key_id, key, ctx) {
                if desc.is_accessor_descriptor() {
                    prop_ic_record_accessor(&o, key_id, &pk);
                    let (getter, _setter) = accessor_parts(&desc);
                    return finish_accessor_get(&o, getter, handle, ctx);
                }
            }
        }
    }
    // Non-own-data reads can run Boa getters or Proxy traps; flush pending writes first.
    flush_pending_and_bump_epoch_chaperoned(ctx);
    let key_v8 = if key.is_undefined() {
        property_key_to_v8(&pk, ctx)
    } else {
        key.clone()
    };
    let trap = GetTrapArgs {
        target,
        key: &key_v8,
        recv,
    };
    shim_get_slow(&o, &trap, pk, inherited, handle, ctx)
}

pub(crate) fn bridge_shim_get(
    handle: f64,
    key_id: u32,
    flags: u32,
    key: JsValue,
    target: JsValue,
    recv: JsValue,
) -> f64 {
    if flags & 4 != 0 && key_id > 0 {
        let _ = store_bridge_key(key_id, &key);
    }
    BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(0, Ordering::Relaxed);
    with_context_keep_lease(|ctx| {
        shim_get_ctx(handle as u64, key_id, flags, &key, &target, &recv, ctx)
    })
    .unwrap_or_else(finish_tramp_undefined)
}

// Scalar proxy-get fast path: cached key id on a non-function, non-inherited target, with
// the receiver reconstructed from the V8 identity cache only if the chain hits a V8 super.
#[inline(never)]
fn shim_get_id_ctx(handle: u64, key_id: u32, ctx: &mut Context) -> f64 {
    let Some(o) = get_boa(handle) else {
        return finish_tramp_undefined();
    };
    if let Some(entry) = prop_ic_lookup(&o, key_id) {
        if entry.attrs & PROP_ATTR_ACCESSOR != 0 {
            if entry.slot != PROP_IC_ACCESSOR_SLOT {
                if let Some((getter, _setter)) =
                    o.ks_ic_accessor_get(entry.shape_addr, entry.shape_ver, entry.slot)
                {
                    let getter = getter.as_callable().and_then(JsFunction::from_object);
                    return finish_accessor_get(&o, getter, handle, ctx);
                }
            }
        } else if let Some(v) = o.ks_ic_get(entry.shape_addr, entry.shape_ver, entry.slot) {
            let r = finish_shim_get_own_data(
                &v,
                own_data_lease_eligible(&o, ctx),
                lease_flags_from_attrs(entry.attrs),
                handle,
                ctx,
            );
            mark_get_lease_key_id(key_id);
            return r;
        }
    }
    let pk = resolve_bridge_key(key_id, false, &JsValue::UNDEFINED, ctx);
    if let Some((shape_addr, shape_ver, slot, writable, v)) = o.ks_own_data_slot(&pk) {
        let ordinary = own_data_lease_eligible(&o, ctx);
        let attrs = if ordinary {
            own_prop_attrs(&o, &pk, writable)
        } else if writable {
            PROP_ATTR_WRITABLE
        } else {
            0
        };
        if key_id > 0 && ordinary {
            prop_ic_store(key_id, shape_addr, shape_ver, slot, attrs);
        }
        let r = finish_shim_get_own_data(&v, ordinary, lease_flags_from_attrs(attrs), handle, ctx);
        mark_get_lease_property_key(&pk);
        return r;
    }
    if let PropertyKey::Index(idx) = pk {
        if let Some((v, lf)) = boa_index_lease_get(&o, idx.get(), ctx) {
            let r = finish_shim_get_own_data(&v, true, lf, handle, ctx);
            mark_get_lease_property_key(&pk);
            return r;
        }
    }
    if !matches!(pk, PropertyKey::Index(_)) {
        if let Some(desc) = own_desc_by_key_id(&o, key_id, &JsValue::UNDEFINED, ctx) {
            if desc.is_accessor_descriptor() {
                prop_ic_record_accessor(&o, key_id, &pk);
                let (getter, _setter) = accessor_parts(&desc);
                return finish_accessor_get(&o, getter, handle, ctx);
            }
            // Own non-writable data slot: dispatch directly without a second walk.
            flush_pending_and_bump_epoch_chaperoned(ctx);
            return shim_get_owned_value(&o, pk, handle, ctx);
        }
    }
    if o.is_ordinary() {
        if let Some(v) = boa_inherited_ordinary_data(&o, &pk, ctx) {
            let r = finish_shim_get_own_data(&v, true, 0, handle, ctx);
            mark_get_lease_property_key(&pk);
            return r;
        }
    }
    // Non-own-data reads can run Boa getters or Proxy traps; flush pending writes first.
    flush_pending_and_bump_epoch_chaperoned(ctx);
    if o.has_own_property(pk.clone(), ctx).unwrap_or(false) {
        return shim_get_owned_value(&o, pk, handle, ctx);
    }
    match boa_chain_owner(&o, &pk, None, ctx) {
        FnKeyOwner::Boa | FnKeyOwner::FunctionProto => shim_get_owned_value(&o, pk, handle, ctx),
        FnKeyOwner::V8Super(sup) => {
            let recv = boa_v8_lookup(&o, ctx).unwrap_or(JsValue::UNDEFINED);
            let key_v8 = property_key_to_v8(&pk, ctx);
            shim_get_v8_super(&sup, &key_v8, &recv, ctx)
        }
    }
}

pub(crate) fn bridge_shim_get_id(handle: f64, key_id: u32) -> f64 {
    BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(0, Ordering::Relaxed);
    with_context_keep_lease(|ctx| shim_get_id_ctx(handle as u64, key_id, ctx))
        .unwrap_or_else(finish_tramp_undefined)
}

// [[Get]] with an explicit receiver, so a boa getter inherited by a V8 object runs on that
// object rather than on the prototype that holds it. Boa exposes this only as Reflect.get.
#[inline(never)]
fn boa_get_with_receiver(
    o: &JsObject,
    key: PropertyKey,
    receiver: BoaValue,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let key: BoaValue = match key {
        PropertyKey::String(s) => s.into(),
        PropertyKey::Symbol(s) => s.into(),
        PropertyKey::Index(i) => BoaValue::from(i.get()),
    };
    let reflect_get = ctx
        .intrinsics()
        .objects()
        .reflect()
        .get(js_string!("get"), ctx)?;
    let Some(reflect_get) = reflect_get.as_callable() else {
        return Err(JsNativeError::typ()
            .with_message("Reflect.get is not callable")
            .into());
    };
    reflect_get.call(
        &BoaValue::undefined(),
        &[o.clone().into(), key, receiver],
        ctx,
    )
}

enum FnKeyOwner {
    Boa,
    V8Super(JsValue),
    FunctionProto,
}

#[inline(never)]
fn boa_chain_owner(
    o: &JsObject,
    key: &PropertyKey,
    stop: Option<&JsObject>,
    ctx: &mut Context,
) -> FnKeyOwner {
    let mut cur = Some(o.clone());
    for _ in 0..64 {
        let Some(c) = cur else {
            return FnKeyOwner::FunctionProto;
        };
        if stop.is_some_and(|s| JsObject::equals(&c, s)) {
            return FnKeyOwner::FunctionProto;
        }
        if let Some(h) = bridged_v8_handle(&c, ctx) {
            return FnKeyOwner::V8Super(get_v8(h));
        }
        if c.has_own_property(key.clone(), ctx).unwrap_or(false) {
            return FnKeyOwner::Boa;
        }
        cur = c.prototype().clone();
    }
    FnKeyOwner::FunctionProto
}

#[inline(never)]
fn boa_fn_carries(o: &JsObject, key: &PropertyKey, ctx: &mut Context) -> FnKeyOwner {
    let fproto = ctx.intrinsics().constructors().function().prototype();
    boa_chain_owner(o, key, Some(&fproto), ctx)
}

// `Reflect.get(target, key, receiver)` — js_sys only binds the two-argument
// form, and the receiver is the point: a V8 getter found up the chain has
// to run with `this` = the object the read started from.
#[wasm_bindgen::prelude::wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = Reflect, js_name = get, catch)]
    fn reflect_get_with_receiver(
        target: &JsValue,
        key: &JsValue,
        receiver: &JsValue,
    ) -> Result<JsValue, JsValue>;

    #[derive(Clone)]
    type BridgeHelper;

    #[wasm_bindgen(method, js_name = kind)]
    fn kind(this: &BridgeHelper, v: &JsValue) -> u32;

    #[wasm_bindgen(method, js_name = num)]
    fn num(this: &BridgeHelper, v: &JsValue) -> f64;

    #[wasm_bindgen(method, js_name = wmGet)]
    fn wm_get(this: &BridgeHelper, map: &WeakMap, key: &Object) -> f64;

    #[wasm_bindgen(method, js_name = wmSet)]
    fn wm_set(this: &BridgeHelper, map: &WeakMap, key: &Object, val: f64);

    #[wasm_bindgen(method, js_name = call0, catch)]
    fn call0(this: &BridgeHelper, f: &Function, this_arg: &JsValue) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, js_name = call1, catch)]
    fn call1(
        this: &BridgeHelper,
        f: &Function,
        this_arg: &JsValue,
        a0: &JsValue,
    ) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, js_name = call2, catch)]
    fn call2(
        this: &BridgeHelper,
        f: &Function,
        this_arg: &JsValue,
        a0: &JsValue,
        a1: &JsValue,
    ) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(method, js_name = call3, catch)]
    fn call3(
        this: &BridgeHelper,
        f: &Function,
        this_arg: &JsValue,
        a0: &JsValue,
        a1: &JsValue,
        a2: &JsValue,
    ) -> Result<JsValue, JsValue>;
}

#[inline(never)]
fn shim_has_ctx(
    handle: u64,
    key_id: u32,
    flags: u32,
    key: &JsValue,
    target: &JsValue,
    ctx: &mut Context,
) -> bool {
    let is_new = flags & 4 != 0;
    let is_fn = flags & 1 != 0;
    let pk = resolve_bridge_key(key_id, is_new, key, ctx);
    let Some(o) = get_boa(handle) else {
        return false;
    };
    if o.has_property(pk.clone(), ctx).unwrap_or(false) {
        return true;
    }
    if !is_slotted(handle) && !is_fn {
        return false;
    }
    let shell = target.unchecked_ref::<Object>();
    let key_v8 = if key.is_undefined() {
        property_key_to_v8(&pk, ctx)
    } else {
        key.clone()
    };
    let slot = shell_slot(shell, &key_v8);
    if !slot.is_object() {
        return false;
    }
    if slot_is_fixed(&slot) || o.has_own_property(pk, ctx).unwrap_or(false) {
        return true;
    }
    let _ = Reflect::delete_property(shell, &key_v8);
    false
}

fn boa_chain_has_proxy(o: &JsObject) -> bool {
    let mut cur = Some(o.clone());
    for _ in 0..64 {
        let Some(c) = cur else {
            return false;
        };
        if c.is::<BoaProxy>() {
            return true;
        }
        cur = c.prototype().clone();
    }
    true
}

fn boa_chain_is_ordinary(o: &JsObject) -> bool {
    let mut cur = Some(o.clone());
    for _ in 0..64 {
        let Some(c) = cur else {
            return true;
        };
        if !c.is_ordinary() {
            return false;
        }
        cur = c.prototype().clone();
    }
    false
}

pub(crate) fn bridge_shim_has(
    handle: f64,
    key_id: u32,
    flags: u32,
    key: JsValue,
    target: JsValue,
) -> bool {
    BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(0, Ordering::Relaxed);
    if flags & 4 != 0 && key_id > 0 {
        let _ = store_bridge_key(key_id, &key);
    }
    let keep = get_boa(handle as u64).is_some_and(|o| !boa_chain_has_proxy(&o));
    if keep {
        with_context_keep_lease(|ctx| {
            let found = shim_has_ctx(handle as u64, key_id, flags, &key, &target, ctx);
            let cache_safe = flags & 1 == 0
                && key_id != 0
                && !is_slotted(handle as u64)
                && get_boa(handle as u64).is_some_and(|o| boa_chain_is_ordinary(&o));
            if cache_safe {
                let flag = if found {
                    V8_LEASE_PRESENT
                } else {
                    V8_LEASE_ABSENT
                };
                BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(flag, Ordering::Relaxed);
                mark_leased_key_id(key_id);
            }
            found
        })
        .unwrap_or(false)
    } else {
        with_context(|ctx| shim_has_ctx(handle as u64, key_id, flags, &key, &target, ctx))
            .unwrap_or(false)
    }
}

#[cold]
#[inline(never)]
fn boa_chain_setter_gopd_of(object_ctor: &JsObject, ctx: &mut Context) -> Option<JsObject> {
    object_ctor
        .get(js_string!("getOwnPropertyDescriptor"), ctx)
        .ok()?
        .as_callable()
}

#[cold]
#[inline(never)]
fn boa_chain_setter_gopd(ctx: &mut Context) -> Option<JsObject> {
    let object_ctor = ctx.intrinsics().constructors().object().constructor();
    boa_chain_setter_gopd_of(&object_ctor, ctx)
}

#[cold]
#[inline(never)]
fn boa_chain_setter_key(key: &PropertyKey) -> BoaValue {
    match key {
        PropertyKey::String(s) => s.clone().into(),
        PropertyKey::Symbol(s) => s.clone().into(),
        PropertyKey::Index(i) => BoaValue::from(i.get()),
    }
}

#[cold]
#[inline(never)]
fn boa_chain_setter_has(c: &JsObject, key: &PropertyKey, ctx: &mut Context) -> Option<bool> {
    c.has_own_property(key.clone(), ctx).ok()
}

#[cold]
#[inline(never)]
fn boa_chain_setter_call_gopd(
    gopd: &JsObject,
    c: &JsObject,
    key_v: &BoaValue,
    ctx: &mut Context,
) -> Option<JsObject> {
    let d = gopd
        .call(
            &BoaValue::undefined(),
            &[c.clone().into(), key_v.clone()],
            ctx,
        )
        .ok()?;
    d.as_object()
}

#[cold]
#[inline(never)]
fn boa_chain_setter_field(d: &JsObject, name: JsString, ctx: &mut Context) -> Option<BoaValue> {
    d.get(name, ctx).ok()
}

#[cold]
#[inline(never)]
fn boa_chain_setter_fields(d: &JsObject, ctx: &mut Context) -> Option<Option<JsObject>> {
    let getter = boa_chain_setter_field(d, js_string!("get"), ctx)?;
    let setter = boa_chain_setter_field(d, js_string!("set"), ctx)?;
    if getter.is_undefined() && setter.is_undefined() {
        return None;
    }
    Some(setter.as_callable())
}

#[cold]
#[inline(never)]
fn boa_chain_setter_desc(
    gopd: &JsObject,
    c: &JsObject,
    key_v: &BoaValue,
    ctx: &mut Context,
) -> Option<Option<JsObject>> {
    let d = boa_chain_setter_call_gopd(gopd, c, key_v, ctx)?;
    boa_chain_setter_fields(&d, ctx)
}

#[cold]
#[inline(never)]
fn boa_chain_setter_proto(c: &JsObject) -> Option<JsObject> {
    c.prototype().clone()
}

#[cold]
#[inline(never)]
fn boa_chain_setter(
    o: &JsObject,
    key: &PropertyKey,
    ctx: &mut Context,
) -> Option<Option<JsObject>> {
    let gopd = boa_chain_setter_gopd(ctx)?;
    let key_v = boa_chain_setter_key(key);
    let mut cur = Some(o.clone());
    for _ in 0..64 {
        let c = cur?;
        if boa_chain_setter_has(&c, key, ctx)? {
            return boa_chain_setter_desc(&gopd, &c, &key_v, ctx);
        }
        cur = boa_chain_setter_proto(&c);
    }
    None
}

#[cold]
#[inline(never)]
fn v8_inherits_from_ours(recv: &JsValue, handle: u64) -> bool {
    let mut cur: JsValue = recv.clone();
    for _ in 0..64 {
        let Some(obj) = cur.dyn_ref::<Object>().cloned() else {
            return false;
        };
        let Ok(p) = Reflect::get_prototype_of(&obj) else {
            return false;
        };
        let pv: JsValue = p.into();
        if pv.is_null() || pv.is_undefined() {
            return false;
        }
        if our_v8_lookup(&pv) == Some(handle) {
            return true;
        }
        cur = pv;
    }
    false
}

enum Inherited {
    V8(JsValue),
    Setter(Option<Option<JsObject>>),
}

#[inline(never)]
fn shim_set_inherited_pk(key: &JsValue, ctx: &mut Context) -> PropertyKey {
    if key.is_symbol() {
        PropertyKey::Symbol(v8_symbol_to_boa(
            key.clone().unchecked_into::<Symbol>(),
            ctx,
        ))
    } else {
        JsString::from(key.as_string().unwrap_or_default().as_str()).into()
    }
}

#[inline(never)]
fn shim_set_inherited_lookup(handle: u64, key: &JsValue) -> Option<Inherited> {
    with_context(|ctx| {
        let o = get_boa(handle)?;
        let pk = shim_set_inherited_pk(key, ctx);
        if let FnKeyOwner::V8Super(sup) = boa_chain_owner(&o, &pk, None, ctx) {
            return Some(Inherited::V8(sup));
        }
        Some(Inherited::Setter(boa_chain_setter(&o, &pk, ctx)))
    })
    .flatten()
}

#[inline(never)]
fn shim_set_inherited_v8(sup: &JsValue, key: &JsValue, val: &JsValue, recv: &JsValue) -> bool {
    with_context(|ctx| {
        with_v8(ctx, || Reflect::set_with_receiver(sup, key, val, recv)).unwrap_or(false)
    })
    .unwrap_or(false)
}

#[inline(never)]
fn shim_set_inherited_setter(setter_fn: &JsObject, val: &JsValue, recv: &JsValue) -> bool {
    with_context(|ctx| {
        let this_b = v8_to_boa(recv.clone(), ctx);
        let v_b = v8_to_boa(val.clone(), ctx);
        setter_fn.call(&this_b, &[v_b], ctx).is_ok()
    })
    .unwrap_or(false)
}

#[inline(never)]
fn shim_set_inherited_setter_result(
    setter: Option<JsObject>,
    val: &JsValue,
    recv: &JsValue,
) -> bool {
    match setter {
        Some(setter_fn) => shim_set_inherited_setter(&setter_fn, val, recv),
        None => false,
    }
}

#[inline(never)]
fn shim_set_inherited_desc_value(d: &Object, val: &JsValue) {
    let _ = Reflect::set(d, &JsValue::from_str("value"), val);
}

#[inline(never)]
fn shim_set_inherited_desc_flags(d: &Object) {
    let _ = Reflect::set(d, &JsValue::from_str("writable"), &JsValue::TRUE);
    let _ = Reflect::set(d, &JsValue::from_str("enumerable"), &JsValue::TRUE);
    let _ = Reflect::set(d, &JsValue::from_str("configurable"), &JsValue::TRUE);
}

#[inline(never)]
fn shim_set_inherited_data(recv: &JsValue, key: &JsValue, val: &JsValue) -> bool {
    let recv_obj = recv.unchecked_ref::<Object>();
    let has_own = Reflect::get_own_property_descriptor(recv_obj, key)
        .map(|d| !d.is_undefined())
        .unwrap_or(false);
    let d = Object::new();
    shim_set_inherited_desc_value(&d, val);
    if !has_own {
        shim_set_inherited_desc_flags(&d);
    }
    Reflect::define_property(recv_obj, key, &d).unwrap_or(false)
}

#[inline(never)]
fn shim_set_inherited_obj(handle: u64, key: &JsValue, val: &JsValue, recv: &JsValue) -> bool {
    match shim_set_inherited_lookup(handle, key) {
        Some(Inherited::V8(sup)) => shim_set_inherited_v8(&sup, key, val, recv),
        Some(Inherited::Setter(Some(setter))) => {
            shim_set_inherited_setter_result(setter, val, recv)
        }
        Some(Inherited::Setter(None)) | None => shim_set_inherited_data(recv, key, val),
    }
}

// A V8 set whose receiver inherits from our bridged object: walk the boa chain for a V8
// super-setter or boa setter, else mirror the data property on the receiver. Out of line:
// the prototype and descriptor work is cold next to a direct set.
#[cold]
#[inline(never)]
fn shim_set_inherited(handle: u64, key: &JsValue, val: &JsValue, recv: &JsValue) -> Option<bool> {
    if !v8_inherits_from_ours(recv, handle) {
        return None;
    }
    recv.dyn_ref::<Object>()?;
    Some(shim_set_inherited_obj(handle, key, val, recv))
}

#[cold]
#[inline(never)]
fn shim_set_inherited_direct(
    handle: u64,
    key_id: u32,
    key: &JsValue,
    val_num: f64,
    vt: u32,
    val_v8: &JsValue,
    recv: &JsValue,
) -> Option<bool> {
    let key_v8 = bridge_key_v8_no_ctx(key_id, key);
    let val = match vt {
        V8_KIND_UNDEFINED => JsValue::UNDEFINED,
        V8_KIND_NULL => JsValue::NULL,
        V8_KIND_FALSE => JsValue::FALSE,
        V8_KIND_TRUE => JsValue::TRUE,
        V8_KIND_NUMBER => JsValue::from_f64(val_num),
        V8_KIND_CACHED_STR => cached_boa_string(val_num as u32)
            .map(|s| boa_str_to_v8(&s))
            .unwrap_or(JsValue::UNDEFINED),
        _ => val_v8.clone(),
    };
    shim_set_inherited(handle, &key_v8, &val, recv)
}

// Own writable named data property overwrite on an ordinary object, in place: skips
// `[[Set]]`'s descriptor round trip and vtable dispatch. Out of line so its
// descriptor stays out of `bridge_shim_set`'s frame; false sends other cases to `set`.
#[inline(never)]
fn set_own_writable_data(
    o: &JsObject,
    key: &PropertyKey,
    value: &BoaValue,
    key_id: u32,
) -> Option<u8> {
    if !o.is_ordinary() || matches!(key, PropertyKey::Index(_)) {
        return None;
    }
    let Some((shape_addr, shape_ver, slot, writable, _)) = o.ks_own_data_slot(key) else {
        return None;
    };
    if !writable || !o.ks_ic_set(shape_addr, shape_ver, slot, value) {
        return None;
    }
    if key_id > 0 {
        let attrs = own_prop_attrs(o, key, true);
        prop_ic_store(key_id, shape_addr, shape_ver, slot, attrs);
        Some(attrs)
    } else {
        Some(0)
    }
}

// Scalar proxy-set fast path: cached key id, non-inherited receiver, scalar/cached value.
// Returns 0=false, 1=true, 2=threw (the V8 exception is stored for take_ret).
#[inline(never)]
fn shim_set_id_ctx(
    handle: u64,
    key_id: u32,
    val_tag: u32,
    val_num: f64,
    ctx: &mut Context,
) -> Result<(bool, u32), JsValue> {
    let Some(o) = get_boa(handle) else {
        return Ok((false, 0));
    };
    let bv = v8_to_boa_tagged(val_tag, val_num, JsValue::UNDEFINED, ctx);
    shim_set_id_value_ctx(&o, key_id, bv, ctx)
}

fn shim_set_id_value_ctx(
    o: &JsObject,
    key_id: u32,
    bv: BoaValue,
    ctx: &mut Context,
) -> Result<(bool, u32), JsValue> {
    if key_id > 0 {
        if let Some(entry) = prop_ic_lookup(o, key_id) {
            if entry.attrs & PROP_ATTR_ACCESSOR != 0 {
                if entry.slot != PROP_IC_ACCESSOR_SLOT {
                    if let Some((_getter, setter)) =
                        o.ks_ic_accessor_get(entry.shape_addr, entry.shape_ver, entry.slot)
                    {
                        let setter = setter.as_callable().and_then(JsFunction::from_object);
                        return finish_accessor_set(o, setter, bv, ctx);
                    }
                }
            } else if entry.attrs & PROP_ATTR_WRITABLE != 0
                && o.ks_ic_set(entry.shape_addr, entry.shape_ver, entry.slot, &bv)
            {
                return Ok((true, lease_flags_from_attrs(entry.attrs)));
            }
        }
    }
    let pk = resolve_bridge_key(key_id, false, &JsValue::UNDEFINED, ctx);
    if let Some(attrs) = set_own_writable_data(o, &pk, &bv, key_id) {
        let flags = if key_id > 0 {
            lease_flags_from_attrs(attrs)
        } else {
            0
        };
        return Ok((true, flags));
    }
    if let PropertyKey::Index(idx) = &pk {
        if let Some(res) = boa_index_lease_set(o, idx.get(), &bv, ctx) {
            return res.map(|ok| (ok, 0));
        }
    }
    if key_id > 0 && !matches!(pk, PropertyKey::Index(_)) {
        if let Some(desc) = own_desc_by_key_id(o, key_id, &JsValue::UNDEFINED, ctx) {
            if desc.is_accessor_descriptor() {
                prop_ic_record_accessor(o, key_id, &pk);
                let (_getter, setter) = accessor_parts(&desc);
                return finish_accessor_set(o, setter, bv, ctx);
            }
        }
    }
    // Non-own-writable-data writes can run Boa setters or Proxy traps; flush pending writes first.
    flush_pending_and_bump_epoch_chaperoned(ctx);
    match o.set(pk, bv, false, ctx) {
        Ok(ok) => Ok((ok, 0)),
        Err(e) => match finish_tramp_error(&e, ctx) {
            Ok(_) => Ok((false, 0)),
            Err(err) => Err(err),
        },
    }
}

fn shim_set_status(res: Option<Result<bool, JsValue>>) -> u32 {
    match res {
        Some(Ok(true)) => 1,
        Some(Ok(false)) | None => 0,
        Some(Err(err)) => {
            store_bridge_ret_val(err);
            let _ = store_v8_ret_meta(V8_RET_THROW, 0);
            2
        }
    }
}

pub(crate) fn bridge_shim_set_id(handle: f64, key_id: u32, val_tag: u32, val_num: f64) -> u32 {
    let res = with_context_keep_lease(|ctx| {
        shim_set_id_ctx(handle as u64, key_id, val_tag, val_num, ctx)
    });
    let flags = match &res {
        Some(Ok((_, flags))) => *flags,
        _ => 0,
    };
    BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(flags, Ordering::Relaxed);
    if flags != 0 {
        mark_leased_key_id(key_id);
    }
    shim_set_status(res.map(|r| r.map(|(ok, _)| ok)))
}

// Number-only V8->Boa set export: skips tag decoding for the common scalar store.
pub(crate) fn bridge_shim_set_num_id(handle: f64, key_id: u32, val_num: f64) -> u32 {
    let res = with_context_keep_lease(|ctx| {
        let Some(o) = get_boa(handle as u64) else {
            return Ok((false, 0));
        };
        shim_set_id_value_ctx(&o, key_id, BoaValue::from(val_num), ctx)
    });
    let flags = match &res {
        Some(Ok((_, flags))) => *flags,
        _ => 0,
    };
    BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(flags, Ordering::Relaxed);
    if flags != 0 {
        mark_leased_key_id(key_id);
    }
    shim_set_status(res.map(|r| r.map(|(ok, _)| ok)))
}

pub(crate) fn bridge_set_id_str_id(handle: f64, key_id: u32, str_id: u32) -> u32 {
    bridge_shim_set_id(handle, key_id, V8_KIND_CACHED_STR, f64::from(str_id))
}

pub(crate) fn bridge_set_id_str_buf(handle: f64, key_id: u32, len_flag: u32) -> u32 {
    let len = (len_flag & 0x7fff) as usize;
    let utf16 = len_flag & 0x8000 != 0;
    if len > if utf16 { 1024 } else { 2048 } || len_flag & !0xffff != 0 {
        return 0;
    }
    let value = if utf16 {
        utf16_buf_at_to_boa(len, 512)
    } else {
        ascii_buf_to_boa(len, 512)
    };
    let res = with_context_keep_lease(|ctx| {
        let Some(o) = get_boa(handle as u64) else {
            return Ok((false, 0));
        };
        shim_set_id_value_ctx(&o, key_id, value.into(), ctx)
    });
    let flags = match &res {
        Some(Ok((_, flags))) => *flags,
        _ => 0,
    };
    BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(flags, Ordering::Relaxed);
    if flags != 0 {
        mark_leased_key_id(key_id);
    }
    shim_set_status(res.map(|r| r.map(|(ok, _)| ok)))
}

pub(crate) fn bridge_shim_set(
    handle: f64,
    key_id: u32,
    flags: u32,
    val_num: f64,
    val_v8: JsValue,
    key: JsValue,
    _target: JsValue,
    recv: JsValue,
) -> bool {
    let inherited = flags & 2 != 0;
    let is_new = flags & 4 != 0;
    let vt = flags >> 4;
    if is_new && key_id > 0 {
        let _ = store_bridge_key(key_id, &key);
    }
    if inherited {
        if let Some(ok) =
            shim_set_inherited_direct(handle as u64, key_id, &key, val_num, vt, &val_v8, &recv)
        {
            return ok;
        }
    }
    with_context(|ctx| {
        let Some(o) = get_boa(handle as u64) else {
            return false;
        };
        let bv = v8_to_boa_tagged(vt, val_num, val_v8, ctx);
        if !inherited && key_id > 0 {
            if let Some(entry) = prop_ic_lookup(&o, key_id) {
                if entry.attrs & PROP_ATTR_ACCESSOR != 0 {
                    if entry.slot != PROP_IC_ACCESSOR_SLOT {
                        if let Some((_getter, setter)) =
                            o.ks_ic_accessor_get(entry.shape_addr, entry.shape_ver, entry.slot)
                        {
                            let setter = setter.as_callable().and_then(JsFunction::from_object);
                            return finish_accessor_set(&o, setter, bv, ctx)
                                .map(|(ok, _)| ok)
                                .unwrap_or(false);
                        }
                    }
                    if let Some(desc) = own_desc_by_key_id(&o, key_id, &key, ctx) {
                        if desc.is_accessor_descriptor() {
                            let (_getter, setter) = accessor_parts(&desc);
                            return finish_accessor_set(&o, setter, bv, ctx)
                                .map(|(ok, _)| ok)
                                .unwrap_or(false);
                        }
                    }
                } else if entry.attrs & PROP_ATTR_WRITABLE != 0
                    && o.ks_ic_set(entry.shape_addr, entry.shape_ver, entry.slot, &bv)
                {
                    return true;
                }
            }
        }
        let pk = resolve_bridge_key(key_id, is_new, &key, ctx);
        if !inherited && set_own_writable_data(&o, &pk, &bv, key_id).is_some() {
            return true;
        }
        if !inherited && !matches!(pk, PropertyKey::Index(_)) {
            if let Some(desc) = own_desc_by_key_id(&o, key_id, &key, ctx) {
                if desc.is_accessor_descriptor() {
                    prop_ic_record_accessor(&o, key_id, &pk);
                    let (_getter, setter) = accessor_parts(&desc);
                    return finish_accessor_set(&o, setter, bv, ctx)
                        .map(|(ok, _)| ok)
                        .unwrap_or(false);
                }
            }
        }
        o.set(pk, bv, false, ctx).unwrap_or(false)
    })
    .unwrap_or(false)
}

fn shim_delete(target: JsValue, key: JsValue) -> JsValue {
    __ks_boa_lease_flush_dirty();
    let Some(handle) = target_handle_get(&target) else {
        return JsValue::from_bool(false);
    };
    with_context(|ctx| {
        let Some(o) = get_boa(handle) else {
            return JsValue::from_bool(false);
        };
        let pk: PropertyKey = if key.is_symbol() {
            PropertyKey::Symbol(v8_symbol_to_boa(
                key.clone().unchecked_into::<Symbol>(),
                ctx,
            ))
        } else {
            PropertyKey::from(JsString::from(key.as_string().unwrap_or_default().as_str()))
        };
        let scoped = o.is_ordinary()
            && !o.is_array()
            && !o.is::<BoaProxy>()
            && o.try_borrow()
                .ok()
                .and_then(|b| b.properties().get(&pk))
                .is_some_and(|d| d.configurable() == Some(true));
        let ok = o.delete_property_or_throw(pk, ctx).unwrap_or(false);
        if ok {
            bump_plan_epoch();
            if let Some(shell) = target.dyn_ref::<Object>() {
                let _ = Reflect::delete_property(shell, &key);
            }
            if !scoped || !__ks_boa_lease_delete_key(handle as f64, &key) {
                v8_boa_lease_flush_all();
            }
        }
        JsValue::from_bool(ok)
    })
    .unwrap_or(JsValue::from_bool(false))
}

enum DefineOutcome {
    Rejected,
    InBoa,
    Mirror(Option<Object>),
}

struct DefineFields {
    value: Option<JsValue>,
    writable: Option<JsValue>,
    getter: Option<JsValue>,
    setter: Option<JsValue>,
    enumerable: Option<JsValue>,
    configurable: Option<JsValue>,
}

#[cold]
#[inline(never)]
fn v8_symbol_key_to_boa(key: &JsValue, ctx: &mut Context) -> PropertyKey {
    PropertyKey::Symbol(v8_symbol_to_boa(
        key.clone().unchecked_into::<Symbol>(),
        ctx,
    ))
}

#[inline(never)]
fn desc_present_field(d: &JsValue, name: &str) -> Option<JsValue> {
    let k = JsValue::from_str(name);
    if Reflect::has(d, &k).unwrap_or(false) {
        Reflect::get(d, &k).ok()
    } else {
        None
    }
}

#[inline(never)]
fn shim_define_fields(desc: &JsValue) -> DefineFields {
    DefineFields {
        value: desc_present_field(desc, "value"),
        writable: desc_present_field(desc, "writable"),
        getter: desc_present_field(desc, "get"),
        setter: desc_present_field(desc, "set"),
        enumerable: desc_present_field(desc, "enumerable"),
        configurable: desc_present_field(desc, "configurable"),
    }
}

#[inline(never)]
fn shim_define_data_desc(
    value: Option<JsValue>,
    writable: Option<&JsValue>,
    enumerable: Option<&JsValue>,
    configurable: Option<&JsValue>,
    ctx: &mut Context,
) -> PropertyDescriptor {
    let mut b = PropertyDescriptor::builder();
    if let Some(v) = value {
        b = b.value(v8_to_boa(v, ctx));
    }
    if let Some(w) = writable {
        b = b.writable(w.is_truthy());
    }
    if let Some(e) = enumerable {
        b = b.enumerable(e.is_truthy());
    }
    if let Some(c) = configurable {
        b = b.configurable(c.is_truthy());
    }
    b.build()
}

#[cold]
#[inline(never)]
fn shim_define_accessor_desc(
    getter: Option<JsValue>,
    setter: Option<JsValue>,
    value: Option<JsValue>,
    writable: Option<&JsValue>,
    enumerable: Option<&JsValue>,
    configurable: Option<&JsValue>,
    ctx: &mut Context,
) -> PropertyDescriptor {
    let mut b = PropertyDescriptor::builder();
    if let Some(g) = getter {
        b = b.get(v8_to_boa(g, ctx));
    }
    if let Some(st) = setter {
        b = b.set(v8_to_boa(st, ctx));
    }
    if let Some(v) = value {
        b = b.value(v8_to_boa(v, ctx));
    }
    if let Some(w) = writable {
        b = b.writable(w.is_truthy());
    }
    if let Some(e) = enumerable {
        b = b.enumerable(e.is_truthy());
    }
    if let Some(c) = configurable {
        b = b.configurable(c.is_truthy());
    }
    b.build()
}

#[inline(never)]
fn shim_define_fields_desc(fields: DefineFields, ctx: &mut Context) -> PropertyDescriptor {
    let DefineFields {
        value,
        writable,
        getter,
        setter,
        enumerable,
        configurable,
    } = fields;
    if getter.is_some() || setter.is_some() {
        shim_define_accessor_desc(
            getter,
            setter,
            value,
            writable.as_ref(),
            enumerable.as_ref(),
            configurable.as_ref(),
            ctx,
        )
    } else {
        shim_define_data_desc(
            value,
            writable.as_ref(),
            enumerable.as_ref(),
            configurable.as_ref(),
            ctx,
        )
    }
}

#[inline(never)]
fn shim_define_in_boa(
    handle: u64,
    key: &JsValue,
    slot_fixed: bool,
    asked_fixed: bool,
    fields: DefineFields,
    ctx: &mut Context,
) -> DefineOutcome {
    let Some(o) = get_boa(handle) else {
        return DefineOutcome::Rejected;
    };
    let pk: PropertyKey = if key.is_symbol() {
        v8_symbol_key_to_boa(key, ctx)
    } else {
        PropertyKey::from(JsString::from(key.as_string().unwrap_or_default().as_str()))
    };
    let desc = shim_define_fields_desc(fields, ctx);
    if o.define_property_or_throw(pk.clone(), desc, ctx).is_err() {
        return DefineOutcome::Rejected;
    }
    bump_plan_epoch();
    let own = boa_own_desc(&o, &pk);
    let fixed = own
        .as_ref()
        .map_or(asked_fixed, |d| d.configurable() == Some(false));
    if !fixed && !slot_fixed {
        return DefineOutcome::InBoa;
    }
    DefineOutcome::Mirror(own.map(|d| boa_desc_to_v8(&d, ctx)))
}

#[cold]
#[inline(never)]
fn shim_define_mirror(
    shell: &Object,
    key: &JsValue,
    mirror: Object,
    slot: &JsValue,
    slot_fixed: bool,
    desc: &JsValue,
    handle: u64,
) -> bool {
    // V8 compares get/set/value with a fixed slot by identity, so they come from that slot
    // or the caller, never a trampoline boa_to_v8 minted afresh (a partial re-define).
    if slot_fixed {
        for name in ["get", "set"] {
            let k = JsValue::from_str(name);
            if Reflect::has(slot, &k).unwrap_or(false) {
                let _ = Reflect::set(&mirror, &k, &desc_field(slot, name));
            }
        }
    }
    for name in ["get", "set", "value"] {
        if let Some(v) = desc_present_field(desc, name) {
            let _ = Reflect::set(&mirror, &JsValue::from_str(name), &v);
        }
    }
    mark_slotted(handle);
    Reflect::define_property(shell, key, &mirror).unwrap_or(false)
}

#[inline(never)]
fn shim_define_slot_ok(shell: &Object, key: &JsValue, desc: &JsValue) -> Option<(JsValue, bool)> {
    let slot: JsValue =
        Reflect::get_own_property_descriptor(shell, key).unwrap_or(JsValue::UNDEFINED);
    let slot_fixed = slot.is_object() && !desc_field(&slot, "configurable").is_truthy();
    if !slot.is_object() && !Reflect::is_extensible(shell).unwrap_or(true) {
        return None;
    }
    if slot_fixed && !fixed_slot_accepts(&slot, desc) {
        return None;
    }
    Some((slot, slot_fixed))
}

#[inline(never)]
fn shim_define_outcome(
    handle: u64,
    key: &JsValue,
    slot_fixed: bool,
    asked_fixed: bool,
    fields: DefineFields,
) -> DefineOutcome {
    with_context(|ctx| shim_define_in_boa(handle, key, slot_fixed, asked_fixed, fields, ctx))
        .unwrap_or(DefineOutcome::Rejected)
}

fn shim_define(target: JsValue, key: JsValue, desc: JsValue) -> JsValue {
    v8_boa_lease_flush_all();
    let Some(handle) = target_handle_get(&target) else {
        return JsValue::from_bool(false);
    };
    let Some(shell) = target.dyn_ref::<Object>() else {
        return JsValue::from_bool(false);
    };
    let Some((slot, slot_fixed)) = shim_define_slot_ok(shell, &key, &desc) else {
        return JsValue::from_bool(false);
    };
    let fields = shim_define_fields(&desc);
    let asked_fixed = fields.configurable.as_ref().is_some_and(|c| !c.is_truthy());
    let outcome = shim_define_outcome(handle, &key, slot_fixed, asked_fixed, fields);
    let ok = match outcome {
        DefineOutcome::Rejected | DefineOutcome::Mirror(None) => false,
        DefineOutcome::InBoa => true,
        DefineOutcome::Mirror(Some(mirror)) => {
            shim_define_mirror(shell, &key, mirror, &slot, slot_fixed, &desc, handle)
        }
    };
    JsValue::from_bool(ok)
}

fn desc_field(d: &JsValue, name: &str) -> JsValue {
    Reflect::get(d, &JsValue::from_str(name)).unwrap_or(JsValue::UNDEFINED)
}

fn v8_key_to_boa(key: &JsValue, ctx: &mut Context) -> PropertyKey {
    if key.is_symbol() {
        PropertyKey::Symbol(v8_symbol_to_boa(
            key.clone().unchecked_into::<Symbol>(),
            ctx,
        ))
    } else {
        PropertyKey::from(JsString::from(key.as_string().unwrap_or_default().as_str()))
    }
}

#[inline(never)]
fn boa_key_to_v8(pk: &PropertyKey, ctx: &mut Context) -> JsValue {
    match pk {
        PropertyKey::String(s) => boa_key_str_to_v8(s),
        PropertyKey::Index(i) => JsValue::from_str(&i.get().to_string()),
        PropertyKey::Symbol(s) => boa_symbol_to_v8(s, ctx).into(),
    }
}

fn boa_own_desc(o: &JsObject, pk: &PropertyKey) -> Option<PropertyDescriptor> {
    let obj = o.try_borrow().ok()?;
    let own = obj.properties().get(pk);
    drop(obj);
    own
}

// Handles whose shell (proxy target) holds own slots: a fixed define, a gopd mirror or a
// closed shell. Any other object shell is empty, so its slot lookup can skip a crossing.
thread_local! {
    // Internal handles: FxHash keeps SipHash-1-3 off the per-lookup path, and a fixed hasher
    // lets the cell initialise as a const static.
    static SLOTTED: RefCell<rustc_hash::FxHashSet<u64>> =
        const { RefCell::new(std::collections::HashSet::with_hasher(rustc_hash::FxBuildHasher)) };
}

fn mark_slotted(handle: u64) {
    SLOTTED.with(|s| s.borrow_mut().insert(handle));
}

fn is_slotted(handle: u64) -> bool {
    SLOTTED.with(|s| s.borrow().contains(&handle))
}

fn shell_slot(shell: &Object, key: &JsValue) -> JsValue {
    Reflect::get_own_property_descriptor(shell, key).unwrap_or(JsValue::UNDEFINED)
}

fn slot_is_fixed(slot: &JsValue) -> bool {
    slot.is_object() && !desc_field(slot, "configurable").is_truthy()
}

#[inline(never)]
fn close_shell_stand_in() -> Object {
    let stand_in = Object::new();
    let _ = Reflect::set(&stand_in, &"writable".into(), &JsValue::TRUE);
    let _ = Reflect::set(&stand_in, &"configurable".into(), &JsValue::TRUE);
    stand_in
}

#[inline(never)]
fn close_shell_mirror_fixed(
    shell: &Object,
    key: &JsValue,
    d: &PropertyDescriptor,
    ctx: &mut Context,
) {
    let desc = boa_desc_to_v8(d, ctx);
    let _ = Reflect::define_property(shell, key, &desc);
}

#[inline(never)]
fn close_shell_apply_key(
    shell: &Object,
    o: &JsObject,
    pk: &PropertyKey,
    key: &JsValue,
    stand_in: &Object,
    ctx: &mut Context,
) {
    if let Some(d) = boa_own_desc(o, pk).filter(|d| d.configurable() == Some(false)) {
        close_shell_mirror_fixed(shell, key, &d, ctx);
        return;
    }
    if !shell_slot(shell, key).is_object() {
        let _ = Reflect::define_property(shell, key, stand_in);
    }
}

#[inline(never)]
fn close_shell_key(
    shell: &Object,
    o: &JsObject,
    pk: &PropertyKey,
    listed: &js_sys::Set,
    stand_in: &Object,
    ctx: &mut Context,
) {
    let key = boa_key_to_v8(pk, ctx);
    listed.add(&key);
    close_shell_apply_key(shell, o, pk, &key, stand_in, ctx);
}

#[inline(never)]
fn close_shell_keys(
    shell: &Object,
    o: &JsObject,
    listed: &js_sys::Set,
    stand_in: &Object,
    ctx: &mut Context,
) {
    let stamp = stamp_pk();
    for pk in o.own_property_keys(ctx).unwrap_or_default() {
        if pk == stamp {
            continue;
        }
        close_shell_key(shell, o, &pk, listed, stand_in, ctx);
    }
}

#[inline(never)]
fn close_shell_prune(shell: &Object, listed: &js_sys::Set) {
    for k in Reflect::own_keys(shell)
        .map(|a| a.to_vec())
        .unwrap_or_default()
    {
        if !listed.has(&k) {
            let _ = Reflect::delete_property(shell, &k);
        }
    }
}

#[inline(never)]
fn close_shell(shell: &Object, o: &JsObject, ctx: &mut Context) {
    if !Reflect::is_extensible(shell).unwrap_or(false) {
        return;
    }
    if let Some(handle) = target_handle_get(shell) {
        mark_slotted(handle);
    }
    let stand_in = close_shell_stand_in();
    let listed = js_sys::Set::new(&JsValue::UNDEFINED);
    close_shell_keys(shell, o, &listed, &stand_in, ctx);
    close_shell_prune(shell, &listed);
    let _ = Reflect::prevent_extensions(shell);
}

#[cold]
#[inline(never)]
fn prune_shell(shell: &Object, o: &JsObject, ctx: &mut Context) {
    for k in Reflect::own_keys(shell)
        .map(|a| a.to_vec())
        .unwrap_or_default()
    {
        let slot = shell_slot(shell, &k);
        if slot.is_object()
            && !slot_is_fixed(&slot)
            && boa_own_desc(o, &v8_key_to_boa(&k, ctx)).is_none()
        {
            let _ = Reflect::delete_property(shell, &k);
        }
    }
}

fn shim_is_extensible(target: JsValue) -> JsValue {
    v8_boa_lease_flush_all();
    let Some(shell) = target.dyn_ref::<Object>() else {
        return JsValue::FALSE;
    };
    if Reflect::is_extensible(shell).unwrap_or(false) {
        if let Some(handle) = target_handle_get(&target) {
            with_context(|ctx| {
                if let Some(o) = get_boa(handle).filter(|o| o.is_extensible(ctx).is_ok_and(|e| !e))
                {
                    close_shell(shell, &o, ctx);
                }
            });
        }
    }
    JsValue::from_bool(Reflect::is_extensible(shell).unwrap_or(false))
}

fn shim_prevent_extensions(target: JsValue) -> JsValue {
    v8_boa_lease_flush_all();
    let (Some(handle), Some(shell)) = (target_handle_get(&target), target.dyn_ref::<Object>())
    else {
        return JsValue::FALSE;
    };
    let closed = with_context(|ctx| {
        let Some(o) = get_boa(handle) else {
            return false;
        };
        let args = [BoaValue::from(o.clone())];
        if OrdinaryObject::prevent_extensions(&BoaValue::undefined(), &args, ctx).is_err() {
            return false;
        }
        close_shell(shell, &o, ctx);
        true
    })
    .unwrap_or(false);
    JsValue::from_bool(closed && !Reflect::is_extensible(shell).unwrap_or(true))
}

#[cold]
#[inline(never)]
fn fixed_slot_accepts(slot: &JsValue, desc: &JsValue) -> bool {
    if desc_present_field(desc, "configurable").is_some_and(|c| c.is_truthy()) {
        return false;
    }
    if desc_present_field(desc, "enumerable")
        .is_some_and(|e| e.is_truthy() != desc_field(slot, "enumerable").is_truthy())
    {
        return false;
    }
    let accessor =
        desc_present_field(desc, "get").is_some() || desc_present_field(desc, "set").is_some();
    let data = desc_present_field(desc, "value").is_some()
        || desc_present_field(desc, "writable").is_some();
    let slot_accessor = Reflect::has(slot, &JsValue::from_str("get")).unwrap_or(false);
    if (accessor && !slot_accessor) || (data && slot_accessor) {
        return false;
    }
    let same =
        |n: &str| desc_present_field(desc, n).is_none_or(|v| Object::is(&v, &desc_field(slot, n)));
    if slot_accessor {
        return same("get") && same("set");
    }
    desc_field(slot, "writable").is_truthy()
        || (!desc_present_field(desc, "writable").is_some_and(|w| w.is_truthy()) && same("value"))
}

// Descriptor field names, decoded once: building a descriptor re-decoded all four
// per call, and React's for-in over a boa props object asks for two per key.
thread_local! {
    static DESC_KEYS: [JsValue; 6] =
        ["value", "writable", "enumerable", "configurable", "get", "set"].map(JsValue::from_str);
    static DESC_HELPERS: RefCell<Option<(Function, Function)>> = const { RefCell::new(None) };
}

// page-script's one-call descriptor builders: an object literal in V8 instead of
// an empty object plus four Reflect.set crossings. Absent, the slow path stands.
pub(crate) fn install_desc_helpers(data: Function, accessor: Function) {
    DESC_HELPERS.with(|h| *h.borrow_mut() = Some((data, accessor)));
}

const DESC_VALUE: usize = 0;
const DESC_WRITABLE: usize = 1;
const DESC_ENUMERABLE: usize = 2;
const DESC_CONFIGURABLE: usize = 3;
const DESC_GET: usize = 4;
const DESC_SET: usize = 5;

fn desc_flags(d: &PropertyDescriptor) -> JsValue {
    let bit = |b: Option<bool>, v: u8| if b.unwrap_or(false) { v } else { 0 };
    JsValue::from_f64(f64::from(
        bit(d.writable(), 1) | bit(d.enumerable(), 2) | bit(d.configurable(), 4),
    ))
}

#[inline(never)]
fn boa_desc_to_v8(d: &PropertyDescriptor, ctx: &mut Context) -> Object {
    let helpers = DESC_HELPERS.with(|h| h.borrow().clone());
    if let Some((data, accessor)) = helpers {
        let built = if d.is_accessor_descriptor() {
            let side = |f: Option<&BoaValue>, ctx: &mut Context| match f {
                Some(f) if f.is_callable() => boa_to_v8(f, ctx),
                _ => JsValue::UNDEFINED,
            };
            let (g, st) = (side(d.get(), ctx), side(d.set(), ctx));
            accessor.call3(&JsValue::UNDEFINED, &g, &st, &desc_flags(d))
        } else {
            let v = d.value().map_or(JsValue::UNDEFINED, |v| boa_to_v8(v, ctx));
            data.call2(&JsValue::UNDEFINED, &v, &desc_flags(d))
        };
        if let Ok(o) = built {
            return o.unchecked_into();
        }
    }
    let out = Object::new();
    let put = |idx: usize, v: &JsValue| {
        DESC_KEYS.with(|keys| {
            let _ = Reflect::set(&out, &keys[idx], v);
        });
    };
    if d.is_accessor_descriptor() {
        for (idx, f) in [(DESC_GET, d.get()), (DESC_SET, d.set())] {
            let v = match f {
                Some(f) if f.is_callable() => boa_to_v8(f, ctx),
                _ => JsValue::UNDEFINED,
            };
            put(idx, &v);
        }
    } else {
        let v = d.value().map_or(JsValue::UNDEFINED, |v| boa_to_v8(v, ctx));
        put(DESC_VALUE, &v);
        put(
            DESC_WRITABLE,
            &JsValue::from_bool(d.writable().unwrap_or(false)),
        );
    }
    put(
        DESC_ENUMERABLE,
        &JsValue::from_bool(d.enumerable().unwrap_or(false)),
    );
    put(
        DESC_CONFIGURABLE,
        &JsValue::from_bool(d.configurable().unwrap_or(false)),
    );
    out
}

#[inline(never)]
fn shim_get_proto_reflect(target: &JsValue) -> Option<JsValue> {
    Reflect::get_prototype_of(target.unchecked_ref::<Object>())
        .ok()
        .map(Into::into)
}

#[inline(never)]
fn shim_get_proto_ctor_proto(proto: JsObject, ctx: &mut Context) -> Option<JsValue> {
    let ctor = proto.get(js_string!("constructor"), ctx).ok()?;
    let ctor = ctor.as_object()?;
    if boa_intrinsic_ctor_name(&ctor, ctx).is_some() {
        return None;
    }
    Some(boa_to_v8(&proto.into(), ctx))
}

#[inline(never)]
fn shim_get_proto_named_ctx(handle: u64, ctx: &mut Context) -> Option<JsValue> {
    let o = get_boa(handle)?;
    if o.is::<BoaProxy>() {
        flush_pending_and_bump_epoch_chaperoned(ctx);
    }
    if let Some(name) = boa_builtin_ctor_name(&o, ctx) {
        let result = v8_builtin_prototype(name);
        if o.is_ordinary() && result.is_some() {
            BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(V8_LEASE_PROTO, Ordering::Relaxed);
        }
        return result;
    }
    let proto = o.prototype().clone()?;
    let safe = o.is_ordinary()
        && proto.is_ordinary()
        && proto
            .ks_own_data_slot(&PropertyKey::from(js_string!("constructor")))
            .is_some();
    let result = shim_get_proto_ctor_proto(proto, ctx);
    if safe && result.is_some() {
        BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(V8_LEASE_PROTO, Ordering::Relaxed);
    }
    result
}

#[inline(never)]
fn shim_get_proto_named(target: &JsValue) -> Option<JsValue> {
    let handle = target_handle_get(target)?;
    let keep = get_boa(handle).is_some_and(|o| !o.is::<BoaProxy>());
    if keep {
        with_context_keep_lease(|ctx| shim_get_proto_named_ctx(handle, ctx)).flatten()
    } else {
        with_context(|ctx| shim_get_proto_named_ctx(handle, ctx)).flatten()
    }
}

#[inline(never)]
fn shim_get_proto(target: JsValue) -> (JsValue, bool) {
    // Not dyn_ref: its instanceof walks the target's chain, and a bridged class's chain runs
    // through its superclasses' proxies, so every level would walk the rest again.
    // V8 owns function-prototype checks so `Function` tests cannot re-enter Boa.
    if target.is_function() {
        if let Some(p) = shim_get_proto_reflect(&target) {
            return (p, false);
        }
    }
    if let Some(p) = shim_get_proto_named(&target) {
        return (p, false);
    }
    if target.is_object() {
        if let Some(p) = shim_get_proto_reflect(&target) {
            return (p, true);
        }
    }
    (JsValue::NULL, false)
}

pub(crate) fn bridge_shim_get_proto(target: JsValue) -> JsValue {
    BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(0, Ordering::Relaxed);
    let (result, reflect_fallback) = shim_get_proto(target.clone());
    let flags = BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].load(Ordering::Relaxed);
    if reflect_fallback && flags & V8_LEASE_PROTO == 0 && target.is_object() {
        if let Some(handle) = target_handle_get(&target) {
            if get_boa(handle).is_some_and(|o| !o.is::<BoaProxy>()) {
                BRIDGE_RET_META[V8_LEASE_FLAGS_WORD].store(V8_LEASE_PROTO, Ordering::Relaxed);
            }
        }
    }
    result
}

#[inline(never)]
fn shim_own_keys_handle(target: &JsValue) -> Option<u64> {
    target_handle_get(target)
}

#[cold]
#[inline(never)]
fn shim_own_keys_nonextensible(target: &JsValue) -> Option<JsValue> {
    let obj = target.dyn_ref::<Object>()?;
    if Reflect::is_extensible(obj).unwrap_or(true) {
        return None;
    }
    if let Some(handle) = shim_own_keys_handle(target) {
        with_context(|ctx| {
            if let Some(o) = get_boa(handle) {
                prune_shell(obj, &o, ctx);
            }
        });
    }
    if let Ok(keys) = Reflect::own_keys(obj) {
        return Some(keys.into());
    }
    let all = Array::new();
    for k in Object::get_own_property_names(obj).iter() {
        all.push(&k);
    }
    for k in Object::get_own_property_symbols(obj).iter() {
        all.push(&k);
    }
    Some(all.into())
}

#[inline(never)]
fn shim_own_keys_boa(
    handle: u64,
    arr: &Array,
    saw_length: &mut bool,
    saw_prototype: &mut bool,
    ctx: &mut Context,
) {
    let Some(o) = get_boa(handle) else {
        return;
    };
    if o.is::<BoaProxy>() {
        flush_pending_and_bump_epoch_chaperoned(ctx);
    }
    for k in o.own_property_keys(ctx).unwrap_or_default() {
        let key = match &k {
            PropertyKey::String(s) => {
                // `boa_string` 0.22's `JsStr::eq(&str)` zips UTF-16 units without checking
                // length, so guard with exact length to reject prefixes like `"length\u4E00"`.
                *saw_length |= s.len() == 6 && *s == "length";
                *saw_prototype |= s.len() == 9 && *s == "prototype";
                boa_str_to_v8(s)
            }
            PropertyKey::Index(i) => v8_key(&i.get().to_string()),
            PropertyKey::Symbol(_) => continue,
        };
        arr.push(&key);
    }
    if !o.is::<BoaProxy>() && !prehydrate_pin_cold(handle) {
        let _ = try_prehydrate_boa_arg(&BoaValue::from(o), handle, ctx);
    }
}

#[inline(never)]
fn shim_own_keys_collect(handle: u64, arr: &Array) -> (bool, bool) {
    let mut saw_length = false;
    let mut saw_prototype = false;
    with_context_keep_lease(|ctx| {
        shim_own_keys_boa(handle, arr, &mut saw_length, &mut saw_prototype, ctx);
    });
    (saw_length, saw_prototype)
}

#[inline(never)]
fn shim_own_keys_shell_slots(target: &JsValue, arr: &Array) {
    if let Some(shell) = target.dyn_ref::<Object>() {
        for k in Reflect::own_keys(shell)
            .map(|a| a.to_vec())
            .unwrap_or_default()
        {
            let fixed = Reflect::get_own_property_descriptor(shell, &k)
                .is_ok_and(|d| d.is_object() && !desc_field(&d, "configurable").is_truthy());
            if fixed && !arr.includes(&k, 0) {
                arr.push(&k);
            }
        }
    }
}

#[inline(never)]
fn shim_own_keys_finish(target: &JsValue, arr: &Array, saw_length: bool, saw_prototype: bool) {
    if Array::is_array(target) && !saw_length {
        arr.push(&JsValue::from_str("length"));
    }
    if target.is_function() && !saw_prototype {
        arr.push(&JsValue::from_str("prototype"));
    }
    shim_own_keys_shell_slots(target, arr);
}

#[inline(never)]
fn shim_own_keys_array(target: &JsValue) -> JsValue {
    let arr = Array::new();
    let Some(handle) = shim_own_keys_handle(target) else {
        return arr.into();
    };
    let (saw_length, saw_prototype) = shim_own_keys_collect(handle, &arr);
    shim_own_keys_finish(target, &arr, saw_length, saw_prototype);
    arr.into()
}

fn shim_own_keys(target: JsValue) -> JsValue {
    if let Some(keys) = shim_own_keys_nonextensible(&target) {
        return keys;
    }
    shim_own_keys_array(&target)
}

pub(crate) fn bridge_shim_own_keys(target: JsValue) -> JsValue {
    shim_own_keys(target)
}

// Read Boa's property map without descriptor callbacks under a live Context borrow.
// V8 checks proxy invariants against the target's fixed `prototype` descriptor.
fn boa_prototype_writable(o: &JsObject) -> bool {
    let Ok(obj) = o.try_borrow() else {
        return false;
    };
    obj.properties()
        .get(&PropertyKey::from(js_string!("prototype")))
        .and_then(|d| d.writable())
        .unwrap_or(false)
}

#[cold]
#[inline(never)]
fn shim_gopd_function_prototype(o: &JsObject, ctx: &mut Context) -> JsValue {
    let writable = boa_prototype_writable(o);
    let proto = o
        .get(js_string!("prototype"), ctx)
        .map(|v| boa_to_v8(&v, ctx))
        .unwrap_or(JsValue::UNDEFINED);
    let d = Object::new();
    let _ = Reflect::set(&d, &JsValue::from_str("value"), &proto);
    let _ = Reflect::set(
        &d,
        &JsValue::from_str("writable"),
        &JsValue::from_bool(writable),
    );
    let _ = Reflect::set(&d, &JsValue::from_str("enumerable"), &JsValue::FALSE);
    let _ = Reflect::set(&d, &JsValue::from_str("configurable"), &JsValue::FALSE);
    d.into()
}

#[cold]
#[inline(never)]
fn shim_gopd_array_length(
    target: &JsValue,
    o: &JsObject,
    key: &JsValue,
    ctx: &mut Context,
) -> JsValue {
    let len = o
        .get(js_string!("length"), ctx)
        .ok()
        .and_then(|v| v.as_number())
        .unwrap_or(0.0);
    let writable = Reflect::get_own_property_descriptor(target.unchecked_ref::<Object>(), key)
        .map_or(true, |d| desc_field(&d, "writable").is_truthy());
    let d = Object::new();
    let _ = Reflect::set(&d, &JsValue::from_str("value"), &JsValue::from_f64(len));
    let _ = Reflect::set(
        &d,
        &JsValue::from_str("writable"),
        &JsValue::from_bool(writable),
    );
    let _ = Reflect::set(&d, &JsValue::from_str("enumerable"), &JsValue::FALSE);
    let _ = Reflect::set(&d, &JsValue::from_str("configurable"), &JsValue::FALSE);
    d.into()
}

#[inline(never)]
fn shim_gopd_missing_own(
    o: &JsObject,
    shell: &Object,
    key: &JsValue,
    pk: PropertyKey,
    td: JsValue,
    ctx: &mut Context,
) -> JsValue {
    if !slot_is_fixed(&td) {
        if td.is_object() {
            let _ = Reflect::delete_property(shell, key);
        }
        return JsValue::UNDEFINED;
    }
    if desc_field(&td, "writable").is_truthy() {
        let live = o.get(pk, ctx).unwrap_or(BoaValue::undefined());
        let _ = Reflect::set(&td, &"value".into(), &boa_to_v8(&live, ctx));
    }
    td
}

#[inline(never)]
fn shim_gopd_mirror_desc(
    handle: u64,
    shell: &Object,
    key: &JsValue,
    own: &PropertyDescriptor,
    td: &JsValue,
    ctx: &mut Context,
) -> JsValue {
    // Boa's real attributes, accessors included (svelte finds a bindable prop's setter
    // here). V8 takes a non-configurable answer only as the shell holds it, so mirror it.
    let d = boa_desc_to_v8(own, ctx);
    let mirrored = slot_is_fixed(td)
        && desc_field(td, "writable").is_truthy() == own.writable().unwrap_or(false);
    if own.configurable() == Some(false) && !mirrored {
        mark_slotted(handle);
        let _ = Reflect::define_property(shell, key, &d);
    }
    d.into()
}

#[inline(never)]
fn shim_gopd_accessor_desc(
    handle: u64,
    shell: &Object,
    key: &JsValue,
    own: &PropertyDescriptor,
    td: JsValue,
    ctx: &mut Context,
) -> JsValue {
    // A fixed accessor slot holds the get/set V8 defined it with, which V8 compares by
    // identity; a reminted trampoline would fail that check on every later read.
    if slot_is_fixed(&td) {
        return td;
    }
    shim_gopd_mirror_desc(handle, shell, key, own, &td, ctx)
}

#[inline(never)]
fn shim_gopd_data_desc(
    handle: u64,
    shell: &Object,
    key: &JsValue,
    own: &PropertyDescriptor,
    td: JsValue,
    ctx: &mut Context,
) -> JsValue {
    shim_gopd_mirror_desc(handle, shell, key, own, &td, ctx)
}

#[inline(never)]
fn shim_gopd_property(
    handle: u64,
    target: &JsValue,
    key: &JsValue,
    o: &JsObject,
    pk: PropertyKey,
    ctx: &mut Context,
) -> JsValue {
    let shell = target.unchecked_ref::<Object>();
    // A function target is a real V8 function with its own name/length
    // slots; any other shell is empty until mark_slotted says otherwise.
    let td = if is_slotted(handle) || target.is_function() {
        shell_slot(shell, key)
    } else {
        JsValue::UNDEFINED
    };
    let Some(own) = boa_own_desc(o, &pk) else {
        return shim_gopd_missing_own(o, shell, key, pk, td, ctx);
    };
    if own.is_accessor_descriptor() {
        shim_gopd_accessor_desc(handle, shell, key, &own, td, ctx)
    } else {
        if own.configurable() == Some(true) && own.enumerable() == Some(true) {
            mark_leased_property_key(&pk);
        }
        shim_gopd_data_desc(handle, shell, key, &own, td, ctx)
    }
}

#[inline(never)]
fn shim_gopd_in_context(
    handle: u64,
    target: &JsValue,
    key: &JsValue,
    ctx: &mut Context,
) -> JsValue {
    let Some(o) = get_boa(handle) else {
        return JsValue::UNDEFINED;
    };
    if o.is::<BoaProxy>() {
        flush_pending_and_bump_epoch_chaperoned(ctx);
    }
    let key_str = key.as_string();
    let k = key_str.as_deref().unwrap_or_default();
    // Match the function target's fixed `prototype` descriptor, or V8's invariant check throws.
    if k == "prototype" && target.is_function() {
        return shim_gopd_function_prototype(&o, ctx);
    }
    // Array targets require a non-configurable `length` descriptor.
    if k == "length" && Array::is_array(target) {
        return shim_gopd_array_length(target, &o, key, ctx);
    }
    let pk = match key_str.as_deref() {
        Some(k) => PropertyKey::from(JsString::from(k)),
        None if key.is_symbol() => PropertyKey::Symbol(v8_symbol_to_boa(
            key.clone().unchecked_into::<Symbol>(),
            ctx,
        )),
        None => PropertyKey::from(js_string!()),
    };
    shim_gopd_property(handle, target, key, &o, pk, ctx)
}

#[inline(never)]
pub(crate) fn bridge_shim_gopd(target: JsValue, key: JsValue) -> JsValue {
    let Some(handle) = target_handle_get(&target) else {
        return JsValue::UNDEFINED;
    };
    let keep = get_boa(handle).is_some_and(|o| !o.is::<BoaProxy>());
    if keep {
        with_context_keep_lease(|ctx| shim_gopd_in_context(handle, &target, &key, ctx))
            .unwrap_or(JsValue::UNDEFINED)
    } else {
        with_context(|ctx| shim_gopd_in_context(handle, &target, &key, ctx))
            .unwrap_or(JsValue::UNDEFINED)
    }
}

// Ten shared trap closures live for the isolate lifetime.
fn shared_handler() -> Object {
    if let Some(h) = SHARED_HANDLER.with(|c| c.borrow().clone()) {
        return h;
    }
    let handler = Object::new();
    macro_rules! install {
        ($name:literal, $closure:expr) => {{
            let c = $closure;
            let _ = Reflect::set(&handler, &JsValue::from_str($name), c.as_ref());
            c.forget();
        }};
    }
    type J = JsValue;
    let traps: Array = __ks_bridge_proxy_traps().unchecked_into();
    let _ = Reflect::set(&handler, &JsValue::from_str("get"), &traps.get(0));
    let _ = Reflect::set(&handler, &JsValue::from_str("set"), &traps.get(1));
    let _ = Reflect::set(&handler, &JsValue::from_str("has"), &traps.get(2));
    let _ = Reflect::set(&handler, &JsValue::from_str("ownKeys"), &traps.get(3));
    let _ = Reflect::set(
        &handler,
        &JsValue::from_str("getOwnPropertyDescriptor"),
        &traps.get(4),
    );
    let _ = Reflect::set(
        &handler,
        &JsValue::from_str("getPrototypeOf"),
        &traps.get(5),
    );
    install!(
        "deleteProperty",
        Closure::<dyn Fn(J, J) -> J>::new(shim_delete)
    );
    install!(
        "defineProperty",
        Closure::<dyn Fn(J, J, J) -> J>::new(shim_define)
    );
    install!(
        "isExtensible",
        Closure::<dyn Fn(J) -> J>::new(shim_is_extensible)
    );
    install!(
        "preventExtensions",
        Closure::<dyn Fn(J) -> J>::new(shim_prevent_extensions)
    );
    SHARED_HANDLER.with(|c| *c.borrow_mut() = Some(handler.clone()));
    __ks_bridge_set_handler(handler.as_ref());
    handler
}

thread_local! {
    static SHARED_FN_HANDLER: RefCell<Option<Object>> = const { RefCell::new(None) };
}

fn shared_fn_handler() -> Object {
    if let Some(h) = SHARED_FN_HANDLER.with(|c| c.borrow().clone()) {
        return h;
    }
    type J = JsValue;
    let handler: Object = Object::assign(&Object::new(), &shared_handler());
    let reflect = Reflect::get(&js_sys::global(), &J::from_str("Reflect")).unwrap_or(J::UNDEFINED);
    // No apply trap: the default Proxy [[Call]] invokes the trampoline target directly.
    if let Ok(f) = Reflect::get(&reflect, &J::from_str("construct")) {
        let _ = Reflect::set(&handler, &J::from_str("construct"), &f);
    }
    SHARED_FN_HANDLER.with(|c| *c.borrow_mut() = Some(handler.clone()));
    handler
}

#[cold]
#[inline(never)]
fn boa_fn_to_v8_proxy(tramp: JsValue, boa_pin: u64, ctx: &mut Context) -> JsValue {
    let target: Object = tramp.unchecked_into();
    if let Some(o) = get_boa(boa_pin).filter(|o| !boa_prototype_writable(o)) {
        let proto = o
            .get(js_string!("prototype"), ctx)
            .map(|v| boa_to_v8(&v, ctx))
            .unwrap_or(JsValue::UNDEFINED);
        let desc = Object::new();
        let _ = Reflect::set(&desc, &v8_key("value"), &proto);
        let _ = Reflect::set(&desc, &v8_key("writable"), &JsValue::FALSE);
        let _ = Reflect::define_property(&target, &v8_key("prototype"), &desc);
    }
    if let Some(sup) = get_boa(boa_pin).and_then(|o| boa_fn_parent(&o, ctx)) {
        if sup.is_function() || sup.is_object() {
            let _ = Reflect::set_prototype_of(&target, sup.unchecked_ref());
        }
    }
    // No `target_handle_set` here: `make_boa_fn_trampoline` is this trampoline's only source
    // and it already registered it in OUR_V8 with the same pin, which `target_handle_get`
    // reads for a function target. The duplicate store was one `wmSet` per callback.
    Proxy::new(&target, &shared_fn_handler()).into()
}

// The V8 shell inherits from the immediate superclass, so V8 sees the real class chain
// (Object.getPrototypeOf(Child) === Parent) and statics inherit level by level.
#[cold]
#[inline(never)]
fn boa_fn_parent(o: &JsObject, ctx: &mut Context) -> Option<JsValue> {
    let fproto = ctx.intrinsics().constructors().function().prototype();
    let parent = o.prototype().clone()?;
    if JsObject::equals(o, &fproto) || JsObject::equals(&parent, &fproto) {
        return None;
    }
    // A superclass is callable. Async functions and generators inherit from a non-callable
    // intrinsic (%AsyncFunction.prototype%, ...) that must not become the shell's prototype,
    // or V8 would lose Function.prototype for them; past it, link only a bridged V8 ancestor.
    if !parent.is_callable() {
        return bridged_v8_ancestor(&parent, &fproto, ctx);
    }
    // Converting the parent converts its own parent first, so bound the recursion as the
    // other prototype walks in this file are bounded.
    let depth = FN_PARENT_DEPTH.with(Cell::get);
    if depth >= MAX_FN_PARENT_DEPTH {
        return None;
    }
    FN_PARENT_DEPTH.with(|d| d.set(depth + 1));
    let parent = boa_to_v8(&parent.into(), ctx);
    FN_PARENT_DEPTH.with(|d| d.set(depth));
    Some(parent)
}

fn bridged_v8_ancestor(from: &JsObject, fproto: &JsObject, ctx: &mut Context) -> Option<JsValue> {
    let mut cur = Some(from.clone());
    for _ in 0..MAX_FN_PARENT_DEPTH {
        let c = cur?;
        if JsObject::equals(&c, fproto) {
            return None;
        }
        if let Some(h) = bridged_v8_handle(&c, ctx) {
            return Some(get_v8(h));
        }
        cur = c.prototype().clone();
    }
    None
}

const MAX_FN_PARENT_DEPTH: u32 = 64;

thread_local! {
    static FN_PARENT_DEPTH: Cell<u32> = const { Cell::new(0) };
}

fn boa_object_to_v8_proxy(obj: JsObject) -> (JsValue, u64) {
    let is_array = obj.is_array();
    let handle = pin_boa(obj);
    let target: Object = if is_array {
        Array::new().unchecked_into()
    } else {
        Object::new()
    };
    target_handle_set(&target, handle);
    let proxy: JsValue = Proxy::new(&target, &shared_handler()).into();
    our_v8_register(&proxy, handle);
    (proxy, handle)
}

// Reuses the last Boa conversion only while the raw V8 value is SameValue-identical.
fn live_export_resolve(
    ns_handle: f64,
    raw_value_handle: u64,
    name: &JsString,
    cached_value: Option<BoaValue>,
    ctx: &mut Context,
) -> BoaValue {
    let ns = get_v8(ns_handle as u64);
    let key = boa_key_str_to_v8(name);
    let has_cached_value = cached_value.is_some();
    let (value, unchanged) = with_v8(ctx, || {
        let value = Reflect::get(&ns, &key).unwrap_or(JsValue::UNDEFINED);
        let unchanged = has_cached_value && Object::is(&value, &get_v8(raw_value_handle));
        (value, unchanged)
    });
    if unchanged {
        if let Some(cached) = cached_value {
            return cached;
        }
    }

    let converted = v8_to_boa(value.clone(), ctx);
    let updated = replace_v8_value(raw_value_handle, value);
    debug_assert!(updated, "live-export raw-value pin must outlive its marker");
    converted
}

pub(crate) fn install_global_bridge(ctx: &mut Context) {
    snapshot_boa_array_iter_methods(ctx);
    capture_symbol_builtins(ctx);
    boa_engine::module::set_live_resolve_hook(live_export_resolve);
    let _ = v8_intrinsics();
    let v8_global: JsValue = js_sys::global().into();
    let is_array = Array::is_array(&v8_global);
    let handle = pin(v8_global);
    let proxy = make_v8_proxy(handle, is_array, None, false, ctx);
    ctx.global_object().set_prototype(Some(proxy));
}

pub(crate) fn install_realm_bridge(v8_global: JsValue, ctx: &mut Context) -> u64 {
    snapshot_boa_array_iter_methods(ctx);
    let is_array = Array::is_array(&v8_global);
    let handle = pin(v8_global);
    let proxy = make_v8_proxy(handle, is_array, None, false, ctx);
    let global = ctx.global_object();
    global.set_prototype(Some(proxy));
    let _ = global.create_data_property_or_throw(js_string!("window"), global.clone(), ctx);
    let _ = global.create_data_property_or_throw(js_string!("self"), global.clone(), ctx);
    handle
}

const EXPORT_PLAN_HAS_ENV_PROPS: u32 = 16;

#[inline(never)]
fn write_exported_plan(plan: &ExportedSmallPlan, recv_handle: u64, ctx: &mut Context) -> bool {
    let prop_count = usize::from(plan.prop_count);
    if prop_count > MAX_EXPORT_PLAN_PROPS
        || prop_count > plan.prop_names.len()
        || usize::from(plan.const_count) > plan.constants.len()
        || usize::from(plan.step_count) > plan.steps.len()
        || usize::from(plan.str_count) > plan.str_consts.len()
    {
        return false;
    }
    let lease_prop_keys = plan.flags
        & (EXPORT_PLAN_MUTATES_STATE | EXPORT_PLAN_USES_THIS | EXPORT_PLAN_USES_ENV_OBJ)
        != 0;
    for i in 0..prop_count {
        let Some(name) = plan.prop_names[i].as_ref() else {
            return false;
        };
        let Some(key_id) = resolve_boa_key_id(name) else {
            return false;
        };
        plan_buf_put(PLAN_PROP_IDS_BASE + i, key_id);
        if lease_prop_keys {
            mark_leased_key(name);
        }
    }

    let mut flags = plan.flags;
    let mut env_handle: u64 = 0;
    let mut env_prop_count: u32 = 0;
    if let Some(ref env_obj) = plan.env_obj {
        let Some(handle) = resolve_or_weak_env_handle(env_obj, ctx) else {
            return false;
        };
        env_handle = handle;
        let object_proto = ctx.intrinsics().constructors().object().prototype();
        let proto_ok = env_obj
            .prototype()
            .is_none_or(|proto| JsObject::equals(&proto, &object_proto));
        if env_obj.is_ordinary() && proto_ok {
            let mut count = 0usize;
            if let Ok(keys) = env_obj.own_property_keys(ctx) {
                for key in keys {
                    if count >= PLAN_ENV_PROPS_MAX {
                        continue;
                    }
                    let PropertyKey::String(key_js) = &key else {
                        continue;
                    };
                    let Some(key_id) = resolve_boa_key_id(key_js) else {
                        continue;
                    };
                    let Some((_, _, _, writable, value)) = env_obj.ks_own_data_slot(&key) else {
                        continue;
                    };
                    let flag = if writable { 16 } else { 0 };
                    let Some((word1, word2, word3)) = encode_prehydrate_value(&value, flag) else {
                        continue;
                    };
                    let base = PLAN_ENV_PROPS_BASE + count * PLAN_ENV_PROP_STRIDE;
                    plan_buf_put(base, key_id);
                    plan_buf_put(base + 1, word1);
                    plan_buf_put(base + 2, word2);
                    plan_buf_put(base + 3, word3);
                    mark_leased_key(key_js);
                    count += 1;
                }
            }
            env_prop_count = count as u32;
        }
        if env_prop_count > 0 {
            flags |= EXPORT_PLAN_HAS_ENV_PROPS;
        }
    } else if plan.flags & EXPORT_PLAN_USES_THIS != 0 && recv_handle != 0 {
        if let Some(recv_obj) = get_boa(recv_handle) {
            if recv_obj.is_ordinary() && own_data_lease_eligible(&recv_obj, ctx) {
                let mut count = 0usize;
                for i in 0..prop_count {
                    if count >= PLAN_ENV_PROPS_MAX {
                        break;
                    }
                    let Some(key_js) = plan.prop_names[i].as_ref() else {
                        continue;
                    };
                    let pk = PropertyKey::from(key_js.clone());
                    let Some((_, _, _, writable, value)) = recv_obj.ks_own_data_slot(&pk) else {
                        continue;
                    };
                    let Some(key_id) = resolve_boa_key_id(key_js) else {
                        continue;
                    };
                    let flag = if writable { 16 } else { 0 };
                    let Some((word1, word2, word3)) = encode_prehydrate_value(&value, flag) else {
                        continue;
                    };
                    let base = PLAN_ENV_PROPS_BASE + count * PLAN_ENV_PROP_STRIDE;
                    plan_buf_put(base, key_id);
                    plan_buf_put(base + 1, word1);
                    plan_buf_put(base + 2, word2);
                    plan_buf_put(base + 3, word3);
                    mark_leased_key(key_js);
                    count += 1;
                }
                if count > 0 {
                    env_handle = recv_handle;
                    env_prop_count = count as u32;
                    flags |= EXPORT_PLAN_HAS_ENV_PROPS;
                }
            }
        }
    }

    if !write_plan_consts_steps_strs(plan) {
        return false;
    }
    finish_exported_plan(plan, flags, env_handle, env_prop_count, ctx);
    true
}

#[inline]
fn write_plan_consts_steps_strs(plan: &ExportedSmallPlan) -> bool {
    let const_count = usize::from(plan.const_count);
    for i in 0..const_count {
        plan_buf_put(PLAN_CONSTS_BASE + i, plan.constants[i] as u32);
    }
    let step_count = usize::from(plan.step_count);
    for i in 0..step_count {
        plan_buf_put(PLAN_STEPS_BASE + i, plan.steps[i]);
    }
    let str_count = usize::from(plan.str_count);
    for i in 0..str_count {
        let Some(s) = plan.str_consts[i].as_ref() else {
            return false;
        };
        let str_ref = s.as_str();
        let Some(bytes) = str_ref.as_latin1() else {
            return false;
        };
        if !bytes.is_ascii() || bytes.len() > PLAN_STR_CONST_MAX_BYTES {
            return false;
        }
        let base = PLAN_STR_CONSTS_BASE + i * PLAN_STR_CONST_STRIDE;
        plan_buf_put(base, bytes.len() as u32);
        for w in 0..bytes.len().div_ceil(4) {
            let off = w * 4;
            let b0 = bytes.get(off).copied().unwrap_or(0);
            let b1 = bytes.get(off + 1).copied().unwrap_or(0);
            let b2 = bytes.get(off + 2).copied().unwrap_or(0);
            let b3 = bytes.get(off + 3).copied().unwrap_or(0);
            plan_buf_put(base + 1 + w, u32::from_le_bytes([b0, b1, b2, b3]));
        }
    }
    true
}

fn finish_exported_plan(
    plan: &ExportedSmallPlan,
    flags: u32,
    env_handle: u64,
    env_prop_count: u32,
    ctx: &mut Context,
) {
    let _ = BRIDGE_PLAN_BUF[PLAN_WORD_EPOCH].compare_exchange(
        0,
        1,
        Ordering::Relaxed,
        Ordering::Relaxed,
    );
    if plan.flags & EXPORT_PLAN_USES_MATH != 0 {
        HAS_EXPORTED_MATH_PLAN.with(|c| c.set(true));
        plan_buf_put(
            PLAN_WORD_MATH_OK,
            u32::from(boa_engine::vm::ks_math_imul_pristine(ctx)),
        );
    }

    plan_buf_put(PLAN_WORD_FLAGS, flags);
    plan_buf_put(
        PLAN_WORD_COUNTS,
        u32::from(plan.reg_count)
            | (u32::from(plan.step_count) << 8)
            | (u32::from(plan.prop_count) << 16)
            | (u32::from(plan.str_count) << 24),
    );
    plan_buf_put(PLAN_WORD_CONST_COUNT, u32::from(plan.const_count));
    plan_buf_put(PLAN_WORD_ENV_LO, env_handle as u32);
    plan_buf_put(PLAN_WORD_ENV_HI, (env_handle >> 32) as u32);
    plan_buf_put(PLAN_WORD_ENV_PROP_COUNT, env_prop_count);
}

pub(crate) fn bridge_export_fn_plan(fn_handle: f64, recv_handle: f64) -> u32 {
    with_context_keep_lease(|ctx| {
        let Some(o) = get_boa(fn_handle as u64) else {
            return 0;
        };
        let Some(plan) = o.ks_export_small_scalar_plan(ctx) else {
            return 0;
        };
        u32::from(write_exported_plan(&plan, recv_handle as u64, ctx))
    })
    .unwrap_or(0)
}

pub(crate) fn bridge_export_ctor_plan(ctor_handle: f64) -> u32 {
    with_context_keep_lease(|ctx| {
        let Some(ctor) = get_boa(ctor_handle as u64) else {
            return 0;
        };
        let Some(plan) = ctor.ks_export_small_ctor_plan(ctx) else {
            return 0;
        };
        if plan.flags & EXPORT_PLAN_IS_CLASS_CTOR == 0 {
            return 0;
        }
        let Some(proto_obj) = plan.env_obj.as_ref() else {
            return 0;
        };
        let prop_count = usize::from(plan.prop_count);
        if prop_count > MAX_EXPORT_PLAN_PROPS
            || prop_count > plan.prop_names.len()
            || usize::from(plan.const_count) > plan.constants.len()
            || usize::from(plan.step_count) > plan.steps.len()
            || usize::from(plan.str_count) > plan.str_consts.len()
        {
            return 0;
        }
        for i in 0..prop_count {
            let Some(name) = plan.prop_names[i].as_ref() else {
                return 0;
            };
            let Some(key_id) = resolve_boa_key_id(name) else {
                return 0;
            };
            plan_buf_put(PLAN_PROP_IDS_BASE + i, key_id);
            mark_leased_key(name);
        }
        if !write_plan_consts_steps_strs(&plan) {
            return 0;
        }
        let proto_slot = match boa_v8_slot_pin(proto_obj, ctx) {
            Some((slot, _)) => slot,
            None => boa_to_v8_object_with_slot(proto_obj, ctx).1,
        };
        let mut method_count = 0usize;
        if let Ok(keys) = proto_obj.own_property_keys(ctx) {
            for key in keys {
                if method_count >= PLAN_ENV_PROPS_MAX {
                    break;
                }
                let PropertyKey::String(key_js) = &key else {
                    continue;
                };
                if key_js == &js_string!("constructor") {
                    continue;
                }
                let Some((_, _, _, _, val)) = proto_obj.ks_own_data_slot(&key) else {
                    continue;
                };
                let Some(fn_obj) = val.as_object() else {
                    continue;
                };
                if !fn_obj.is_callable()
                    || fn_obj.is_constructor()
                    || fn_obj.is::<BoaProxy>()
                    || bridged_v8_handle(&fn_obj, ctx).is_some()
                {
                    continue;
                }
                let name_matches = NAME_PK
                    .with(|k| {
                        own_data_with(&fn_obj, k, |v| v.as_string().is_some_and(|s| s == *key_js))
                    })
                    .unwrap_or(false);
                if !name_matches {
                    continue;
                }
                let Some(key_id) = resolve_boa_key_id(key_js) else {
                    continue;
                };
                let fn_handle = pin_method_fn(&fn_obj);
                let base = PLAN_ENV_PROPS_BASE + method_count * PLAN_ENV_PROP_STRIDE;
                plan_buf_put(base, key_id);
                plan_buf_put(base + 1, 7);
                plan_buf_put(base + 2, fn_handle as u32);
                plan_buf_put(base + 3, (fn_handle >> 32) as u32);
                mark_leased_key(key_js);
                method_count += 1;
            }
        }
        let flags = plan.flags
            | if method_count > 0 {
                EXPORT_PLAN_HAS_ENV_PROPS
            } else {
                0
            };
        finish_exported_plan(&plan, flags, proto_slot, method_count as u32, ctx);
        1
    })
    .unwrap_or(0)
}

pub(crate) fn bridge_materialize_ctor(ctor_handle: f64) -> f64 {
    with_context_keep_lease(|ctx| {
        let Some(ctor) = get_boa(ctor_handle as u64) else {
            return 0.0;
        };
        let proto_key = js_string!("prototype");
        let proto = ctor
            .ks_own_data_slot(&PropertyKey::from(proto_key.clone()))
            .and_then(|(_, _, _, _, v)| v.as_object())
            .or_else(|| ctor.get(proto_key, ctx).ok().and_then(|v| v.as_object()))
            .unwrap_or_else(|| ctx.intrinsics().constructors().object().prototype());
        let obj = {
            let mut init =
                ObjectInitializer::with_native_data_and_proto(OrdinaryObject, proto, ctx);
            init.build()
        };
        let handle = pin_boa(obj.clone());
        let slot = boa_v8_push(JsValue::UNDEFINED);
        boa_v8_stamp(&obj, slot);
        BOA_V8_PIN.with(|m| m.borrow_mut().insert(slot, handle));
        PIN_WRAPPER.with(|m| m.borrow_mut().insert(handle, PinWrapper::Slot(slot)));
        CC.with(|s| s.borrow_mut().wrapper_gen += 1);
        BRIDGE_RET_META[2].store(slot as u32, Ordering::Relaxed);
        BRIDGE_RET_META[3].store((slot >> 32) as u32, Ordering::Relaxed);
        handle as f64
    })
    .unwrap_or(0.0)
}

// Only own accessors match the clean getter/setter path that skips generic lookup.
fn plan_accessor_object(
    o: &JsObject,
    key_id: u32,
    is_setter: u32,
    ctx: &mut Context,
) -> Option<JsObject> {
    if let Some(entry) = prop_ic_lookup(o, key_id) {
        if entry.attrs & PROP_ATTR_ACCESSOR != 0 && entry.slot != PROP_IC_ACCESSOR_SLOT {
            if let Some((getter, setter)) =
                o.ks_ic_accessor_get(entry.shape_addr, entry.shape_ver, entry.slot)
            {
                let val = if is_setter == 0 { getter } else { setter };
                return val.as_object();
            }
        }
    }
    let desc = own_desc_by_key_id(o, key_id, &JsValue::UNDEFINED, ctx)?;
    if !desc.is_accessor_descriptor() {
        return None;
    }
    let val = if is_setter == 0 {
        desc.get()
    } else {
        desc.set()
    };
    val.and_then(|v| v.as_object())
}

pub(crate) fn bridge_export_acc_plan(target_handle: f64, key_id: u32, is_setter: u32) -> u32 {
    with_context_keep_lease(|ctx| {
        let Some(o) = get_boa(target_handle as u64) else {
            return 0;
        };
        let Some(acc_obj) = plan_accessor_object(&o, key_id, is_setter, ctx) else {
            return 0;
        };
        let Some(plan) = acc_obj.ks_export_small_scalar_plan(ctx) else {
            return 0;
        };
        u32::from(write_exported_plan(&plan, 0, ctx))
    })
    .unwrap_or(0)
}
