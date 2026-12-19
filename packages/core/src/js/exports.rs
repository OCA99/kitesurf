// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Wasm exports for the Boa bridge, synchronous eval, and the DOM fast path.

use wasm_bindgen::prelude::*;

use crate::DomHandle;

#[wasm_bindgen]
pub async fn ks_spike_await(promise: js_sys::Promise) -> Result<JsValue, JsValue> {
    let v = wasm_bindgen_futures::JsFuture::from(promise).await?;
    let n = v.as_f64().unwrap_or(f64::NAN);
    Ok(JsValue::from_f64(n + 1.0))
}

/// What compiled code retains, by form: the counters boa keeps behind the code store. Pairs
/// are already camelCase, so they land in `bridge.boaCode` as they are.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn ks_code_stats() -> String {
    let mut out = String::with_capacity(512);
    out.push('{');
    for (i, (name, value)) in boa_engine::ks_code_stats().iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = core::fmt::Write::write_fmt(&mut out, format_args!("\"{name}\":{value}"));
    }
    out.push('}');
    out
}

/// What the counting allocator has seen: live bytes, the swap budget and the rounds it forced.
/// Reported beside the bridge's gauges, since a page's wasm memory is what the swap acts on.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn ks_swap_alloc_stats() -> String {
    crate::swap_alloc::stats_json()
}

/// Resets only the diagnostic allocator peak window; the lifetime high-water remains available.
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn ks_swap_alloc_reset_peak_window() {
    crate::swap_alloc::reset_peak_window();
}

#[wasm_bindgen]
pub fn ks_bridge_pins() -> String {
    let (v8, boa, wrappers, rel_v8, rel_boa) = super::boa_bridge::bridge_pin_stats();
    let (heap, threshold) = boa_engine::gc::heap_stats();
    let (interner_len, interner_reclaims, pending_mods, queue_idle) =
        super::boa_eval::interner_stats();
    let (reentry, reentry_max, unchaperoned) = super::boa_bridge::reentry_depth();
    let weak_boa = super::boa_bridge::weak_boa_live();
    // Pump gauges: a fetch whose `.then` never runs shows up here as
    // futures>0 with bgProgress flat (see boa_eval::pump_stats).
    let p = super::boa_eval::pump_stats();
    format!(
        "{{\"v8Pins\":{v8},\"boaPins\":{boa},\"wrappers\":{wrappers},\"weakBoa\":{weak_boa},\"releasedV8\":{rel_v8},\"releasedBoa\":{rel_boa},\"boaHeapBytes\":{heap},\"boaGcThreshold\":{threshold},\"internerLen\":{interner_len},\"internerReclaims\":{interner_reclaims},\"internerPendingMods\":{pending_mods},\"internerQueueIdle\":{queue_idle},\"ctxReentryDepth\":{reentry},\"ctxReentryMax\":{reentry_max},\"ctxUnchaperoned\":{unchaperoned},\"pumpPromiseJobs\":{},\"pumpFutures\":{},\"pumpDrainBusy\":{},\"pumpTicketWaiters\":{},\"bgTicks\":{},\"bgProgress\":{},\"bgLastTickMs\":{},\"healedAtEntry\":{}}}",
        p.promise_jobs,
        p.futures,
        p.drain_busy,
        p.ticket_waiters,
        p.bg_ticks,
        p.bg_progress,
        p.bg_last_tick_ms,
        super::boa_bridge::healed_at_entry(),
    )
}

/// Runs one epoch of the cross-heap cycle collector and returns its wall time in ms. With
/// `idle_skip`, an epoch whose inputs are unchanged is skipped and returns 0.
#[wasm_bindgen]
pub fn ks_cycle_collect(idle_skip: bool) -> f64 {
    super::boa_bridge::cycle_collect(idle_skip)
}

#[wasm_bindgen]
pub fn ks_cycle_stats() -> String {
    super::boa_bridge::cycle_stats()
}

#[wasm_bindgen]
pub fn ks_is_bridged(v: JsValue) -> bool {
    super::boa_bridge::is_our_wrapper(&v)
}

// Installed once at startup by page-script; the bridge falls back to building
// descriptors field by field when they are absent (the parent engine's instance).
#[wasm_bindgen]
pub fn ks_bridge_install_desc_helpers(data: js_sys::Function, accessor: js_sys::Function) {
    super::boa_bridge::install_desc_helpers(data, accessor);
}

// A boa-backed buffer source's bytes as a V8 Uint8Array, or undefined when the
// value is not one: jsg natives reject our proxies (TextDecoder.decode).
#[wasm_bindgen]
pub fn ks_bridge_buffer_bytes(v: JsValue) -> JsValue {
    super::boa_bridge::boa_buffer_bytes(&v).map_or(JsValue::UNDEFINED, Into::into)
}

// Captures pristine V8 realm intrinsics before page scripts run so Boa can boot lazily.
#[wasm_bindgen]
pub fn ks_snapshot_v8_intrinsics() {
    super::boa_bridge::snapshot_v8_intrinsics();
}

// O(1) clone-shim gate: a page that never minted a wrapper skips the
// O(graph) pre-scan on every structuredClone outright.
#[wasm_bindgen]
pub fn ks_bridge_ever_minted() -> bool {
    super::boa_bridge::ever_minted()
}

#[wasm_bindgen]
pub fn ks_bridge_take_ret() -> JsValue {
    super::boa_bridge::bridge_take_ret()
}

/// Byte offset of the four-word bidirectional return side channel, read once by the glue.
#[wasm_bindgen]
pub fn ks_bridge_ret_meta_ptr() -> usize {
    super::boa_bridge::bridge_ret_meta_ptr()
}

/// Byte offset of the bounded string-transfer buffer.
#[wasm_bindgen]
pub fn ks_bridge_str_buf_ptr() -> usize {
    super::boa_bridge::bridge_str_buf_ptr()
}

/// Byte offset of the batched enumerable-key buffer, read once by the glue.
#[wasm_bindgen]
pub fn ks_bridge_key_buf_ptr() -> usize {
    super::boa_bridge::bridge_key_buf_ptr()
}

/// Byte offset of the bounded Boa->V8 index lease buffer.
#[wasm_bindgen]
pub fn ks_bridge_idx_scratch_ptr() -> usize {
    super::index_lease::buf_ptr()
}

/// Byte offset of the bounded V8->Boa numeric index lease buffer.
#[wasm_bindgen]
pub fn ks_bridge_shim_idx_ptr() -> usize {
    super::boa_bridge::bridge_shim_idx_buf_ptr()
}

/// Snapshot a Boa TypedArray or dense Array into the index lease buffer.
#[wasm_bindgen]
pub fn ks_bridge_shim_index_snapshot(handle: f64) -> f64 {
    super::boa_bridge::bridge_shim_index_snapshot(handle)
}

/// Write back a leased Boa TypedArray or dense Array from the index lease buffer.
#[wasm_bindgen]
pub fn ks_bridge_shim_index_flush(handle: f64, kind: u32, len: u32) -> u32 {
    super::boa_bridge::bridge_shim_index_flush(handle, kind, len)
}

/// Byte offset of the bounded argument pre-hydration buffer, read once by the glue.
#[wasm_bindgen]
pub fn ks_bridge_prehydrate_ptr() -> usize {
    super::boa_bridge::bridge_prehydrate_ptr()
}

/// Byte offset of the exported SmallScalarPlan descriptor buffer, read once by the glue.
#[wasm_bindgen]
pub fn ks_bridge_plan_buf_ptr() -> usize {
    super::boa_bridge::bridge_plan_buf_ptr()
}

/// Export a verified SmallScalarPlan for a bridged Boa function into the plan buffer.
#[wasm_bindgen]
pub fn ks_bridge_export_fn_plan(fn_handle: f64, recv_handle: f64) -> u32 {
    super::boa_bridge::bridge_export_fn_plan(fn_handle, recv_handle)
}

/// Export a verified constructor plan for a bridged Boa class constructor.
#[wasm_bindgen]
pub fn ks_bridge_export_ctor_plan(ctor_handle: f64) -> u32 {
    super::boa_bridge::bridge_export_ctor_plan(ctor_handle)
}

/// Materialize a fresh Boa instance with the bridged constructor's prototype.
#[wasm_bindgen]
pub fn ks_bridge_materialize_ctor(ctor_handle: f64) -> f64 {
    super::boa_bridge::bridge_materialize_ctor(ctor_handle)
}

/// Register a newly interned JS bridge key id from an existing Boa key id.
#[wasm_bindgen]
pub fn ks_bridge_register_boa_key(js_key_id: u32, boa_key_id: u32) {
    super::boa_bridge::bridge_register_boa_key(js_key_id, boa_key_id);
}

/// Export a verified SmallScalarPlan for a bridged Boa object's own accessor into the plan buffer.
#[wasm_bindgen]
pub fn ks_bridge_export_acc_plan(target_handle: f64, key_id: u32, is_setter: u32) -> u32 {
    super::boa_bridge::bridge_export_acc_plan(target_handle, key_id, is_setter)
}

/// Byte offset of the bounded Boa->V8 construct pre-lease pack buffer.
#[wasm_bindgen]
pub fn ks_bridge_construct_pack_ptr() -> usize {
    super::boa_bridge::bridge_construct_pack_ptr()
}

/// Interns a `for..in` snapshot key from the string buffer, returning its bridge key id.
#[wasm_bindgen]
pub fn ks_bridge_enum_key_intern(len_flag: u32) -> u32 {
    super::boa_bridge::bridge_intern_enum_key(len_flag)
}

#[wasm_bindgen]
pub fn ks_bridge_shim_get(
    handle: f64,
    key_id: u32,
    flags: u32,
    key: JsValue,
    target: JsValue,
    recv: JsValue,
) -> f64 {
    super::boa_bridge::bridge_shim_get(handle, key_id, flags, key, target, recv)
}

#[wasm_bindgen]
pub fn ks_bridge_shim_get_id(handle: f64, key_id: u32) -> f64 {
    super::boa_bridge::bridge_shim_get_id(handle, key_id)
}

#[wasm_bindgen]
pub fn ks_bridge_shim_set(
    handle: f64,
    key_id: u32,
    flags: u32,
    val_num: f64,
    val_v8: JsValue,
    key: JsValue,
    target: JsValue,
    recv: JsValue,
) -> bool {
    super::boa_bridge::bridge_shim_set(handle, key_id, flags, val_num, val_v8, key, target, recv)
}

#[wasm_bindgen]
pub fn ks_bridge_shim_set_id(handle: f64, key_id: u32, val_tag: u32, val_num: f64) -> u32 {
    super::boa_bridge::bridge_shim_set_id(handle, key_id, val_tag, val_num)
}

#[wasm_bindgen]
pub fn ks_bridge_shim_set_num_id(handle: f64, key_id: u32, val_num: f64) -> u32 {
    super::boa_bridge::bridge_shim_set_num_id(handle, key_id, val_num)
}

#[wasm_bindgen]
pub fn ks_bridge_set_id_str_id(handle: f64, key_id: u32, str_id: u32) -> u32 {
    super::boa_bridge::bridge_set_id_str_id(handle, key_id, str_id)
}

#[wasm_bindgen]
pub fn ks_bridge_set_id_str_buf(handle: f64, key_id: u32, len_flag: u32) -> u32 {
    super::boa_bridge::bridge_set_id_str_buf(handle, key_id, len_flag)
}

#[wasm_bindgen]
pub fn ks_bridge_shim_set_str_buf_id(handle: f64, key_id: u32, len_flag: u32) -> u32 {
    super::boa_bridge::bridge_set_id_str_buf(handle, key_id, len_flag)
}

#[wasm_bindgen]
pub fn ks_bridge_shim_has(
    handle: f64,
    key_id: u32,
    flags: u32,
    key: JsValue,
    target: JsValue,
) -> bool {
    super::boa_bridge::bridge_shim_has(handle, key_id, flags, key, target)
}

#[wasm_bindgen]
pub fn ks_bridge_shim_own_keys(target: JsValue) -> JsValue {
    super::boa_bridge::bridge_shim_own_keys(target)
}

#[wasm_bindgen]
pub fn ks_bridge_shim_gopd(target: JsValue, key: JsValue) -> JsValue {
    super::boa_bridge::bridge_shim_gopd(target, key)
}

#[wasm_bindgen]
pub fn ks_bridge_shim_get_proto(target: JsValue) -> JsValue {
    super::boa_bridge::bridge_shim_get_proto(target)
}

#[wasm_bindgen]
pub fn ks_bridge_call0(
    handle: f64,
    this_tag: u32,
    this_num: f64,
    this_v8: JsValue,
) -> Result<f64, JsValue> {
    super::boa_bridge::bridge_call0(handle, this_tag, this_num, this_v8)
}

#[wasm_bindgen]
pub fn ks_bridge_call1(
    handle: f64,
    tags: u32,
    this_num: f64,
    this_v8: JsValue,
    a0_num: f64,
    a0: JsValue,
) -> Result<f64, JsValue> {
    super::boa_bridge::bridge_call1(handle, tags, this_num, this_v8, a0_num, a0)
}

#[wasm_bindgen]
pub fn ks_bridge_call2(
    handle: f64,
    tags: u32,
    this_num: f64,
    this_v8: JsValue,
    a0_num: f64,
    a0: JsValue,
    a1_num: f64,
    a1: JsValue,
) -> Result<f64, JsValue> {
    super::boa_bridge::bridge_call2(handle, tags, this_num, this_v8, a0_num, a0, a1_num, a1)
}

#[wasm_bindgen]
pub fn ks_bridge_call3(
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
    super::boa_bridge::bridge_call3(
        handle, tags, this_num, this_v8, a0_num, a0, a1_num, a1, a2_num, a2,
    )
}

#[wasm_bindgen]
pub fn ks_bridge_call_s0(handle: f64, this_tag: u32, this_num: f64) -> f64 {
    super::boa_bridge::bridge_call_s0(handle, this_tag, this_num)
}

#[wasm_bindgen]
pub fn ks_bridge_call_s1(handle: f64, tags: u32, this_num: f64, a0_num: f64) -> f64 {
    super::boa_bridge::bridge_call_s1(handle, tags, this_num, a0_num)
}

#[wasm_bindgen]
pub fn ks_bridge_call_s2(handle: f64, tags: u32, this_num: f64, a0_num: f64, a1_num: f64) -> f64 {
    super::boa_bridge::bridge_call_s2(handle, tags, this_num, a0_num, a1_num)
}

#[wasm_bindgen]
pub fn ks_bridge_call_s3(
    handle: f64,
    tags: u32,
    this_num: f64,
    a0_num: f64,
    a1_num: f64,
    a2_num: f64,
) -> f64 {
    super::boa_bridge::bridge_call_s3(handle, tags, this_num, a0_num, a1_num, a2_num)
}

#[wasm_bindgen]
pub fn ks_bridge_call_s4(
    handle: f64,
    tags: u32,
    this_num: f64,
    a0: f64,
    a1: f64,
    a2: f64,
    a3: f64,
) -> f64 {
    super::boa_bridge::bridge_call_s4(handle, tags, this_num, a0, a1, a2, a3)
}

#[wasm_bindgen]
pub fn ks_bridge_call_s5(
    handle: f64,
    tags: u32,
    this_num: f64,
    a0: f64,
    a1: f64,
    a2: f64,
    a3: f64,
    a4: f64,
) -> f64 {
    super::boa_bridge::bridge_call_s5(handle, tags, this_num, a0, a1, a2, a3, a4)
}

#[wasm_bindgen]
pub fn ks_bridge_construct_s0(handle: f64) -> f64 {
    super::boa_bridge::bridge_construct_s0(handle)
}

#[wasm_bindgen]
pub fn ks_bridge_construct_s1(handle: f64, tags: u32, a0: f64) -> f64 {
    super::boa_bridge::bridge_construct_s1(handle, tags, a0)
}

#[wasm_bindgen]
pub fn ks_bridge_construct_s2(handle: f64, tags: u32, a0: f64, a1: f64) -> f64 {
    super::boa_bridge::bridge_construct_s2(handle, tags, a0, a1)
}

#[wasm_bindgen]
pub fn ks_bridge_construct_s3(handle: f64, tags: u32, a0: f64, a1: f64, a2: f64) -> f64 {
    super::boa_bridge::bridge_construct_s3(handle, tags, a0, a1, a2)
}

#[wasm_bindgen]
pub fn ks_bridge_call_var(
    handle: f64,
    this_v8: JsValue,
    args_v8: JsValue,
) -> Result<JsValue, JsValue> {
    super::boa_bridge::bridge_call_var(handle, this_v8, args_v8)
}

#[wasm_bindgen]
pub fn ks_bridge_construct_var(handle: f64, args_v8: JsValue) -> Result<JsValue, JsValue> {
    super::boa_bridge::bridge_construct_var(handle, args_v8)
}

#[wasm_bindgen]
pub fn ks_bridge_method0(
    fn_handle: f64,
    recv_handle: f64,
    this_tag: u32,
    this_num: f64,
    this_v8: JsValue,
) -> Result<f64, JsValue> {
    super::boa_bridge::bridge_method0(fn_handle, recv_handle, this_tag, this_num, this_v8)
}

#[wasm_bindgen]
pub fn ks_bridge_method1(
    fn_handle: f64,
    recv_handle: f64,
    tags: u32,
    this_num: f64,
    this_v8: JsValue,
    a0_num: f64,
    a0: JsValue,
) -> Result<f64, JsValue> {
    super::boa_bridge::bridge_method1(fn_handle, recv_handle, tags, this_num, this_v8, a0_num, a0)
}

#[wasm_bindgen]
pub fn ks_bridge_method2(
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
    super::boa_bridge::bridge_method2(
        fn_handle,
        recv_handle,
        tags,
        this_num,
        this_v8,
        a0_num,
        a0,
        a1_num,
        a1,
    )
}

#[wasm_bindgen]
pub fn ks_bridge_method3(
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
    super::boa_bridge::bridge_method3(
        fn_handle,
        recv_handle,
        tags,
        this_num,
        this_v8,
        a0_num,
        a0,
        a1_num,
        a1,
        a2_num,
        a2,
    )
}

#[wasm_bindgen]
pub fn ks_bridge_method_s0(fn_handle: f64, recv_handle: f64, this_tag: u32, this_num: f64) -> f64 {
    super::boa_bridge::bridge_method_s0(fn_handle, recv_handle, this_tag, this_num)
}

#[wasm_bindgen]
pub fn ks_bridge_method_s1(
    fn_handle: f64,
    recv_handle: f64,
    tags: u32,
    this_num: f64,
    a0_num: f64,
) -> f64 {
    super::boa_bridge::bridge_method_s1(fn_handle, recv_handle, tags, this_num, a0_num)
}

#[wasm_bindgen]
pub fn ks_bridge_method_s2(
    fn_handle: f64,
    recv_handle: f64,
    tags: u32,
    this_num: f64,
    a0_num: f64,
    a1_num: f64,
) -> f64 {
    super::boa_bridge::bridge_method_s2(fn_handle, recv_handle, tags, this_num, a0_num, a1_num)
}

#[wasm_bindgen]
pub fn ks_bridge_method_s3(
    fn_handle: f64,
    recv_handle: f64,
    tags: u32,
    this_num: f64,
    a0_num: f64,
    a1_num: f64,
    a2_num: f64,
) -> f64 {
    super::boa_bridge::bridge_method_s3(
        fn_handle,
        recv_handle,
        tags,
        this_num,
        a0_num,
        a1_num,
        a2_num,
    )
}

#[wasm_bindgen]
pub fn ks_bridge_method_var(
    fn_handle: f64,
    recv_handle: f64,
    args_v8: JsValue,
    this_v8: JsValue,
) -> Result<JsValue, JsValue> {
    super::boa_bridge::bridge_method_var(fn_handle, recv_handle, args_v8, this_v8)
}

#[wasm_bindgen]
pub fn ks_boa_force_collect() -> String {
    let before = boa_engine::gc::heap_stats();
    boa_engine::gc::force_collect();
    super::boa_bridge::drain_v8_release_queue();
    let after = boa_engine::gc::heap_stats();
    format!(
        "{{\"beforeBytes\":{},\"afterBytes\":{},\"threshold\":{}}}",
        before.0, after.0, after.1
    )
}

/// The literal `importScripts` URLs of a classic worker script, for the engine to prefetch.
#[wasm_bindgen]
pub fn ks_import_scripts_literals(src: &str) -> Vec<String> {
    crate::js::import_scripts::import_scripts_literals(src)
}

#[wasm_bindgen]
pub fn ks_eval_sync(src: &str) -> String {
    super::boa_eval::eval_sync_source(src)
}

#[wasm_bindgen]
impl DomHandle {
    #[wasm_bindgen(js_name = "fastpathBind")]
    pub fn fastpath_bind(
        &self,
        brand: js_sys::Function,
        revalidate: js_sys::Function,
        wrapper: js_sys::Function,
        peek: Option<js_sys::Function>,
        node_list: Option<js_sys::Function>,
    ) {
        super::dom_fastpath::bind(
            std::rc::Rc::downgrade(&self.doc),
            std::rc::Rc::downgrade(&self.node_handles),
            brand,
            revalidate,
            wrapper,
            peek,
            node_list,
        );
    }

    #[wasm_bindgen(js_name = "fastpathMarkSpecial")]
    pub fn fastpath_mark_special(&self, node_id: u32) {
        super::dom_fastpath::mark_special(node_id);
    }

    #[wasm_bindgen(js_name = "fastpathStats")]
    pub fn fastpath_stats(&self) -> String {
        super::dom_fastpath::stats_json()
    }
}
