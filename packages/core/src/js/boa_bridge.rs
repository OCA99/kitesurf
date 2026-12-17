// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Bridges Boa values, callbacks, and promise jobs to the V8-backed page isolate.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::str;

use boa_engine::{
    builtins::{
        object::OrdinaryObject,
        promise::ResolvingFunctions,
        proxy::{HostProxyTraps, Proxy as BoaProxy},
    },
    job::{Job, NativeAsyncJob, PromiseJob},
    js_string,
    native_function::{NativeFunction, NativeFunctionPointer},
    object::{
        builtins::{JsArray, JsFunction, JsPromise},
        FunctionObjectBuilder, JsObject, JsPrototype,
    },
    property::{PropertyDescriptor, PropertyKey},
    string::{JsStr, JsStrVariant, Latin1JsStringBuilder, Utf16JsStringBuilder},
    value::JsVariant,
    Context, JsError, JsNativeError, JsResult, JsString, JsSymbol, JsValue as BoaValue,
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

thread_local! {
    static CTX: Cell<*mut Context> = const { Cell::new(std::ptr::null_mut()) };
}

pub(crate) struct CtxPtrGuard(*mut Context, u64);

impl Drop for CtxPtrGuard {
    fn drop(&mut self) {
        CTX.with(|c| c.set(self.0));
        PUB_DEPTH.with(|d| d.set(self.1));
    }
}

pub(crate) fn set_context_ptr(ptr: *mut Context) -> CtxPtrGuard {
    let prev = CTX.with(|c| c.replace(ptr));
    let prev_pub = PUB_DEPTH.with(|d| d.replace(d.get() + 1));
    CtxPtrGuard(prev, prev_pub)
}

pub(crate) fn set_baseline_context_ptr(ptr: *mut Context) {
    CTX.with(|c| c.set(ptr));
}

pub(crate) fn context_ptr() -> *mut Context {
    CTX.with(|c| c.get())
}

pub(crate) fn with_context<R>(f: impl FnOnce(&mut Context) -> R) -> Option<R> {
    let ptr = CTX.with(|c| c.get());
    if ptr.is_null() {
        return None;
    }
    crate::js::dom_fastpath::arm_v8_ran();
    let _depth = DepthGuard::enter();
    // A nested entry without a new publication means a V8 call skipped
    // `with_v8`, which would alias a live `&mut Context`.
    if REENTRY_DEPTH.with(Cell::get) > 1 && PUB_DEPTH.with(Cell::get) == FRAME_PUB.with(Cell::get) {
        UNCHAPERONED.with(|u| u.set(u.get() + 1));
    }
    let ctx: &mut Context =
        // SAFETY: single-threaded wasm, and CTX always holds a pointer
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
        // Result: reads of CTX only ever see a pointer derived from the
        // innermost live reference, so every `&mut Context` on the
        // stack is an ancestor of the ones below it. Properly nested
        // reborrows, and `noalias` on each of them holds.
        unsafe { &mut *ptr };
    let _pubd = set_context_ptr(ctx as *mut Context);
    let _frame = FramePubGuard::own();
    Some(f(ctx))
}

pub(crate) fn with_v8<R>(ctx: &mut Context, f: impl FnOnce() -> R) -> R {
    let _g = set_context_ptr(ctx as *mut Context);
    let r = f();
    crate::js::dom_fastpath::arm_v8_ran();
    r
}

pub(crate) fn with_v8_quiet<R>(ctx: &mut Context, f: impl FnOnce() -> R) -> R {
    let _g = set_context_ptr(ctx as *mut Context);
    f()
}

// Tracks live Context borrows; Drop restores the depth during unwind.
// `heal_at_entry` only reclaims residual values on the outermost entry.
thread_local! {
    static REENTRY_DEPTH: Cell<u32> = const { Cell::new(0) };
    static REENTRY_MAX: Cell<u32> = const { Cell::new(0) };
    static PUB_DEPTH: Cell<u64> = const { Cell::new(0) };
    static FRAME_PUB: Cell<u64> = const { Cell::new(0) };
    static UNCHAPERONED: Cell<u64> = const { Cell::new(0) };
}

struct FramePubGuard(u64);

impl FramePubGuard {
    fn own() -> Self {
        FramePubGuard(FRAME_PUB.with(|f| f.replace(PUB_DEPTH.with(Cell::get))))
    }
}

impl Drop for FramePubGuard {
    fn drop(&mut self) {
        FRAME_PUB.with(|f| f.set(self.0));
    }
}

pub(crate) struct DepthGuard;

impl DepthGuard {
    pub(crate) fn enter() -> Self {
        let d = REENTRY_DEPTH.with(|d| {
            d.set(d.get() + 1);
            d.get()
        });
        REENTRY_MAX.with(|m| {
            if d > m.get() {
                m.set(d);
            }
        });
        DepthGuard
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        REENTRY_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

pub(crate) fn reentry_depth() -> (u32, u32, u64) {
    (
        REENTRY_DEPTH.with(Cell::get),
        REENTRY_MAX.with(Cell::get),
        UNCHAPERONED.with(Cell::get),
    )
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

fn weak_available() -> bool {
    with_weak_rt(|_| ()).is_some()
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

// Runs as its own V8 job, never inside a synchronous bridge call, so
// the slab borrows here can't collide with an in-flight crossing.
fn finalize_held(held: JsValue) {
    drain_v8_releases();
    let arr: &Array = held.unchecked_ref();
    let boa_pin = arr.get(0).as_f64().unwrap_or(-1.0);
    let slot = arr.get(1).as_f64().unwrap_or(-1.0);
    if boa_pin >= 0.0 {
        let pin = boa_pin as u64;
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
    if slot >= 0.0 {
        BOA_V8.with(|t| {
            t.borrow_mut().release(slot as u64);
        });
    }
}

// A V8 pin releases when Boa collects its proxy. Drop only queues the handle
// because JS cannot run during a GC sweep; the next bridge entry drains it.
thread_local! {
    static V8_RELEASE_QUEUE: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    static V8_RELEASE_PENDING: Cell<bool> = const { Cell::new(false) };
}

struct KsV8Release {
    handle: u64,
    // A method proxy's receiver pin rides the same sentinel, so its call trap reads both
    // handles from one own-data read and Drop queues both releases.
    this_handle: Option<u64>,
    // The receiver's boa target rides here too, so a live method keeps its receiver (and the
    // pin its own sentinel holds) alive without a second hidden property on the target.
    receiver: Option<JsObject>,
}
impl boa_engine::gc::Finalize for KsV8Release {}
// SAFETY: `receiver` is a GC handle this object owns, so it is traced; recording the
// handles touches no heap and only feeds the cycle collector's census.
unsafe impl boa_engine::gc::Trace for KsV8Release {
    unsafe fn trace(&self, tracer: &mut boa_engine::gc::Tracer) {
        CENSUS_SINK.with(|s| {
            if let Some(v) = s.borrow_mut().as_mut() {
                v.push(self.handle);
                if let Some(t) = self.this_handle {
                    v.push(t);
                }
            }
        });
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
    let weak = PIN_WRAPPER.with(|m| match m.borrow().get(&pin)? {
        PinWrapper::Slot(slot) => BOA_V8.with(|t| t.borrow().get(*slot)),
        PinWrapper::Weak(w) => Some(w.clone()),
    })?;
    Some(weak_deref(&weak))
}

fn cc_weak_state(h: u64) -> Option<Option<usize>> {
    if !CC_ACTIVE.with(Cell::get) {
        return None;
    }
    CC.with(|s| s.borrow().weak.get(&h).copied())
}

fn cc_sync_active() {
    CC.with(|s| CC_ACTIVE.with(|a| a.set(!s.borrow().weak.is_empty())));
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
        V8_RELEASE_QUEUE.with(|q| {
            let mut q = q.borrow_mut();
            q.push(self.handle);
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
            true
        });
    });
}

#[inline(never)]
fn drain_release_pins(pending: &[u64]) {
    V8.with(|t| {
        let mut t = t.borrow_mut();
        for &h in pending {
            // Brand verdicts are keyed by pin handle; a released pin's
            // slot will be reused, so the stale verdict must go too.
            crate::js::dom_fastpath::evict_handle(h);
            if t.release(h).is_some() {
                __ks_v8_mirror_del(h as u32);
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
}

#[inline]
fn maybe_drain_v8_releases() {
    if V8_RELEASE_PENDING.with(Cell::get) {
        drain_v8_releases();
    }
}

// Out of line: the common empty-queue check is two loads, and inlining the drains put their
// slab borrow and unwind paths in every bridge frame.
#[inline(never)]
fn drain_v8_releases() {
    if !V8_RELEASE_PENDING.with(Cell::get) {
        return;
    }
    V8_RELEASE_PENDING.with(|p| p.set(false));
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
    WEAK_BOA.with(|t| t.borrow_mut().insert(o.downgrade()))
}

fn weak_boa_get(h: u64) -> Option<JsObject> {
    let w = WEAK_BOA.with(|t| t.borrow().get(h))?;
    let up = w.upgrade();
    if up.is_none() {
        WEAK_BOA.with(|t| {
            t.borrow_mut().release(h);
        });
    }
    up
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
    // The cold `__ks_h` [[Get]] can run page code, so it takes its own target handle
    // before the proxy borrow drops.
    let target = target.clone();
    drop(proxy);
    read_v8_handle_slow(&target, ctx)
}

fn pin(v: JsValue) -> u64 {
    V8.with(|t| {
        let mut t = t.borrow_mut();
        let h = t.insert(v);
        if let Some(vref) = t.get_ref(h) {
            __ks_v8_mirror_set(h as u32, vref);
        }
        h
    })
}

#[inline]
fn fast_v8_slot(handle: u64) -> Option<u32> {
    if cc_weak_state(handle).is_some() {
        return None;
    }
    V8.with(|t| t.borrow().contains(handle))
        .then_some(handle as u32)
}

pub(crate) fn pin_v8_value(v: JsValue) -> u64 {
    pin(v)
}

pub(crate) fn get_v8(handle: u64) -> JsValue {
    if cc_weak_state(handle).is_some() {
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
    V8.with(|t| {
        let mut t = t.borrow_mut();
        let updated = t.replace(handle, value).is_some();
        if updated {
            if let Some(vref) = t.get_ref(handle) {
                __ks_v8_mirror_set(handle as u32, vref);
            }
        }
        updated
    })
}

pub(crate) fn release_v8_value(handle: u64) {
    let released = V8.with(|t| t.borrow_mut().release(handle)).is_some();
    if released {
        __ks_v8_mirror_del(handle as u32);
    }
}

thread_local! {
    static BOA: RefCell<PinSlab<JsObject>> = const { RefCell::new(PinSlab::new()) };
}

fn pin_boa(o: JsObject) -> u64 {
    BOA.with(|t| t.borrow_mut().insert(o))
}

#[inline(never)]
fn get_boa(handle: u64) -> Option<JsObject> {
    cc_touch_pin(handle);
    BOA.with(|t| t.borrow().get(handle))
}

// Phase A/B identity interning. A boa->V8 proxy/trampoline answers this
// magic key with its boa pin handle (bridged_v8_handle is the other way).
const BOA_UNWRAP_KEY: &str = "__ks_boa_handle_unwrap_7f2a__";

thread_local! {
    static OUR_V8: RefCell<Option<WeakMap>> = const { RefCell::new(None) };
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
    TARGET_HANDLES.with(|c| *c.borrow_mut() = Some(target));
    OUR_V8.with(|c| *c.borrow_mut() = Some(our));
    V8_BOA_CACHE.with(|c| *c.borrow_mut() = Some(boa_cache));
    V8_FN_HANDLES.with(|c| *c.borrow_mut() = Some(fn_handles));
    BRIDGE_MAPS_READY.with(|r| r.set(true));
}

#[inline]
fn ensure_bridge_maps() {
    if !BRIDGE_MAPS_READY.with(Cell::get) {
        init_bridge_maps();
    }
}

fn our_v8_register(v: &JsValue, handle: u64) {
    if !v.is_object() && !v.is_function() {
        return;
    }
    ensure_bridge_maps();
    OUR_V8.with(|c| {
        let b = c.borrow();
        if let Some(m) = b.as_ref() {
            weakmap_set_u64(m, v.unchecked_ref::<Object>(), handle);
        }
    });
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

fn page_hash_map<K>() -> std::collections::HashMap<K, JsValue, SeededFxBuildHasher> {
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

thread_local! {
    static BOA_KEY_IDS: RefCell<rustc_hash::FxHashMap<JsString, u32>> =
        const { RefCell::new(std::collections::HashMap::with_hasher(rustc_hash::FxBuildHasher)) };
    static BOA_KEY_NEXT: Cell<u32> = const { Cell::new(1) };
}

#[inline(never)]
fn resolve_boa_key_id(key: &JsString) -> Option<u32> {
    if key.len() > BOA_KEY_IDS_MAX_LEN {
        return None;
    }
    if let Some(id) = BOA_KEY_IDS.with(|m| m.borrow().get(key).copied()) {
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
    Some(id)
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
    // globals.ts sets the wrapper's `prototype` to the realm's real Function.prototype, whose
    // `constructor` is the real Function. Register it too: page code writing through
    // `document.createElement.constructor.prototype` must reach boa's Function, not V8's.
    if let Some(i) = INTRINSIC_CTOR_NAMES.iter().position(|n| *n == "Function") {
        let real = ctors[i]
            .as_ref()
            .and_then(|wrapper| own_data_value(wrapper, "prototype"))
            .and_then(|proto| own_data_value(&proto, "constructor"))
            .filter(|v| v.is_function());
        if let Some(real) = real.filter(|v| !by_fn.has(v.unchecked_ref::<Object>())) {
            weakmap_set_u64(&by_fn, real.unchecked_ref::<Object>(), i as u64);
        }
    }
    let snapshot = Rc::new(V8Intrinsics {
        ctors,
        by_fn,
        by_proto,
    });
    V8_INTRINSICS.with(|c| c.borrow_mut().get_or_insert(snapshot).clone())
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

#[inline(never)]
fn boa_v8_lookup(o: &JsObject, ctx: &mut Context) -> Option<JsValue> {
    // The common hit is one raw own-data read; `has_own_property` then `get` built the same
    // descriptor twice. Page code cannot forge the unique symbol, so the raw read is exact.
    if let Some(slot) = STAMP_KEY.with(|k| own_data_with(o, k, |v| v.as_number())) {
        return slot.map(|n| n as u64).and_then(boa_v8_get);
    }
    // Only a Proxy hides the stamp behind its traps, and a page-made wrapper around a bridged
    // object still unwraps to that object's V8 value.
    if !o.is::<BoaProxy>() || !o.has_own_property(stamp_pk(), ctx).unwrap_or(false) {
        return None;
    }
    let idx = o.get(stamp_pk(), ctx).ok()?.as_number()? as u64;
    boa_v8_get(idx)
}

fn boa_v8_store(o: &JsObject, v: &JsValue, _ctx: &mut Context) -> u64 {
    let stored = make_weak(v).unwrap_or_else(|| v.clone());
    let idx = boa_v8_push(stored);
    boa_v8_stamp(o, idx);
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
    match read_v8_handle_slots(target) {
        Some(handle) => Some(handle),
        None => read_v8_handle_slow(target, ctx),
    }
}

// The two native-data slots only. Neither runs page code, so a caller already holding a
// borrow of the proxy that owns `target` may read them; the sentinel read takes `target`'s
// borrow only through `try_borrow`, so a held borrow falls to the slow path, never a panic.
#[inline]
fn read_v8_handle_slots(target: &JsObject) -> Option<u64> {
    if let Some(release) = target.downcast_ref::<KsV8Release>() {
        return Some(release.handle);
    }
    KS_REL_KEY
        .with(|k| {
            own_data_with(target, k, |v| {
                v.with_object(|s| s.downcast_ref::<KsV8Release>().map(|r| r.handle))
                    .flatten()
            })
        })
        .flatten()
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
        return Some((release.handle, release.this_handle));
    }
    let handles = KS_REL_KEY
        .with(|k| {
            own_data_with(target, k, |v| {
                v.with_object(|s| {
                    s.downcast_ref::<KsV8Release>()
                        .map(|r| (r.handle, r.this_handle))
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

/// A boa string as a V8 string, copied unit for unit: no UTF-8 step, and lone surrogates survive.
pub(crate) fn boa_units_to_v8(s: &JsString) -> JsValue {
    match s.as_str().variant() {
        JsStrVariant::Latin1(bytes) => JsValue::from_latin1(bytes),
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

/// A V8 string as a boa string, copied unit for unit: no UTF-8 step, and lone surrogates survive.
pub(crate) fn v8_string_to_boa(s: &js_sys::JsString) -> JsString {
    let len = s.length();
    if len == 0 {
        return JsString::default();
    }
    if len <= STACK_STRING_UNITS {
        return small_v8_string_to_boa(s, len);
    }
    if len >= CHUNKED_STRING_UNITS {
        return large_v8_string_to_boa(s, len);
    }
    match s.to_latin1_or_utf16() {
        js_sys::JsStringUnits::Latin1(bytes) => JsString::from(JsStr::latin1(&bytes)),
        js_sys::JsStringUnits::Utf16(units) => JsString::from(units.as_slice()),
    }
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
fn boa_callable_store(o: &JsObject, p: &JsValue, boa_pin: u64, ctx: &mut Context) {
    our_v8_register(p, boa_pin);
    let slot = boa_v8_store(o, p, ctx);
    fr_register(p, boa_pin, Some(slot));
}

#[cold]
#[inline(never)]
fn boa_callable_mint(o: &JsObject, ctx: &mut Context) -> JsValue {
    let (f, boa_pin) = make_boa_fn_trampoline(o.clone(), ctx);
    let p = boa_fn_to_v8_proxy(f, boa_pin, ctx);
    boa_callable_store(o, &p, boa_pin, ctx);
    p
}

// Minting a callable trampoline/proxy pins, registers and watches it: keep that whole path
// out of the common value crossing's frame.
#[cold]
#[inline(never)]
fn boa_to_v8_callable(o: &JsObject, ctx: &mut Context) -> JsValue {
    if let Some(v8) = boa_callable_intrinsic(o, ctx) {
        return v8;
    }
    boa_callable_mint(o, ctx)
}

#[cold]
#[inline(never)]
fn boa_to_v8_object(o: &JsObject, ctx: &mut Context) -> JsValue {
    let (p, boa_pin) = boa_object_to_v8_proxy(o.clone());
    let slot = boa_v8_store(o, &p, ctx);
    fr_register(&p, boa_pin, Some(slot));
    p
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
const ARG_TAG_NUMBER: u32 = 4;
const ARG_TAG_V8_SLOT: u32 = 13;
const ARG_TAG_JSVAL: u32 = 14;

#[inline(never)]
fn host_take_string() -> BoaValue {
    let v = __ks_host_take_val();
    BoaValue::from(v8_string_to_boa(v.unchecked_ref::<js_sys::JsString>()))
}

#[inline(never)]
fn host_take_symbol(ctx: &mut Context) -> BoaValue {
    let v = __ks_host_take_val();
    BoaValue::from(v8_symbol_to_boa(v.unchecked_into::<Symbol>(), ctx))
}

#[inline(never)]
fn host_take_plain_object(ctx: &mut Context) -> BoaValue {
    let v = __ks_host_take_val();
    v8_plain_object_to_boa(v, true, ctx)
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
fn host_take_our_v8() -> BoaValue {
    let h = __ks_host_ret_handle() as u64;
    get_boa(h)
        .map(Into::into)
        .unwrap_or_else(BoaValue::undefined)
}

#[inline(never)]
fn host_take_fn_handle(
    key: Option<&str>,
    recv: Option<(u64, &JsObject)>,
    ctx: &mut Context,
) -> BoaValue {
    let h = __ks_host_ret_handle() as u64;
    if matches!(key, Some("constructor" | "DOMException")) {
        let v = __ks_host_take_val();
        return v8_function_to_boa(&v, recv.map(|r| (key, r)), ctx);
    }
    if let Some(fh) = validate_pinned_v8_fn(h) {
        return v8_fn_to_boa_proxy_with_handle(fh, recv, ctx).into();
    }
    let v = __ks_host_take_val();
    v8_function_to_boa(&v, recv.map(|r| (key, r)), ctx)
}

#[inline(never)]
fn host_take_weak_boa(ctx: &mut Context) -> BoaValue {
    let slot = __ks_host_ret_handle() as u64;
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

#[inline(never)]
fn v8_host_ret(
    r: f64,
    key: Option<&str>,
    recv: Option<(u64, &JsObject)>,
    ctx: &mut Context,
) -> BoaValue {
    if !r.is_nan() {
        return BoaValue::from(r);
    }
    let tag = __ks_host_ret_tag();
    match tag {
        HOST_TAG_UNDEFINED => BoaValue::undefined(),
        HOST_TAG_NULL => BoaValue::null(),
        HOST_TAG_FALSE => BoaValue::from(false),
        HOST_TAG_TRUE => BoaValue::from(true),
        HOST_TAG_NAN => BoaValue::from(f64::NAN),
        HOST_TAG_STRING => host_take_string(),
        HOST_TAG_FUNCTION => host_take_function(key, recv, ctx),
        HOST_TAG_OBJECT => host_take_plain_object(ctx),
        HOST_TAG_SYMBOL => host_take_symbol(ctx),
        HOST_TAG_OTHER => host_take_other_object(ctx),
        HOST_TAG_WEAK_BOA => host_take_weak_boa(ctx),
        HOST_TAG_OUR_V8 => host_take_our_v8(),
        HOST_TAG_FN_HANDLE => host_take_fn_handle(key, recv, ctx),
        _ => BoaValue::undefined(),
    }
}

#[inline(never)]
fn classify_boa_object(o: &JsObject, ctx: &mut Context) -> (u32, f64, JsValue) {
    if let Some(n) = bridged_v8_handle(o, ctx) {
        if let Some(slot) = fast_v8_slot(n) {
            return (ARG_TAG_V8_SLOT, f64::from(slot), JsValue::UNDEFINED);
        }
        return (ARG_TAG_JSVAL, 0.0, get_v8(n));
    }
    if let Some(cached) = boa_v8_lookup(o, ctx) {
        return (ARG_TAG_JSVAL, 0.0, cached);
    }
    let v8 = if o.is_callable() {
        boa_to_v8_callable(o, ctx)
    } else {
        boa_to_v8_object(o, ctx)
    };
    (ARG_TAG_JSVAL, 0.0, v8)
}

#[inline(never)]
fn classify_boa_value(value: &BoaValue, ctx: &mut Context) -> (u32, f64, JsValue) {
    maybe_drain_v8_releases();
    match value.variant() {
        JsVariant::Null => (HOST_TAG_NULL, 0.0, JsValue::UNDEFINED),
        JsVariant::Undefined => (HOST_TAG_UNDEFINED, 0.0, JsValue::UNDEFINED),
        JsVariant::Boolean(b) => (
            if b { HOST_TAG_TRUE } else { HOST_TAG_FALSE },
            0.0,
            JsValue::UNDEFINED,
        ),
        JsVariant::Integer32(i) => (ARG_TAG_NUMBER, f64::from(i), JsValue::UNDEFINED),
        JsVariant::Float64(r) => (ARG_TAG_NUMBER, r, JsValue::UNDEFINED),
        JsVariant::String(s) => (ARG_TAG_JSVAL, 0.0, boa_str_to_v8(&s)),
        JsVariant::Symbol(s) => (ARG_TAG_JSVAL, 0.0, boa_symbol_to_v8(&s, ctx).into()),
        JsVariant::Object(o) => classify_boa_object(&o, ctx),
        _ => (HOST_TAG_UNDEFINED, 0.0, JsValue::UNDEFINED),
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
    } else if this_arg
        .with_object(|o| JsObject::equals(o, &ctx.global_object()))
        .unwrap_or(false)
    {
        return (ARG_TAG_JSVAL, 0.0, js_sys::global().into());
    } else {
        return classify_boa_value(this_arg, ctx);
    }
    let v = host_trap_call_this(this_arg, this_handle, ctx);
    classify_js_value_for_call(v)
}

#[inline(never)]
fn host_trap_call_fused(
    fn_slot: u32,
    this_handle: Option<u64>,
    this_arg: &BoaValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let (this_tag, this_num, this_v8) = classify_call_this(this_arg, this_handle, ctx);
    let res: Result<f64, JsValue> = match args {
        [] => with_v8(ctx, || __ks_v8_call0(fn_slot, this_tag, this_num, &this_v8)),
        [a0] => {
            let (t0, n0, v0) = classify_boa_value(a0, ctx);
            let tags = this_tag | (t0 << 4);
            with_v8(ctx, || {
                __ks_v8_call1(fn_slot, tags, this_num, &this_v8, n0, &v0)
            })
        }
        [a0, a1] => {
            let (t0, n0, v0) = classify_boa_value(a0, ctx);
            let (t1, n1, v1) = classify_boa_value(a1, ctx);
            let tags = this_tag | (t0 << 4) | (t1 << 8);
            with_v8(ctx, || {
                __ks_v8_call2(fn_slot, tags, this_num, &this_v8, n0, &v0, n1, &v1)
            })
        }
        [a0, a1, a2] => {
            let (t0, n0, v0) = classify_boa_value(a0, ctx);
            let (t1, n1, v1) = classify_boa_value(a1, ctx);
            let (t2, n2, v2) = classify_boa_value(a2, ctx);
            let tags = this_tag | (t0 << 4) | (t1 << 8) | (t2 << 12);
            with_v8(ctx, || {
                __ks_v8_call3(fn_slot, tags, this_num, &this_v8, n0, &v0, n1, &v1, n2, &v2)
            })
        }
        _ => unreachable!("caller checked args.len() <= 3"),
    };
    match res {
        Ok(r) => {
            maybe_drain_v8_releases();
            Ok(v8_host_ret(r, None, None, ctx))
        }
        Err(e) => Err(v8_error_to_boa(e, ctx)),
    }
}

fn host_trap_get(
    target: &JsObject,
    key: &PropertyKey,
    receiver: &BoaValue,
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(BoaValue::undefined());
    };
    match key {
        PropertyKey::Index(idx) => host_trap_get_index(target, idx.get(), receiver, handle, ctx),
        PropertyKey::Symbol(sym) => host_trap_get_symbol(target, sym, receiver, handle, ctx),
        PropertyKey::String(key_js) => {
            let mut ascii_buf = [0u8; 24];
            let ascii = short_ascii_key(key_js, &mut ascii_buf);
            // boa→blitz DOM short-circuit: whitelisted reads on branded node proxies answer
            // inside the wasm (dom_fastpath.rs); None falls through to the crossing below.
            if let Some(fast_key) = ascii {
                if let Some(fast) = try_dom_fast_get(handle, fast_key, target, ctx) {
                    return Ok(fast);
                }
            }
            let recv = inheriting_receiver_for_target(Some(receiver), target, handle, ctx);
            if recv.is_none() {
                if let Some(slot) = fast_v8_slot(handle) {
                    if let Some(key_id) = resolve_boa_key_id(key_js) {
                        let res = with_v8(ctx, || __ks_v8_get_id(slot, key_id));
                        return match res {
                            Ok(r) => {
                                maybe_drain_v8_releases();
                                Ok(v8_host_ret(r, ascii, Some((handle, target)), ctx))
                            }
                            Err(e) => getter_threw(e, ctx),
                        };
                    }
                }
            }
            let v8 = get_v8(handle);
            let v8_prop = boa_key_str_to_v8(key_js);
            match with_v8(ctx, || reflect_get(&v8, &v8_prop, recv.as_ref())) {
                Ok(res) => Ok(v8_property_to_boa(res, ascii, (handle, target), ctx)),
                Err(e) => getter_threw(e, ctx),
            }
        }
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
            let res = with_v8(ctx, || __ks_v8_get_idx(slot, idx));
            return match res {
                Ok(r) => {
                    maybe_drain_v8_releases();
                    Ok(v8_host_ret(r, None, Some((handle, target)), ctx))
                }
                Err(e) => getter_threw(e, ctx),
            };
        }
    }
    let v8 = get_v8(handle);
    let v8_idx = JsValue::from_f64(f64::from(idx));
    match with_v8(ctx, || reflect_get(&v8, &v8_idx, recv.as_ref())) {
        Ok(res) => Ok(v8_property_to_boa(res, None, (handle, target), ctx)),
        Err(e) => getter_threw(e, ctx),
    }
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
    let own = target.prototype().clone();
    // The Proxy invariant pins a non-extensible target's answer to its own prototype.
    if !target.is_extensible(ctx)? {
        return Ok(own);
    }
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(own);
    };
    let v8 = get_v8(handle);
    // Not dyn_ref: its instanceof check rejects an object with a null prototype.
    if !v8.is_object() {
        return Ok(own);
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
    // Not v8_to_boa: its Promise probe costs a crossing, and a prototype is not a promise to
    // bridge.
    Ok(v8_node_to_boa(proto, ctx).as_object())
}

// Identity lookup against the snapshot taken at v8_intrinsics(): no V8 excursion, so no
// arm_v8_ran() revalidation of the DOM fast path, and no page getter on a property read.
fn boa_intrinsic_prototype_for(proto: &wasm_bindgen::JsValue, ctx: &Context) -> Option<JsObject> {
    let index = weakmap_get_u64(&v8_intrinsics().by_proto, proto.unchecked_ref::<Object>())?;
    boa_intrinsic_prototype(INTRINSIC_CTOR_NAMES.get(index as usize)?, ctx)
}

fn host_trap_has(target: &JsObject, key: &PropertyKey, ctx: &mut Context) -> JsResult<bool> {
    let Some(handle) = read_v8_handle(target, ctx) else {
        return Ok(false);
    };
    let v8key = property_key_to_v8(key, ctx);
    let v8 = get_v8(handle);
    Ok(with_v8(ctx, || Reflect::has(&v8, &v8key)).unwrap_or(false))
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
    let Some((fn_handle, this_handle)) = read_v8_call_handles(target, ctx) else {
        return Ok(BoaValue::undefined());
    };
    if args.len() <= 3 {
        if let Some(fn_slot) = fast_v8_slot(fn_handle) {
            return host_trap_call_fused(fn_slot, this_handle, this_arg, args, ctx);
        }
    }
    let this_v8 = host_trap_call_this(this_arg, this_handle, ctx);
    let func: Function = get_v8(fn_handle).unchecked_into();
    let res = host_trap_call_invoke(&func, &this_v8, args, ctx);
    match res {
        Ok(res) => Ok(v8_to_boa(res, ctx)),
        Err(e) => Err(v8_error_to_boa(e, ctx)),
    }
}

fn trap_construct(_this: &BoaValue, args: &[BoaValue], ctx: &mut Context) -> JsResult<BoaValue> {
    let handle = trap_construct_handle(args, ctx)?;
    trap_construct_with_handle(handle, args, ctx)
}

#[cold]
#[inline(never)]
fn trap_construct_error(message: &'static str) -> JsError {
    JsNativeError::typ().with_message(message).into()
}

#[inline(never)]
fn trap_construct_handle(args: &[BoaValue], ctx: &mut Context) -> JsResult<u64> {
    let Some(target) = args.first().and_then(|v| v.as_object()) else {
        return Err(trap_construct_error("construct: bad target"));
    };
    match read_v8_handle(&target, ctx) {
        Some(handle) => Ok(handle),
        None => Err(trap_construct_error("construct: no handle")),
    }
}

#[inline(never)]
fn trap_construct_push_arg(out: &Array, list: &JsObject, i: u32, ctx: &mut Context) {
    let el = list.get(i, ctx).unwrap_or(BoaValue::undefined());
    out.push(&boa_to_v8(&el, ctx));
}

#[inline(never)]
fn trap_construct_args(list: &JsObject, ctx: &mut Context) -> Array {
    let out = Array::new();
    let len = list
        .get(js_string!("length"), ctx)
        .ok()
        .and_then(|v| v.as_number())
        .unwrap_or(0.0) as u32;
    for i in 0..len {
        trap_construct_push_arg(&out, list, i, ctx);
    }
    out
}

#[inline(never)]
fn trap_construct_out(args: &[BoaValue], ctx: &mut Context) -> Array {
    match args.get(1).and_then(|v| v.as_object()) {
        Some(list) => trap_construct_args(&list, ctx),
        None => Array::new(),
    }
}

#[inline(never)]
fn trap_construct_new_target(args: &[BoaValue], ctor: &Function, ctx: &mut Context) -> JsValue {
    match args.get(2) {
        Some(nt) => boa_to_v8(nt, ctx),
        None => ctor.clone().into(),
    }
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
fn trap_construct_with_handle(
    handle: u64,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
    let ctor = trap_construct_ctor(handle);
    let out = trap_construct_out(args, ctx);
    let new_target_v8 = trap_construct_new_target(args, &ctor, ctx);
    let result = trap_construct_invoke(&ctor, &out, &new_target_v8, ctx);
    trap_construct_finish(result, ctx)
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
fn host_trap_set_idx(slot: u32, idx: u32, value: &BoaValue, ctx: &mut Context) -> JsResult<bool> {
    let (tag, num, v8val) = classify_boa_value(value, ctx);
    let res = if tag == ARG_TAG_JSVAL {
        with_v8(ctx, || __ks_v8_set_idx_val(slot, idx, &v8val))
    } else {
        with_v8(ctx, || __ks_v8_set_idx(slot, idx, tag, num))
    };
    match res {
        Ok(ok) => Ok(ok),
        Err(e) => Err(v8_error_to_boa(e, ctx)),
    }
}

#[inline(never)]
fn host_trap_set_id(slot: u32, key_id: u32, value: &BoaValue, ctx: &mut Context) -> JsResult<bool> {
    let (tag, num, v8val) = classify_boa_value(value, ctx);
    let res = if tag == ARG_TAG_JSVAL {
        with_v8(ctx, || __ks_v8_set_id_val(slot, key_id, &v8val))
    } else {
        with_v8(ctx, || __ks_v8_set_id(slot, key_id, tag, num))
    };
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
    let packed = match with_v8(ctx, || __ks_v8_own_keys_str(&v8)) {
        Ok(v) => v,
        Err(e) => return Err(JsError::from_opaque(v8_to_boa(e, ctx))),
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
    if !trap_define_v8(handle, args.get(1), &desc, ctx) {
        return Ok(BoaValue::from(false));
    }
    trap_define_boa(target, args.get(1), desc, ctx)?;
    Ok(BoaValue::from(true))
}

fn trap_define_property(
    _this: &BoaValue,
    args: &[BoaValue],
    ctx: &mut Context,
) -> JsResult<BoaValue> {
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
    let key = args
        .get(1)
        .cloned()
        .unwrap_or(BoaValue::undefined())
        .to_property_key(ctx)?;
    if let Some(desc) = mirrored_descriptor_direct(&target, &key, ctx)? {
        if desc.configurable() != Some(true) {
            return Ok(BoaValue::from(false));
        }
    }
    let _ = target.delete_property_or_throw(key, ctx);
    let v8 = get_v8(handle);
    let v8key = trap_key_to_v8(args.get(1), ctx);
    let v8obj: Object = v8.clone().unchecked_into();
    let deleted = with_v8(ctx, || Reflect::delete_property(&v8obj, &v8key)).unwrap_or(false);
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
    Ok(target.try_borrow().ok().and_then(|b| b.properties().get(key)))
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
    let v8 = get_v8(handle);
    if !v8.is_object() && !v8.is_function() {
        return Ok(None);
    }
    let v8key = property_key_to_v8(key, ctx);
    let packed = match with_v8(ctx, || __ks_v8_gopd_pack(&v8, &v8key)) {
        Ok(p) => p,
        Err(e) => return Err(JsError::from_opaque(v8_to_boa(e, ctx))),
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
    let v8key = property_key_to_v8(key, ctx);
    match with_v8(ctx, || __ks_v8_is_enum(&v8, &v8key)) {
        Ok(n) if n == 1.0 => Ok(Some(true)),
        Ok(n) if n == 0.0 => Ok(Some(false)),
        Ok(_) => Ok(None),
        Err(e) => Err(JsError::from_opaque(v8_to_boa(e, ctx))),
    }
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
            handle,
            this_handle: this.map(|(h, _)| h),
            receiver: this.map(|(_, o)| o.clone()),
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
    FN_PIN_REFS.with(|r| {
        let mut refs = r.borrow_mut();
        if callable {
            *refs.entry(value_handle).or_insert(0) += 1;
        } else if let Some(n) = refs.get_mut(&value_handle) {
            // An object pin a method proxy shares counts every proxy holding it; an
            // unshared object pin keeps no count at all.
            *n += 1;
        }
        if let Some(t) = this_handle {
            // Start at the receiver's own holder, then count this method proxy.
            *refs.entry(t).or_insert(1) += 1;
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
            has: Some(host_trap_has),
            call: callable.then_some(host_trap_call),
            get_prototype_of: (!callable).then_some(host_trap_get_prototype_of),
            get_own_property: Some(host_trap_get_own_property),
            own_property_keys: Some(host_trap_own_property_keys),
            is_own_property_enumerable: Some(host_trap_is_own_property_enumerable),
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
    // Functions keep boa's Function.prototype and expose `construct`.
    let extra_traps: &[(&str, NativeFunctionPointer, usize)] = if callable {
        &[("construct", trap_construct, 3)]
    } else {
        &[]
    };
    for &(name, f, len) in common_traps.iter().chain(extra_traps) {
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
    // Do not clear stack values held by an outer native call without a VM frame.
    if REENTRY_DEPTH.with(Cell::get) != 1 || !crate::js::boa_eval::boa_lock_idle() {
        return;
    }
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

thread_local! {
    static BRIDGE_RET_VAL: RefCell<JsValue> = const { RefCell::new(JsValue::UNDEFINED) };
}

pub(crate) fn bridge_take_ret() -> JsValue {
    BRIDGE_RET_VAL.with(|c| c.replace(JsValue::UNDEFINED))
}

#[inline]
fn finish_tramp_undefined() -> f64 {
    BRIDGE_RET_VAL.with(|c| *c.borrow_mut() = JsValue::UNDEFINED);
    f64::NAN
}

#[inline]
fn boa_number_f64(v: &BoaValue) -> Option<f64> {
    v.as_number().filter(|n| !n.is_nan())
}

#[inline]
fn finish_tramp_num_or_val(v: BoaValue, ctx: &mut Context) -> f64 {
    if let Some(n) = boa_number_f64(&v) {
        return n;
    }
    let js = boa_to_v8(&v, ctx);
    BRIDGE_RET_VAL.with(|c| *c.borrow_mut() = js);
    f64::NAN
}

#[cold]
#[inline(never)]
fn finish_tramp_error(e: &JsError, ctx: &mut Context) -> Result<JsValue, JsValue> {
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
            Ok(v) => {
                BRIDGE_RET_VAL.with(|c| *c.borrow_mut() = v);
                Ok(f64::NAN)
            }
            Err(e) => Err(e),
        },
    }
}

fn v8_to_boa_tagged(tag: u32, num: f64, v: JsValue, ctx: &mut Context) -> BoaValue {
    drain_v8_releases();
    match tag {
        V8_KIND_UNDEFINED => BoaValue::undefined(),
        V8_KIND_NULL => BoaValue::null(),
        V8_KIND_FALSE => BoaValue::from(false),
        V8_KIND_TRUE => BoaValue::from(true),
        V8_KIND_NUMBER => BoaValue::from(num),
        _ => v8_to_boa_kind(tag, v, None, ctx),
    }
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
        let Some(jsfn) = get_boa(handle as u64).and_then(JsFunction::from_object) else {
            return Ok(finish_tramp_undefined());
        };
        let this_boa = v8_to_boa_tagged(this_tag, this_num, this_v8, ctx);
        let res = jsfn.call(&this_boa, &[], ctx);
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
        let Some(jsfn) = get_boa(handle as u64).and_then(JsFunction::from_object) else {
            return Ok(finish_tramp_undefined());
        };
        let this_boa = v8_to_boa_tagged(tags & 0xf, this_num, this_v8, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let res = jsfn.call(&this_boa, &[b0], ctx);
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
        let Some(jsfn) = get_boa(handle as u64).and_then(JsFunction::from_object) else {
            return Ok(finish_tramp_undefined());
        };
        let this_boa = v8_to_boa_tagged(tags & 0xf, this_num, this_v8, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let b1 = v8_to_boa_tagged((tags >> 8) & 0xf, a1_num, a1, ctx);
        let res = jsfn.call(&this_boa, &[b0, b1], ctx);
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
        let Some(jsfn) = get_boa(handle as u64).and_then(JsFunction::from_object) else {
            return Ok(finish_tramp_undefined());
        };
        let this_boa = v8_to_boa_tagged(tags & 0xf, this_num, this_v8, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let b1 = v8_to_boa_tagged((tags >> 8) & 0xf, a1_num, a1, ctx);
        let b2 = v8_to_boa_tagged((tags >> 12) & 0xf, a2_num, a2, ctx);
        let res = jsfn.call(&this_boa, &[b0, b1, b2], ctx);
        finish_tramp_num_call(res, ctx)
    })
    .unwrap_or_else(|| Ok(finish_tramp_undefined()))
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
        let res = jsfn.call(&this_boa, &args, ctx);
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
    if boa_strict() {
        return Err(error_to_v8(&e, ctx));
    }
    // Non-strict mode turns the throw into `undefined`; warn so
    // the failure can be traced.
    warn_swallowed_ctor_throw(&e);
    Ok(JsValue::UNDEFINED)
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
        let Some(jsfn) = get_boa(fn_handle as u64).and_then(JsFunction::from_object) else {
            return Ok(finish_tramp_undefined());
        };
        let this = method_receiver_tagged(this_tag, this_num, this_v8, recv_handle as u64, ctx);
        let res = jsfn.call(&this, &[], ctx);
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
        let Some(jsfn) = get_boa(fn_handle as u64).and_then(JsFunction::from_object) else {
            return Ok(finish_tramp_undefined());
        };
        let this = method_receiver_tagged(tags & 0xf, this_num, this_v8, recv_handle as u64, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let res = jsfn.call(&this, &[b0], ctx);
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
        let Some(jsfn) = get_boa(fn_handle as u64).and_then(JsFunction::from_object) else {
            return Ok(finish_tramp_undefined());
        };
        let this = method_receiver_tagged(tags & 0xf, this_num, this_v8, recv_handle as u64, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let b1 = v8_to_boa_tagged((tags >> 8) & 0xf, a1_num, a1, ctx);
        let res = jsfn.call(&this, &[b0, b1], ctx);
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
        let Some(jsfn) = get_boa(fn_handle as u64).and_then(JsFunction::from_object) else {
            return Ok(finish_tramp_undefined());
        };
        let this = method_receiver_tagged(tags & 0xf, this_num, this_v8, recv_handle as u64, ctx);
        let b0 = v8_to_boa_tagged((tags >> 4) & 0xf, a0_num, a0, ctx);
        let b1 = v8_to_boa_tagged((tags >> 8) & 0xf, a1_num, a1, ctx);
        let b2 = v8_to_boa_tagged((tags >> 12) & 0xf, a2_num, a2, ctx);
        let res = jsfn.call(&this, &[b0, b1, b2], ctx);
        finish_tramp_num_call(res, ctx)
    })
    .unwrap_or_else(|| Ok(finish_tramp_undefined()))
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
        let res = jsfn.call(&this, &args, ctx);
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
    if this_tag == V8_KIND_OBJECT || this_tag == V8_KIND_FUNCTION {
        if let Some(o) = boa_unwrap_handle(&this_v8).and_then(get_boa) {
            return o.into();
        }
    }
    v8_to_boa_tagged(this_tag, this_num, this_v8, ctx)
}

#[wasm_bindgen]
extern "C" {
    fn __ks_bridge_tramp_shims() -> JsValue;
    fn __ks_bridge_proxy_traps() -> JsValue;
    fn __ks_bridge_maps() -> JsValue;
    fn __ks_v8_mirror_set(slot: u32, v: &JsValue);
    fn __ks_v8_mirror_del(slot: u32);
    fn __ks_v8_key_set(id: u32, key: &JsValue);
    fn __ks_host_ret_tag() -> u32;
    fn __ks_host_ret_handle() -> f64;
    fn __ks_host_take_val() -> JsValue;
    fn __ks_host_clear_val();

    #[wasm_bindgen(catch)]
    fn __ks_v8_get_id(slot: u32, key_id: u32) -> Result<f64, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_get_idx(slot: u32, idx: u32) -> Result<f64, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_set_idx(slot: u32, idx: u32, tag: u32, num: f64) -> Result<bool, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_set_id(slot: u32, key_id: u32, tag: u32, num: f64) -> Result<bool, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_set_idx_val(slot: u32, idx: u32, val: &JsValue) -> Result<bool, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_set_id_val(slot: u32, key_id: u32, val: &JsValue) -> Result<bool, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_call0(
        fn_slot: u32,
        tags: u32,
        this_num: f64,
        this_v8: &JsValue,
    ) -> Result<f64, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_call1(
        fn_slot: u32,
        tags: u32,
        this_num: f64,
        this_v8: &JsValue,
        a0_num: f64,
        a0_v8: &JsValue,
    ) -> Result<f64, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_call2(
        fn_slot: u32,
        tags: u32,
        this_num: f64,
        this_v8: &JsValue,
        a0_num: f64,
        a0_v8: &JsValue,
        a1_num: f64,
        a1_v8: &JsValue,
    ) -> Result<f64, JsValue>;

    #[wasm_bindgen(catch)]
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
    ) -> Result<f64, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_own_keys_str(obj: &JsValue) -> Result<JsValue, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_is_enum(obj: &JsValue, key: &JsValue) -> Result<f64, JsValue>;

    #[wasm_bindgen(catch)]
    fn __ks_v8_gopd_pack(obj: &JsValue, key: &JsValue) -> Result<JsValue, JsValue>;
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
}

#[inline(never)]
fn make_boa_method_trampoline(boa_fn: JsObject, recv_handle: u64, ctx: &mut Context) -> JsValue {
    let key = (recv_handle, boa_fn.as_ref() as *const _ as usize);
    if let Some((fn_pin, slot)) = METHOD_TRAMP_CACHE.with(|c| c.borrow().get(&key).copied()) {
        if get_boa(fn_pin).is_some_and(|pinned| JsObject::equals(&pinned, &boa_fn)) {
            if let Some(cached) = boa_v8_get(slot) {
                return cached;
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
    let weak_slot = make_weak(&f).map(boa_v8_push);
    fr_register(&f, unwrap_handle, weak_slot);
    if let Some(slot) = weak_slot {
        METHOD_TRAMP_CACHE.with(|c| c.borrow_mut().insert(key, (unwrap_handle, slot)));
        METHOD_TRAMP_BY_PIN.with(|m| m.borrow_mut().insert(unwrap_handle, key));
    }
    f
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
fn shim_get_v8_super(sup: &JsValue, key: &JsValue, recv: &JsValue, ctx: &mut Context) -> JsValue {
    with_v8(ctx, || reflect_get_with_receiver(sup, key, recv)).unwrap_or(JsValue::UNDEFINED)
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

// A callable result read from a boa object: unwrap a bridged V8 function, map an intrinsic
// constructor, or mint a method trampoline. Out of line so ordinary property reads keep no
// function-wrapper machinery in their frame.
#[inline(never)]
fn shim_get_callable_result(
    bv: &BoaValue,
    fobj: &JsObject,
    inherited: bool,
    handle: u64,
    ctx: &mut Context,
) -> JsValue {
    // A V8 function boa stored (React's `onData: setState`
    // in a props object built by boa code) must read back
    // as itself. A fresh trampoline per read broke
    // `prev === next` checks and re-ran effects forever.
    if let Some(h) = bridged_v8_handle(fobj, ctx) {
        return get_v8(h);
    }
    match boa_intrinsic_ctor_name(fobj, ctx).and_then(v8_intrinsic) {
        Some(v8) => v8,
        None if inherited => boa_to_v8(bv, ctx),
        None if fobj.is_constructor() => boa_to_v8(bv, ctx),
        None => make_boa_method_trampoline(fobj.clone(), handle, ctx),
    }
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
    }
    pk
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
    let Some(pk) = BRIDGE_KEY_TABLE.with(|t| {
        t.borrow()
            .get(key_id as usize)
            .cloned()
            .flatten()
    }) else {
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

// One result-conversion call site for callable, plain and error results.
#[inline(never)]
fn shim_get_value_result(
    res: JsResult<BoaValue>,
    inherited: bool,
    handle: u64,
    ctx: &mut Context,
) -> JsValue {
    match res {
        Ok(bv) => match bv.as_object() {
            Some(fobj) if fobj.is_callable() => {
                shim_get_callable_result(&bv, &fobj, inherited, handle, ctx)
            }
            _ => boa_to_v8(&bv, ctx),
        },
        Err(_) => shim_get_error(),
    }
}

#[cold]
#[inline(never)]
fn shim_get_owned_value(o: &JsObject, pk: PropertyKey, handle: u64, ctx: &mut Context) -> JsValue {
    let res = o.get(pk, ctx);
    shim_get_value_result(res, false, handle, ctx)
}

#[cold]
#[inline(never)]
fn shim_get_inherited_value(
    o: &JsObject,
    recv: &JsValue,
    pk: PropertyKey,
    handle: u64,
    ctx: &mut Context,
) -> JsValue {
    let res = shim_get_inherited(o, pk, recv, ctx);
    shim_get_value_result(res, true, handle, ctx)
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
) -> JsValue {
    if inherited {
        shim_get_inherited_value(o, recv, pk, handle, ctx)
    } else {
        shim_get_owned_value(o, pk, handle, ctx)
    }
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
) -> JsValue {
    let GetTrapArgs { target, key, recv } = *trap;
    match boa_fn_carries(o, &pk, ctx) {
        FnKeyOwner::Boa => shim_get_after_owner(o, recv, pk, inherited, handle, ctx),
        FnKeyOwner::V8Super(sup) => shim_get_v8_super(&sup, key, recv, ctx),
        FnKeyOwner::FunctionProto => Reflect::get(target, key).unwrap_or(JsValue::UNDEFINED),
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
) -> JsValue {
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
) -> JsValue {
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
    let is_fn = flags & 1 != 0;
    let inherited = flags & 2 != 0;
    let is_new = flags & 4 != 0;
    let pk = resolve_bridge_key(key_id, is_new, key, ctx);
    let Some(o) = get_boa(handle) else {
        return finish_tramp_undefined();
    };
    if !is_fn && !inherited {
        if let Some(v) = own_data_with(&o, &pk, Clone::clone) {
            if let Some(n) = boa_number_f64(&v) {
                return n;
            }
            let js = shim_get_value_result(Ok(v), false, handle, ctx);
            BRIDGE_RET_VAL.with(|c| *c.borrow_mut() = js);
            return f64::NAN;
        }
    }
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
    let res = shim_get_slow(&o, &trap, pk, inherited, handle, ctx);
    BRIDGE_RET_VAL.with(|c| *c.borrow_mut() = res);
    f64::NAN
}

pub(crate) fn bridge_shim_get(
    handle: f64,
    key_id: u32,
    flags: u32,
    key: JsValue,
    target: JsValue,
    recv: JsValue,
) -> f64 {
    with_context(|ctx| shim_get_ctx(handle as u64, key_id, flags, &key, &target, &recv, ctx))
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

pub(crate) fn bridge_shim_has(
    handle: f64,
    key_id: u32,
    flags: u32,
    key: JsValue,
    target: JsValue,
) -> bool {
    with_context(|ctx| shim_has_ctx(handle as u64, key_id, flags, &key, &target, ctx))
        .unwrap_or(false)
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
fn shim_set_inherited_setter_result(setter: Option<JsObject>, val: &JsValue, recv: &JsValue) -> bool {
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
        Some(Inherited::Setter(Some(setter))) => shim_set_inherited_setter_result(setter, val, recv),
        Some(Inherited::Setter(None)) | None => shim_set_inherited_data(recv, key, val),
    }
}

// A V8 set whose receiver inherits from our bridged object: walk the boa chain for a V8
// super-setter or boa setter, else mirror the data property on the receiver. Out of line:
// the prototype and descriptor work is cold next to a direct set.
#[cold]
#[inline(never)]
fn shim_set_inherited(
    handle: u64,
    key: &JsValue,
    val: &JsValue,
    recv: &JsValue,
) -> Option<bool> {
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
    let val = if vt == V8_KIND_NUMBER {
        JsValue::from_f64(val_num)
    } else {
        val_v8.clone()
    };
    shim_set_inherited(handle, &key_v8, &val, recv)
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
    if inherited {
        if let Some(ok) = shim_set_inherited_direct(
            handle as u64,
            key_id,
            &key,
            val_num,
            vt,
            &val_v8,
            &recv,
        ) {
            return ok;
        }
    }
    with_context(|ctx| {
        let pk = resolve_bridge_key(key_id, is_new, &key, ctx);
        let Some(o) = get_boa(handle as u64) else {
            return false;
        };
        let bv = v8_to_boa_tagged(vt, val_num, val_v8, ctx);
        o.set(pk, bv, false, ctx).unwrap_or(false)
    })
    .unwrap_or(false)
}

fn shim_delete(target: JsValue, key: JsValue) -> JsValue {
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
        let ok = o.delete_property_or_throw(pk, ctx).unwrap_or(false);
        if let (true, Some(shell)) = (ok, target.dyn_ref::<Object>()) {
            let _ = Reflect::delete_property(shell, &key);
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
    if let Some(name) = boa_builtin_ctor_name(&o, ctx) {
        return v8_builtin_prototype(name);
    }
    let proto = o.prototype().clone()?;
    shim_get_proto_ctor_proto(proto, ctx)
}

#[inline(never)]
fn shim_get_proto_named(target: &JsValue) -> Option<JsValue> {
    let handle = target_handle_get(target)?;
    with_context(|ctx| shim_get_proto_named_ctx(handle, ctx)).flatten()
}

#[inline(never)]
fn shim_get_proto(target: JsValue) -> JsValue {
    // Not dyn_ref: its instanceof walks the target's chain, and a bridged class's chain runs
    // through its superclasses' proxies, so every level would walk the rest again.
    // V8 owns function-prototype checks so `Function` tests cannot re-enter Boa.
    if target.is_function() {
        if let Some(p) = shim_get_proto_reflect(&target) {
            return p;
        }
    }
    if let Some(p) = shim_get_proto_named(&target) {
        return p;
    }
    if target.is_object() {
        if let Some(p) = shim_get_proto_reflect(&target) {
            return p;
        }
    }
    JsValue::NULL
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
}

#[inline(never)]
fn shim_own_keys_collect(handle: u64, arr: &Array) -> (bool, bool) {
    let mut saw_length = false;
    let mut saw_prototype = false;
    with_context(|ctx| {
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
fn shim_gopd_handle(target: JsValue, key: JsValue) -> JsValue {
    let Some(handle) = target_handle_get(&target) else {
        return JsValue::UNDEFINED;
    };
    with_context(|ctx| shim_gopd_in_context(handle, &target, &key, ctx))
        .unwrap_or(JsValue::UNDEFINED)
}

fn shim_gopd(target: JsValue, key: JsValue) -> JsValue {
    shim_gopd_handle(target, key)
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
    install!(
        "deleteProperty",
        Closure::<dyn Fn(J, J) -> J>::new(shim_delete)
    );
    install!(
        "getPrototypeOf",
        Closure::<dyn Fn(J) -> J>::new(shim_get_proto)
    );
    install!("ownKeys", Closure::<dyn Fn(J) -> J>::new(shim_own_keys));
    install!(
        "getOwnPropertyDescriptor",
        Closure::<dyn Fn(J, J) -> J>::new(shim_gopd)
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
    for name in ["apply", "construct"] {
        if let Ok(f) = Reflect::get(&reflect, &J::from_str(name)) {
            let _ = Reflect::set(&handler, &J::from_str(name), &f);
        }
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
    capture_symbol_builtins(ctx);
    boa_engine::module::set_live_resolve_hook(live_export_resolve);
    let v8_global: JsValue = js_sys::global().into();
    let is_array = Array::is_array(&v8_global);
    let handle = pin(v8_global);
    let proxy = make_v8_proxy(handle, is_array, None, false, ctx);
    ctx.global_object().set_prototype(Some(proxy));
}

pub(crate) fn install_realm_bridge(v8_global: JsValue, ctx: &mut Context) -> u64 {
    let is_array = Array::is_array(&v8_global);
    let handle = pin(v8_global);
    let proxy = make_v8_proxy(handle, is_array, None, false, ctx);
    let global = ctx.global_object();
    global.set_prototype(Some(proxy));
    let _ = global.create_data_property_or_throw(js_string!("window"), global.clone(), ctx);
    let _ = global.create_data_property_or_throw(js_string!("self"), global.clone(), ctx);
    handle
}
