// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

// The global allocator: small requests from size-class slabs (small_alloc.rs), the rest from
// std's System (dlmalloc), counting live bytes so pressure forces a boa swap round first; prod
// condemns a facet long before a grow can fail.

use crate::small_alloc::{Slabs, class_of, is_small};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering::Relaxed};

const STEP: usize = 4 << 20;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static BUDGET: AtomicUsize = AtomicUsize::new(usize::MAX);
static TRIGGER: AtomicUsize = AtomicUsize::new(usize::MAX);
static IN_ROUND: AtomicBool = AtomicBool::new(false);
static HOOK: AtomicPtr<()> = AtomicPtr::new(std::ptr::null_mut());
static ROUNDS: AtomicUsize = AtomicUsize::new(0);
static RESCUED: AtomicUsize = AtomicUsize::new(0);
static FREED: AtomicUsize = AtomicUsize::new(0);
static NULLS: AtomicUsize = AtomicUsize::new(0);
// wasm pages are one-way, so the worst moment an isolate ever had is what it is charged for
// from then on: the high-water, not the current live bytes, is the number to optimise.
static PEAK: AtomicUsize = AtomicUsize::new(0);
static PEAK_WINDOW: AtomicUsize = AtomicUsize::new(0);
// `min(PEAK_WINDOW, TRIGGER)`: above it an allocation takes the slow path, so the hot path
// checks peak and pressure with one load and one branch. Every write to either threshold
// resyncs it; it starts at `min(0, usize::MAX)`.
static NEXT_CHECK: AtomicUsize = AtomicUsize::new(0);
// `TRIGGER` is above `BUDGET`, so a dealloc under `BUDGET - STEP` can lower it again; every
// write to `TRIGGER` keeps it in sync.
static REARM: AtomicBool = AtomicBool::new(false);

#[cfg(ks_boa_counts)]
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
#[cfg(ks_boa_counts)]
static REALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
#[cfg(ks_boa_counts)]
static REQUESTED: AtomicUsize = AtomicUsize::new(0);

#[cfg(ks_boa_counts)]
pub(crate) fn take_counts() -> [(&'static str, u64); 3] {
    [
        ("allocations", ALLOCATIONS.swap(0, Relaxed) as u64),
        ("reallocations", REALLOCATIONS.swap(0, Relaxed) as u64),
        ("requested_bytes", REQUESTED.swap(0, Relaxed) as u64),
    ]
}

struct SlabCell(UnsafeCell<Slabs>);

// SAFETY: wasm32 here has one thread, and no slab call reenters the allocator: pages come
// from `System` directly, and the swap round runs before or after a slab call, not inside it.
unsafe impl Sync for SlabCell {}

static SLABS: SlabCell = SlabCell(UnsafeCell::new(Slabs::new()));

// The `System` fallback is cold next to the slab pop/push, and inlining dlmalloc's branch made
// `SwapAlloc::alloc` and `dealloc` too large for V8 TurboFan to inline into hot callers.
#[cold]
#[inline(never)]
unsafe fn system_alloc(layout: Layout, zeroed: bool) -> *mut u8 {
    if zeroed {
        System.alloc_zeroed(layout)
    } else {
        System.alloc(layout)
    }
}

#[cold]
#[inline(never)]
unsafe fn system_dealloc(ptr: *mut u8, layout: Layout) {
    System.dealloc(ptr, layout);
}

#[cold]
#[inline(never)]
unsafe fn system_realloc(ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    System.realloc(ptr, layout, new_size)
}

/// # Safety
/// `layout` has a nonzero size.
///
/// `layout` from the slabs when it is small, else from `System`. Which one serves a block is
/// decided by its layout alone, so `dealloc` and `realloc` find it again. Inlined only into the
/// out-of-line `GlobalAlloc` methods, so one call serves an allocation.
#[inline(always)]
unsafe fn raw_alloc(layout: Layout, zeroed: bool) -> *mut u8 {
    match class_of(layout) {
        Some(class) => {
            // SAFETY: single-threaded and not reentrant (see `SlabCell`).
            let slot = (*SLABS.0.get()).alloc(class);
            if zeroed && !slot.is_null() {
                // SAFETY: the slot holds at least `layout.size()` bytes.
                slot.write_bytes(0, layout.size());
            }
            slot
        }
        // SAFETY: the caller's contract is `System`'s.
        None => system_alloc(layout, zeroed),
    }
}

/// # Safety
/// `ptr` is live and came from `raw_alloc` or `raw_realloc` with `layout`.
#[inline(always)]
unsafe fn raw_dealloc(ptr: *mut u8, layout: Layout) {
    if is_small(layout) {
        // SAFETY: the same layout picked the same class when `ptr` was allocated.
        (*SLABS.0.get()).dealloc(ptr, layout);
    } else {
        // SAFETY: the layout came from `System` when `ptr` was allocated.
        system_dealloc(ptr, layout);
    }
}

/// # Safety
/// `GlobalAlloc::realloc`'s contract, with `ptr` from `raw_alloc` or `raw_realloc`.
///
/// Null leaves `ptr` allocated as it was.
#[inline(always)]
unsafe fn raw_realloc(ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    // SAFETY: the caller guarantees `new_size` rounded to `layout.align()` does not overflow.
    let new_layout = Layout::from_size_align_unchecked(new_size, layout.align());
    match (class_of(layout), class_of(new_layout)) {
        (Some(old), Some(new)) if old == new => ptr,
        // SAFETY: both layouts are `System`'s, so this is `System.realloc`'s contract.
        (None, None) => system_realloc(ptr, layout, new_size),
        // SAFETY: `ptr` and `layout` are live, and the move preserves the contract.
        _ => realloc_move(ptr, layout, new_layout, new_size),
    }
}

/// # Safety
/// `ptr` is live and came from `raw_alloc` or `raw_realloc` with `layout`; `new_layout` has
/// nonzero size, `layout`'s alignment, and holds `new_size` bytes.
///
/// Out of line so `realloc`'s fast paths do not carry the slab and `System` copy in their frame.
#[inline(never)]
unsafe fn realloc_move(
    ptr: *mut u8,
    layout: Layout,
    new_layout: Layout,
    new_size: usize,
) -> *mut u8 {
    // SAFETY: `new_layout` has nonzero size by `realloc`'s contract.
    let moved = raw_alloc(new_layout, false);
    if !moved.is_null() {
        // SAFETY: distinct live blocks, each holding at least the bytes copied.
        std::ptr::copy_nonoverlapping(ptr, moved, layout.size().min(new_size));
        raw_dealloc(ptr, layout);
    }
    moved
}

// Its methods stay out of line: inlined into every caller under LTO, the slab branches made
// wasm32 LLVM's CFGStackify crash on an unrelated large function (krilla's glyph drawing). The
// raw_* helpers inline into these methods; the cold slow paths stay out of line.
pub struct SwapAlloc;

// SAFETY: every method forwards to `raw_*` with the arguments it was given, which serve each
// layout from one source (`System` or a slab slot of at least its size and alignment) and find
// that source again from the layout; the counters and the hook are side work.
unsafe impl GlobalAlloc for SwapAlloc {
    #[inline(never)]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc`'s contract for `layout`.
        allocate(layout, false)
    }

    #[inline(never)]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `alloc_zeroed`'s contract for `layout`.
        allocate(layout, true)
    }

    #[inline(never)]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from this allocator with `layout`.
        raw_dealloc(ptr, layout);
        let live = LIVE.load(Relaxed).wrapping_sub(layout.size());
        LIVE.store(live, Relaxed);
        if REARM.load(Relaxed) {
            released_budget_slow(live);
        }
    }

    #[inline(never)]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        #[cfg(ks_boa_counts)]
        {
            REALLOCATIONS.fetch_add(1, Relaxed);
            REQUESTED.fetch_add(new_size, Relaxed);
        }
        let grows = new_size.saturating_sub(layout.size());
        if grows > 0 && LIVE.load(Relaxed).saturating_add(grows) > NEXT_CHECK.load(Relaxed) {
            pressure_slow(grows);
        }
        // SAFETY: `ptr` came from this allocator with `layout`, and the caller upholds
        // `realloc`'s contract for `new_size`.
        let mut moved = raw_realloc(ptr, layout, new_size);
        if moved.is_null() {
            // SAFETY: a failed realloc leaves `ptr` allocated as it was.
            moved = realloc_retry(ptr, layout, new_size, grows);
        }
        if moved.is_null() {
            NULLS.fetch_add(1, Relaxed);
        } else {
            let peak_live = LIVE.load(Relaxed).wrapping_add(new_size);
            record_peak(peak_live);
            let live = peak_live.wrapping_sub(layout.size());
            LIVE.store(live, Relaxed);
            if REARM.load(Relaxed) {
                released_budget_slow(live);
            }
        }
        moved
    }
}

// Inlined into the out-of-line `alloc` methods: one `raw_alloc` call site and no closure, so
// LLVM keeps the path in the method instead of outlining a retry closure. The fast path does
// one gauge update and one threshold check; peak and pressure work is out of line.
#[inline(always)]
unsafe fn allocate(layout: Layout, zeroed: bool) -> *mut u8 {
    let size = layout.size();
    #[cfg(ks_boa_counts)]
    {
        ALLOCATIONS.fetch_add(1, Relaxed);
        REQUESTED.fetch_add(size, Relaxed);
    }
    let live = LIVE.load(Relaxed).wrapping_add(size);
    if live > NEXT_CHECK.load(Relaxed) {
        return alloc_checked_slow(layout, zeroed, size);
    }
    // SAFETY: the caller upholds the allocation contract for `layout`.
    let ptr = raw_alloc(layout, zeroed);
    if ptr.is_null() {
        return alloc_slow(layout, zeroed);
    }
    LIVE.store(live, Relaxed);
    ptr
}

// SAFETY: the caller upholds the allocation contract for `layout`; `allocate` found the new
// live total above `NEXT_CHECK`, so pressure is due or it is a new window peak.
#[cold]
#[inline(never)]
unsafe fn alloc_checked_slow(layout: Layout, zeroed: bool, size: usize) -> *mut u8 {
    pressure_slow(size);
    // SAFETY: the caller upholds the allocation contract for `layout`.
    let ptr = raw_alloc(layout, zeroed);
    if ptr.is_null() {
        return alloc_slow(layout, zeroed);
    }
    let live = LIVE.load(Relaxed).wrapping_add(size);
    LIVE.store(live, Relaxed);
    record_peak(live);
    ptr
}

// SAFETY: the caller upholds the allocation contract for `layout`; the first attempt already
// returned null, so no block was handed out.
#[cold]
#[inline(never)]
unsafe fn alloc_slow(layout: Layout, zeroed: bool) -> *mut u8 {
    let size = layout.size();
    let ptr = if round(size) {
        // SAFETY: the caller upholds the allocation contract for `layout`.
        raw_alloc(layout, zeroed)
    } else {
        std::ptr::null_mut()
    };
    if ptr.is_null() {
        NULLS.fetch_add(1, Relaxed);
    } else {
        let live = LIVE.load(Relaxed).wrapping_add(size);
        LIVE.store(live, Relaxed);
        record_peak(live);
    }
    ptr
}

// SAFETY: `ptr` is live with `layout`, `new_size` upholds `realloc`'s contract, and the first
// attempt returned null, so `ptr` is still allocated as it was.
#[cold]
#[inline(never)]
unsafe fn realloc_retry(ptr: *mut u8, layout: Layout, new_size: usize, grows: usize) -> *mut u8 {
    if !round(grows) {
        return std::ptr::null_mut();
    }
    raw_realloc(ptr, layout, new_size)
}

#[cold]
#[inline(never)]
fn pressure_slow(size: usize) {
    let trigger = TRIGGER.load(Relaxed);
    if trigger != usize::MAX && LIVE.load(Relaxed).saturating_add(size) > trigger {
        round(size);
    }
}

#[inline(always)]
fn record_peak(live: usize) {
    // One thread, so a load and a rarely-taken store replace two read-modify-writes.
    // PEAK_WINDOW <= PEAK always, so a new window peak covers a new lifetime peak.
    if live > PEAK_WINDOW.load(Relaxed) {
        record_peak_slow(live);
    }
}

#[cold]
#[inline(never)]
fn record_peak_slow(live: usize) {
    PEAK_WINDOW.store(live, Relaxed);
    if live > PEAK.load(Relaxed) {
        PEAK.store(live, Relaxed);
    }
    sync_next_check();
}

#[inline]
fn sync_next_check() {
    NEXT_CHECK.store(
        PEAK_WINDOW.load(Relaxed).min(TRIGGER.load(Relaxed)),
        Relaxed,
    );
}

#[cold]
#[inline(never)]
fn released_budget_slow(live: usize) {
    let budget = BUDGET.load(Relaxed);
    // Back under the budget by a step: the next crossing of it gets a round of its own, but
    // hovering at it does not run one per allocation. With the budget off both stay usize::MAX.
    if budget != usize::MAX && live.saturating_add(STEP) < budget && TRIGGER.load(Relaxed) != budget
    {
        TRIGGER.store(budget, Relaxed);
        REARM.store(false, Relaxed);
        sync_next_check();
    }
}

// Runs the hook once, outside System (so it may free), and never inside itself: what a round
// allocates goes straight through. Returns whether it ran.
#[cold]
#[inline(never)]
fn round(size: usize) -> bool {
    let hook = HOOK.load(Relaxed);
    if hook.is_null() || IN_ROUND.swap(true, Relaxed) {
        return false;
    }
    // SAFETY: HOOK only ever holds a `fn() -> usize` or null, both stored by `set_hook`, and
    // null returned above.
    let hook: fn() -> usize = unsafe { std::mem::transmute::<*mut (), fn() -> usize>(hook) };
    let before = LIVE.load(Relaxed);
    let _ = std::panic::catch_unwind(hook); // an allocator must not unwind
    let after = LIVE.load(Relaxed);
    ROUNDS.fetch_add(1, Relaxed);
    FREED.fetch_add(before.saturating_sub(after), Relaxed);
    let budget = BUDGET.load(Relaxed);
    if after.saturating_add(size) <= budget {
        RESCUED.fetch_add(1, Relaxed);
        TRIGGER.store(budget, Relaxed);
        REARM.store(false, Relaxed);
    } else {
        TRIGGER.store(after.saturating_add(size).saturating_add(STEP), Relaxed);
        REARM.store(true, Relaxed);
    }
    sync_next_check();
    IN_ROUND.store(false, Relaxed);
    true
}

/// What memory pressure calls: boa's forced swap round once a code store is installed
/// (boa_code_store.rs), else nothing.
pub fn set_hook(hook: Option<fn() -> usize>) {
    HOOK.store(hook.map_or(std::ptr::null_mut(), |f| f as *mut ()), Relaxed);
}

/// Bytes of wasm linear memory this instance holds, which only ever grows: the pages behind
/// a freed allocation stay charged to the isolate.
pub fn wasm_memory_bytes() -> usize {
    core::arch::wasm32::memory_size(0) * 65536
}

/// Live bytes past which an allocation first runs a swap round; usize::MAX turns it off.
/// Set under the current live bytes, the next allocation runs one.
pub fn set_budget(bytes: usize) {
    BUDGET.store(bytes, Relaxed);
    TRIGGER.store(bytes, Relaxed);
    REARM.store(false, Relaxed);
    sync_next_check();
}

/// Starts a new diagnostic peak window without changing the lifetime high-water mark.
pub fn reset_peak_window() {
    PEAK_WINDOW.store(LIVE.load(Relaxed), Relaxed);
    sync_next_check();
}

#[inline(never)]
fn push_stat(out: &mut String, name: &str, value: i64) {
    use core::fmt::Write as _;
    if out.len() > 1 {
        out.push(',');
    }
    let _ = write!(out, "\"{name}\":{value}");
}

/// The allocator's gauges as JSON, for Kitesurf.getMemoryStats (`bridge.swapAlloc`): live
/// bytes, the budget (-1 when off), and what the rounds it ran did.
#[inline(never)]
pub fn stats_json() -> String {
    let budget = BUDGET.load(Relaxed);
    // SAFETY: a read between allocator calls on the one thread.
    let slab_page_bytes = unsafe { (*SLABS.0.get()).page_bytes() } as i64;
    // Written field by field rather than as one wide format!: that macro expands to enough IR
    // to overflow LLVM's function pass manager at codegen-units=1.
    let mut out = String::with_capacity(256);
    out.push('{');
    push_stat(&mut out, "liveBytes", LIVE.load(Relaxed) as i64);
    push_stat(
        &mut out,
        "budgetBytes",
        if budget == usize::MAX {
            -1
        } else {
            budget as i64
        },
    );
    push_stat(&mut out, "rounds", ROUNDS.load(Relaxed) as i64);
    push_stat(&mut out, "rescued", RESCUED.load(Relaxed) as i64);
    push_stat(&mut out, "freedBytes", FREED.load(Relaxed) as i64);
    push_stat(&mut out, "failedAllocs", NULLS.load(Relaxed) as i64);
    push_stat(&mut out, "peakLiveBytes", PEAK_WINDOW.load(Relaxed) as i64);
    push_stat(&mut out, "lifetimePeakLiveBytes", PEAK.load(Relaxed) as i64);
    push_stat(&mut out, "wasmBytes", wasm_memory_bytes() as i64);
    push_stat(&mut out, "slabPageBytes", slab_page_bytes);
    // The profiler already requests these gauges twice per page, before its isolate is retired.
    // Capture the gauges before allocating the timing payload for the same reply.
    #[cfg(hotpath_wasm)]
    {
        out.push_str(",\"hotpath\":");
        out.push_str(&hotpath::drain());
    }
    out.push('}');
    out
}
