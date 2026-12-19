// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Epoch-guarded element leases for small V8 TypedArrays and dense Arrays.
//!
//! Snapshots are guarded by the Boa-visible epoch so any V8-crossing call that may mutate
//! the object invalidates them. Dirty writes are transactional: every path that can observe
//! V8 state flushes them back through one bulk writeback call per slot before the epoch bump.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU32, Ordering};

use boa_engine::builtins::proxy::{HostIndexKind, HostNumericLease};
use boa_engine::value::JsVariant;
use boa_engine::{Context, JsObject, JsResult, JsValue as BoaValue};

use super::boa_bridge::{
    boa_lease_mark_dirty, boa_to_v8_epoch, fast_v8_slot, index_leases_live, mark_index_lease_live,
    read_v8_handle_slots, ret_meta_load, ret_meta_set, v8_arr_writeback, v8_index_snapshot,
    v8_ta_writeback, v8_lease_state, weak_boa_cached_value, with_v8_lease,
};

const IDX_LEASE_SLOTS: usize = 64;
pub(crate) const IDX_LEASE_MAX: usize = 256;
const IDX_META_WORD: usize = 8;
const IDX_STATE_WORD: usize = 9;
const IDX_BUF_WORD: usize = 7;
const IDX_PROBE_FLAG: u32 = 0x0100_0000;
const IDX_PRISTINE_SET_FLAG: u32 = 0x0200_0000;
const IDX_PROBE_MODE_LEN: u32 = 1;
const IDX_PROBE_MODE_BYTE_LEN: u32 = 2;
const IDX_PROBE_UNKNOWN: u8 = 0;
const IDX_PROBE_TYPED: u8 = 1;
const IDX_PROBE_OTHER: u8 = 2;
const IDX_HINT_SLOTS: usize = 64;
pub(crate) const IDX_KIND_F32: u8 = 1;
pub(crate) const IDX_KIND_I32: u8 = 2;
pub(crate) const IDX_KIND_U8: u8 = 3;
pub(crate) const IDX_KIND_U32: u8 = 4;
pub(crate) const IDX_KIND_F64: u8 = 5;
pub(crate) const IDX_KIND_I8: u8 = 6;
pub(crate) const IDX_KIND_U16: u8 = 7;
pub(crate) const IDX_KIND_I16: u8 = 8;
pub(crate) const IDX_KIND_CLAMP: u8 = 9;
pub(crate) const IDX_KIND_ARRAY: u8 = 10;
pub(crate) const IDX_KIND_V8_OBJ_ARRAY: u8 = 11;
// 256 f64 elements as two u32 words each; sized for the Float32Array(256) cap.
static BRIDGE_IDX_BUF: [AtomicU32; 512] = [const { AtomicU32::new(0) }; 512];

pub(crate) fn buf_ptr() -> usize {
    BRIDGE_IDX_BUF.as_ptr() as usize
}

enum IdxLeaseData {
    Empty,
    Numbers(Box<[f64]>),
    WeakObjs(Box<[u64]>),
}

struct IdxLeaseSlot {
    slot: u32,
    epoch: u32,
    kind: u8,
    len: u16,
    buf_id: u32,
    dirty: bool,
    hits: u32,
    cooldown: u8,
    pristine: bool,
    pristine_set: bool,
    data: IdxLeaseData,
}

struct IdxLeaseTable {
    buckets: [Option<Box<IdxLeaseSlot>>; IDX_LEASE_SLOTS],
}

impl IdxLeaseTable {
    const fn new() -> Self {
        Self {
            buckets: [const { None }; IDX_LEASE_SLOTS],
        }
    }
}
thread_local! {
    static IDX_LEASES: RefCell<IdxLeaseTable> = const { RefCell::new(IdxLeaseTable::new()) };
    static IDX_LIVE: Cell<bool> = const { Cell::new(false) };
    static IDX_DIRTY: Cell<bool> = const { Cell::new(false) };
    static IDX_SLOT_HINTS: RefCell<[(u64, u8); IDX_HINT_SLOTS]> =
        const { RefCell::new([(0, 0); IDX_HINT_SLOTS]) };
}

fn idx_hint_bucket(handle: u64) -> usize {
    (((handle as u32).wrapping_mul(0x9e37_79b1) >> 26) as usize) & (IDX_HINT_SLOTS - 1)
}

fn slot_hint(handle: u64) -> u8 {
    IDX_SLOT_HINTS.with(|cell| {
        let entry = cell.borrow()[idx_hint_bucket(handle)];
        if entry.0 == handle {
            entry.1
        } else {
            IDX_PROBE_UNKNOWN
        }
    })
}

fn set_slot_hint(handle: u64, state: u8) {
    IDX_SLOT_HINTS.with(|cell| {
        cell.borrow_mut()[idx_hint_bucket(handle)] = (handle, state);
    });
}

fn idx_elem_size(kind: u8) -> u32 {
    match kind {
        IDX_KIND_F64 => 8,
        IDX_KIND_F32 | IDX_KIND_I32 | IDX_KIND_U32 => 4,
        IDX_KIND_U16 | IDX_KIND_I16 => 2,
        _ => 1,
    }
}

fn idx_lease_typed_meta(slot: u32) -> Option<(u8, u16, bool)> {
    if !index_leases_live() {
        return None;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    IDX_LEASES.with(|cell| {
        let table = cell.borrow();
        let b = table.buckets[idx_bucket(slot)].as_ref()?;
        (b.slot == slot && b.epoch == epoch && b.kind != 0).then_some((b.kind, b.len, b.pristine))
    })
}

fn decode_index_snapshot(r: f64, pristine: u32, buf_id: u32) -> Option<(u8, u16, u32, bool, bool)> {
    let enc = if r.is_finite() { r as u32 } else { return None };
    if enc == 0 {
        return None;
    }
    let kind = (enc & 0xff) as u8;
    let len = ((enc >> 8) & 0xff_ffff) as u16;
    if !(IDX_KIND_F32..=IDX_KIND_V8_OBJ_ARRAY).contains(&kind)
        || len == 0
        || usize::from(len) > IDX_LEASE_MAX
    {
        return None;
    }
    let buf_id = if kind >= IDX_KIND_ARRAY {
        0
    } else if buf_id != 0 {
        buf_id
    } else {
        return None;
    };
    Some((
        kind,
        len,
        buf_id,
        pristine & 1 != 0,
        pristine & IDX_PRISTINE_SET_FLAG != 0,
    ))
}

#[inline]
fn load_snapshot_bits(i: usize) -> u64 {
    let lo = BRIDGE_IDX_BUF[i * 2].load(Ordering::Relaxed);
    let hi = BRIDGE_IDX_BUF[i * 2 + 1].load(Ordering::Relaxed);
    (u64::from(hi) << 32) | u64::from(lo)
}

fn fill_snapshot_nums(buf: &mut [f64], n: usize) {
    for (i, dst) in buf.iter_mut().take(n).enumerate() {
        *dst = f64::from_bits(load_snapshot_bits(i));
    }
}

fn write_bucket_bits(vals: &[f64], len: usize) {
    for (i, &val) in vals[..len].iter().enumerate() {
        let bits = val.to_bits();
        BRIDGE_IDX_BUF[i * 2].store(bits as u32, Ordering::Relaxed);
        BRIDGE_IDX_BUF[i * 2 + 1].store((bits >> 32) as u32, Ordering::Relaxed);
    }
}

fn fill_snapshot_objs(buf: &mut [u64], n: usize) {
    for (i, dst) in buf.iter_mut().take(n).enumerate() {
        *dst = f64::from_bits(load_snapshot_bits(i)) as u64;
    }
}

// Stores a fresh snapshot, reusing the bucket's existing boxed buffer when its length matches.
fn store_snapshot_lease(
    slot: u32,
    epoch: u32,
    kind: u8,
    len: u16,
    buf_id: u32,
    pristine: bool,
    pristine_set: bool,
) {
    let n = usize::from(len);
    let object_array = kind == IDX_KIND_V8_OBJ_ARRAY;
    let bi = idx_bucket(slot);
    IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        let bucket = table.buckets[bi].get_or_insert_with(|| {
            Box::new(IdxLeaseSlot {
                slot,
                epoch,
                kind: 0,
                len: 0,
                buf_id: 0,
                dirty: false,
                hits: 0,
                cooldown: 0,
                pristine: false,
                pristine_set: false,
                data: IdxLeaseData::Empty,
            })
        });
        bucket.slot = slot;
        bucket.epoch = epoch;
        bucket.kind = kind;
        bucket.len = len;
        bucket.buf_id = buf_id;
        bucket.dirty = false;
        bucket.hits = 0;
        bucket.cooldown = 0;
        bucket.pristine = pristine;
        bucket.pristine_set = pristine_set;
        let reused = match &mut bucket.data {
            IdxLeaseData::Numbers(buf) if !object_array && buf.len() == n => {
                fill_snapshot_nums(buf, n);
                true
            }
            IdxLeaseData::WeakObjs(buf) if object_array && buf.len() == n => {
                fill_snapshot_objs(buf, n);
                true
            }
            _ => false,
        };
        if !reused {
            if object_array {
                let mut objs = Vec::with_capacity(n);
                for i in 0..n {
                    objs.push(f64::from_bits(load_snapshot_bits(i)) as u64);
                }
                bucket.data = IdxLeaseData::WeakObjs(objs.into_boxed_slice());
            } else {
                let mut nums = Vec::with_capacity(n);
                for i in 0..n {
                    nums.push(f64::from_bits(load_snapshot_bits(i)));
                }
                bucket.data = IdxLeaseData::Numbers(nums.into_boxed_slice());
            }
        }
        IDX_LIVE.with(|c| c.set(true));
        mark_index_lease_live();
    });
}

fn store_index_lease(
    slot: u32,
    epoch: u32,
    kind: u8,
    len: u16,
    buf_id: u32,
    pristine: bool,
    pristine_set: bool,
    data: IdxLeaseData,
) {
    let bi = idx_bucket(slot);
    IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        let bucket = table.buckets[bi].get_or_insert_with(|| {
            Box::new(IdxLeaseSlot {
                slot,
                epoch,
                kind: 0,
                len: 0,
                buf_id: 0,
                dirty: false,
                hits: 0,
                cooldown: 0,
                pristine: false,
                pristine_set: false,
                data: IdxLeaseData::Empty,
            })
        });
        bucket.slot = slot;
        bucket.epoch = epoch;
        bucket.kind = kind;
        bucket.len = len;
        bucket.buf_id = buf_id;
        bucket.dirty = false;
        bucket.hits = 0;
        bucket.cooldown = 0;
        bucket.pristine = pristine;
        bucket.pristine_set = pristine_set;
        bucket.data = data;
        IDX_LIVE.with(|c| c.set(true));
        mark_index_lease_live();
    });
}

fn idx_buf_aliased(slot: u32, epoch: u32, buf_id: u32) -> bool {
    buf_id != 0
        && IDX_LEASES.with(|cell| {
            let table = cell.borrow();
            table.buckets.iter().flatten().any(|b| {
                b.kind != 0
                    && b.kind < IDX_KIND_ARRAY
                    && b.buf_id == buf_id
                    && b.slot != slot
                    && b.epoch == epoch
            })
        })
}

fn idx_buf_dirty_aliased(slot: u32, buf_id: u32) -> bool {
    buf_id != 0
        && IDX_LEASES.with(|cell| {
            let table = cell.borrow();
            table.buckets.iter().flatten().any(|b| {
                b.dirty
                    && b.kind >= IDX_KIND_F32
                    && b.kind < IDX_KIND_ARRAY
                    && b.buf_id == buf_id
                    && b.slot != slot
            })
        })
}

fn drop_alias_buckets(table: &mut IdxLeaseTable, keep_bi: usize, buf_id: u32) {
    if buf_id == 0 {
        return;
    }
    for (j, other) in table.buckets.iter_mut().enumerate() {
        if j == keep_bi {
            continue;
        }
        let Some(o) = other.as_mut() else {
            continue;
        };
        if o.kind >= IDX_KIND_F32 && o.kind < IDX_KIND_ARRAY && o.buf_id == buf_id {
            o.data = IdxLeaseData::Empty;
            o.dirty = false;
        }
    }
}

pub(crate) fn try_typed_slot_buf_id(slot: u32) -> Option<u32> {
    if !index_leases_live() {
        return None;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    IDX_LEASES.with(|cell| {
        let table = cell.borrow();
        let b = table.buckets[idx_bucket(slot)].as_ref()?;
        (b.slot == slot
            && b.epoch == epoch
            && b.kind >= IDX_KIND_F32
            && b.kind < IDX_KIND_ARRAY
            && b.pristine
            && b.buf_id != 0)
            .then_some(b.buf_id)
    })
}

pub(crate) fn has_dirty_buf_id(buf_id: u32) -> bool {
    if buf_id == 0 || !IDX_DIRTY.with(Cell::get) {
        return false;
    }
    IDX_LEASES.with(|cell| {
        cell.borrow().buckets.iter().flatten().any(|b| {
            b.dirty && b.kind >= IDX_KIND_F32 && b.kind < IDX_KIND_ARRAY && b.buf_id == buf_id
        })
    })
}

pub(crate) fn flush_dirty_buf_id(buf_id: u32) {
    if buf_id == 0 || !IDX_DIRTY.with(Cell::get) {
        return;
    }
    for bi in 0..IDX_LEASE_SLOTS {
        let pending = IDX_LEASES.with(|cell| {
            let mut table = cell.borrow_mut();
            let slot = table.buckets[bi].as_mut()?;
            if slot.kind < IDX_KIND_F32
                || slot.kind >= IDX_KIND_ARRAY
                || slot.buf_id != buf_id
                || !slot.dirty
            {
                return None;
            }
            slot.dirty = false;
            let IdxLeaseData::Numbers(vals) = &slot.data else {
                return None;
            };
            let len = usize::from(slot.len).min(vals.len());
            write_bucket_bits(vals, len);
            Some((slot.slot, slot.len))
        });
        if let Some((slot_id, len)) = pending {
            let _ = v8_ta_writeback(slot_id, u32::from(len));
        }
    }
    let still_dirty = IDX_LEASES.with(|cell| {
        cell.borrow().buckets.iter().flatten().any(|b| b.dirty)
    });
    IDX_DIRTY.with(|c| c.set(still_dirty));
}

pub(crate) fn flush_and_drop_buf_id(buf_id: u32, keep_slot: Option<u32>) {
    if buf_id == 0 || !IDX_LIVE.with(Cell::get) {
        return;
    }
    flush_dirty_buf_id(buf_id);
    IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        for slot in table.buckets.iter_mut().flatten() {
            if slot.kind == 0 || slot.kind >= IDX_KIND_ARRAY || slot.buf_id != buf_id {
                continue;
            }
            if keep_slot == Some(slot.slot) {
                continue;
            }
            slot.kind = 0;
            slot.len = 0;
            slot.buf_id = 0;
            slot.pristine = false;
            slot.pristine_set = false;
            slot.dirty = false;
        }
    });
}

pub(crate) fn drop_buf_id_data(buf_id: u32, keep_slot: Option<u32>) {
    if buf_id == 0 || !IDX_LIVE.with(Cell::get) {
        return;
    }
    IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        for slot in table.buckets.iter_mut().flatten() {
            if slot.kind == 0 || slot.kind >= IDX_KIND_ARRAY || slot.buf_id != buf_id {
                continue;
            }
            if keep_slot == Some(slot.slot) {
                continue;
            }
            slot.data = IdxLeaseData::Empty;
            slot.dirty = false;
        }
    });
}

pub(crate) fn record_packed_typed_snapshot(slot: u32, kind_len: u32, buf_id: u32) {
    let kind = (kind_len & 0xff) as u8;
    let len = ((kind_len >> 8) & 0xffff) as u16;
    let pristine_set = kind_len & IDX_PRISTINE_SET_FLAG != 0;
    if !(IDX_KIND_F32..IDX_KIND_ARRAY).contains(&kind)
        || len == 0
        || usize::from(len) > IDX_LEASE_MAX
        || buf_id == 0
    {
        return;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return;
    }
    // Never flush here: flushing writes to BRIDGE_IDX_BUF and would clobber the packed snapshot.
    if has_dirty_buf_id(buf_id) {
        return;
    }
    let bi = idx_bucket(slot);
    let bucket_dirty_conflict = IDX_LEASES.with(|cell| {
        cell.borrow().buckets[bi].as_ref().is_some_and(|b| {
            b.dirty && b.kind != 0 && (b.slot != slot || b.buf_id != buf_id)
        })
    });
    if bucket_dirty_conflict {
        return;
    }
    store_snapshot_lease(slot, epoch, kind, len, buf_id, true, pristine_set);
}

// Local same-kind TypedArray.set between live leases; returns false to fall back to V8.
pub(crate) fn try_local_typed_set(
    dst_slot: u32,
    src_slot: u32,
    offset: f64,
    has_offset: u32,
) -> bool {
    if !index_leases_live() {
        return false;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return false;
    }
    let off = if has_offset == 0 {
        0usize
    } else if offset.is_finite()
        && offset >= 0.0
        && offset.fract() == 0.0
        && offset <= IDX_LEASE_MAX as f64
    {
        offset as usize
    } else {
        return false;
    };
    let dst_bi = idx_bucket(dst_slot);
    let src_bi = idx_bucket(src_slot);
    let outcome = IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        let (dst_buf_id, src_buf_id, dst_len, src_len) = {
            let Some(d) = table.buckets[dst_bi].as_ref() else {
                return 0u8;
            };
            if d.slot != dst_slot
                || d.epoch != epoch
                || d.kind < IDX_KIND_F32
                || d.kind >= IDX_KIND_ARRAY
                || !d.pristine
                || !d.pristine_set
                || d.buf_id == 0
                || !matches!(d.data, IdxLeaseData::Numbers(_))
            {
                return 0;
            }
            let Some(s) = table.buckets[src_bi].as_ref() else {
                return 0;
            };
            if s.slot != src_slot
                || s.epoch != epoch
                || s.kind != d.kind
                || !s.pristine
                || s.buf_id == 0
                || !matches!(s.data, IdxLeaseData::Numbers(_))
            {
                return 0;
            }
            (
                d.buf_id,
                s.buf_id,
                usize::from(d.len),
                usize::from(s.len),
            )
        };
        let Some(end) = off.checked_add(src_len) else {
            return 0;
        };
        if end > dst_len {
            return 0;
        }
        let dirty_dst_alias = table.buckets.iter().enumerate().any(|(j, b)| {
            j != dst_bi
                && b.as_ref().is_some_and(|b| {
                    b.dirty
                        && b.kind >= IDX_KIND_F32
                        && b.kind < IDX_KIND_ARRAY
                        && b.buf_id == dst_buf_id
                })
        });
        if dirty_dst_alias {
            return 0;
        }
        if src_buf_id != dst_buf_id {
            let dirty_src_alias = table.buckets.iter().enumerate().any(|(j, b)| {
                j != src_bi
                    && b.as_ref().is_some_and(|b| {
                        b.dirty
                            && b.kind >= IDX_KIND_F32
                            && b.kind < IDX_KIND_ARRAY
                            && b.buf_id == src_buf_id
                    })
            });
            if dirty_src_alias {
                return 0;
            }
        } else if dst_slot != src_slot
            && table.buckets[dst_bi].as_ref().is_some_and(|d| d.dirty)
        {
            return 0;
        }
        if dst_bi == src_bi {
            return 1;
        }
        {
            let (dst_side, src_side) = if dst_bi < src_bi {
                let (left, right) = table.buckets.split_at_mut(src_bi);
                (&mut left[dst_bi], &right[0])
            } else {
                let (left, right) = table.buckets.split_at_mut(dst_bi);
                (&mut right[0], &left[src_bi])
            };
            let Some(dst_entry) = dst_side.as_mut() else {
                return 0;
            };
            let Some(src_entry) = src_side.as_ref() else {
                return 0;
            };
            let (IdxLeaseData::Numbers(dst_vals), IdxLeaseData::Numbers(src_vals)) =
                (&mut dst_entry.data, &src_entry.data)
            else {
                return 0;
            };
            if src_len > src_vals.len() || end > dst_vals.len() {
                return 0;
            }
            dst_vals[off..end].copy_from_slice(&src_vals[..src_len]);
            dst_entry.dirty = true;
        }
        drop_alias_buckets(&mut table, dst_bi, dst_buf_id);
        2
    });
    if outcome == 0 {
        return false;
    }
    if outcome == 2 {
        IDX_DIRTY.with(|c| c.set(true));
        boa_lease_mark_dirty();
    }
    true
}

#[inline]
fn idx_kind_to_host(kind: u8) -> Option<HostIndexKind> {
    match kind {
        IDX_KIND_F32 => Some(HostIndexKind::F32),
        IDX_KIND_F64 => Some(HostIndexKind::F64),
        IDX_KIND_I32 => Some(HostIndexKind::I32),
        IDX_KIND_U32 => Some(HostIndexKind::U32),
        IDX_KIND_U8 => Some(HostIndexKind::U8),
        IDX_KIND_I8 => Some(HostIndexKind::I8),
        IDX_KIND_U16 => Some(HostIndexKind::U16),
        IDX_KIND_I16 => Some(HostIndexKind::I16),
        IDX_KIND_CLAMP => Some(HostIndexKind::Uint8Clamped),
        IDX_KIND_ARRAY => Some(HostIndexKind::DenseArray),
        _ => None,
    }
}

#[inline]
fn idx_bucket(slot: u32) -> usize {
    (slot as usize) & (IDX_LEASE_SLOTS - 1)
}

fn idx_lease_meta(slot: u32) -> Option<(u8, u16)> {
    if !index_leases_live() {
        return None;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    IDX_LEASES.with(|cell| {
        let table = cell.borrow();
        let b = table.buckets[idx_bucket(slot)].as_ref()?;
        (b.slot == slot && b.epoch == epoch && b.kind != 0).then_some((b.kind, b.len))
    })
}

fn idx_lease_set_value(slot: u32, idx: u32, val: f64) -> Option<bool> {
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        let bi = idx_bucket(slot);
        let buf_id;
        {
            let b = table.buckets[bi].as_mut()?;
            if b.slot != slot || b.epoch != epoch || b.kind == 0 || idx >= u32::from(b.len) {
                return None;
            }
            let IdxLeaseData::Numbers(vals) = &mut b.data else {
                return None;
            };
            vals[idx as usize] = val;
            b.dirty = true;
            buf_id = b.buf_id;
        }
        drop_alias_buckets(&mut table, bi, buf_id);
        IDX_DIRTY.with(|c| c.set(true));
        boa_lease_mark_dirty();
        Some(true)
    })
}

fn ensure_index_lease(slot: u32, ctx: &mut Context) -> bool {
    let bi = idx_bucket(slot);
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return false;
    }
    let mut skip = false;
    let needs_flush = IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        match table.buckets[bi].as_mut() {
            Some(b) if b.epoch == epoch && b.slot != slot && b.dirty => true,
            Some(b) if b.slot == slot && b.epoch != epoch && b.kind == IDX_KIND_V8_OBJ_ARRAY => {
                if b.cooldown > 0 {
                    b.cooldown -= 1;
                    b.epoch = epoch;
                    b.kind = 0;
                    b.pristine = false;
                    b.pristine_set = false;
                    skip = true;
                } else if b.hits <= 1 {
                    b.cooldown = 255;
                    b.epoch = epoch;
                    b.kind = 0;
                    b.pristine = false;
                    b.pristine_set = false;
                    skip = true;
                }
                false
            }
            Some(b) if b.slot == slot && b.epoch == epoch && b.kind == 0 && b.cooldown > 0 => {
                skip = true;
                false
            }
            Some(b) if b.slot == slot && b.epoch != epoch && b.kind == 0 && b.cooldown > 0 => {
                b.cooldown -= 1;
                b.epoch = epoch;
                skip = true;
                false
            }
            _ => false,
        }
    });
    if skip {
        return false;
    }
    if needs_flush {
        super::boa_bridge::flush_boa_to_v8_leases();
    }
    let (r, pristine, buf_id) = with_v8_lease(ctx, || {
        ret_meta_set(IDX_STATE_WORD, 0);
        let r = v8_index_snapshot(slot);
        let pristine = ret_meta_load(IDX_META_WORD);
        let buf_id = ret_meta_load(IDX_BUF_WORD);
        (r, pristine, buf_id)
    });
    let Some((kind, len, buf_id, pristine, pristine_set)) =
        decode_index_snapshot(r, pristine, buf_id)
    else {
        return false;
    };
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return false;
    }
    if idx_buf_dirty_aliased(slot, buf_id) {
        super::boa_bridge::flush_boa_to_v8_leases();
        return false;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return false;
    }
    store_snapshot_lease(slot, epoch, kind, len, buf_id, pristine, pristine_set);
    true
}

enum IdxReadHit {
    Undefined,
    Number(f64),
    WeakObj(u64),
    OutOfBounds,
}

fn index_value(slot: u32, idx: u32) -> Option<IdxReadHit> {
    if !index_leases_live() {
        return None;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    let bi = idx_bucket(slot);
    IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        let b = table.buckets[bi].as_mut()?;
        if b.slot != slot || b.epoch != epoch || b.kind == 0 {
            return None;
        }
        if b.kind == IDX_KIND_V8_OBJ_ARRAY {
            b.hits = b.hits.saturating_add(1);
        }
        if idx < u32::from(b.len) {
            match &b.data {
                IdxLeaseData::Numbers(vals) => Some(IdxReadHit::Number(vals[idx as usize])),
                IdxLeaseData::WeakObjs(vals) => Some(IdxReadHit::WeakObj(vals[idx as usize])),
                IdxLeaseData::Empty => None,
            }
        } else if b.kind < IDX_KIND_ARRAY {
            Some(IdxReadHit::Undefined)
        } else {
            Some(IdxReadHit::OutOfBounds)
        }
    })
}

pub(crate) fn try_index_get(slot: u32, idx: u32, ctx: &mut Context) -> Option<BoaValue> {
    let mut hit = index_value(slot, idx);
    if hit.is_none() && idx < IDX_LEASE_MAX as u32 && ensure_index_lease(slot, ctx) {
        hit = index_value(slot, idx);
    }
    match hit? {
        IdxReadHit::Undefined => Some(BoaValue::undefined()),
        IdxReadHit::Number(n) => Some(BoaValue::from(n)),
        IdxReadHit::WeakObj(h) => weak_boa_cached_value(h, ctx),
        IdxReadHit::OutOfBounds => None,
    }
}

pub(crate) fn try_index_length(slot: u32) -> Option<BoaValue> {
    let (kind, len, pristine) = idx_lease_typed_meta(slot)?;
    if kind == IDX_KIND_V8_OBJ_ARRAY || (kind < IDX_KIND_ARRAY && pristine) {
        return Some(BoaValue::from(u32::from(len)));
    }
    None
}

pub(crate) fn try_index_byte_length(slot: u32) -> Option<BoaValue> {
    let (kind, len, pristine) = idx_lease_typed_meta(slot)?;
    if kind < IDX_KIND_ARRAY && pristine {
        return Some(BoaValue::from(u32::from(len) * idx_elem_size(kind)));
    }
    None
}

pub(crate) fn try_probe_typed_len_props(
    handle: u64,
    slot: u32,
    byte_length: bool,
    ctx: &mut Context,
) -> Option<BoaValue> {
    if byte_length {
        if let Some(v) = try_index_byte_length(slot) {
            return Some(v);
        }
    } else if let Some(v) = try_index_length(slot) {
        return Some(v);
    }
    if slot_hint(handle) == IDX_PROBE_OTHER {
        return None;
    }
    let mode = if byte_length {
        IDX_PROBE_MODE_BYTE_LEN
    } else {
        IDX_PROBE_MODE_LEN
    };
    let (r, meta, buf_id) = with_v8_lease(ctx, || {
        ret_meta_set(IDX_STATE_WORD, mode);
        let r = v8_index_snapshot(slot);
        let meta = ret_meta_load(IDX_META_WORD);
        let buf_id = ret_meta_load(IDX_BUF_WORD);
        ret_meta_set(IDX_STATE_WORD, 0);
        (r, meta, buf_id)
    });
    if meta & IDX_PROBE_FLAG == 0 {
        if !r.is_finite() {
            set_slot_hint(handle, IDX_PROBE_OTHER);
            return None;
        }
        set_slot_hint(handle, IDX_PROBE_TYPED);
        return Some(BoaValue::from(r));
    }
    if !r.is_finite() {
        return None;
    }
    set_slot_hint(handle, IDX_PROBE_TYPED);
    let kind = (meta & 0xff) as u8;
    let len = ((meta >> 8) & 0xffff) as u16;
    let pristine_set = meta & IDX_PRISTINE_SET_FLAG != 0;
    let epoch = boa_to_v8_epoch();
    // Length probes never install an object-array lease; index reads own churn tracking.
    if !byte_length && kind == IDX_KIND_V8_OBJ_ARRAY {
        return Some(BoaValue::from(r));
    }
    let can_store = epoch != 0
        && kind >= IDX_KIND_F32
        && kind < IDX_KIND_ARRAY
        && len >= 1
        && usize::from(len) <= IDX_LEASE_MAX
        && !idx_buf_dirty_aliased(slot, buf_id)
        && IDX_LEASES.with(|cell| {
            let table = cell.borrow();
            match table.buckets[idx_bucket(slot)].as_ref() {
                None => true,
                Some(b) => b.slot == slot || b.kind == 0 || b.epoch != epoch,
            }
        });
    if can_store {
        store_index_lease(
            slot,
            epoch,
            kind,
            len,
            buf_id,
            true,
            pristine_set,
            IdxLeaseData::Empty,
        );
    }
    Some(BoaValue::from(r))
}

fn boa_number_exact(v: &BoaValue) -> Option<f64> {
    match v.variant() {
        JsVariant::Integer32(i) => Some(f64::from(i)),
        JsVariant::Float64(r) => Some(r),
        _ => None,
    }
}

fn js_to_uint32(x: f64) -> u32 {
    if !x.is_finite() {
        return 0;
    }
    let t = x.trunc();
    if t >= 0.0 && t < 4294967296.0 {
        return t as u32;
    }
    if t < 0.0 && t > -4294967296.0 {
        return (t as i64) as u32;
    }
    let m = t % 4294967296.0;
    let m = if m < 0.0 { m + 4294967296.0 } else { m };
    if m >= 4294967296.0 || m < 0.0 {
        0
    } else {
        m as u32
    }
}

fn js_to_uint8_clamp(x: f64) -> u8 {
    if x.is_nan() || x <= 0.0 {
        return 0;
    }
    if x >= 255.0 {
        return 255;
    }
    let f = x.floor();
    let d = x - f;
    if d < 0.5 {
        f as u8
    } else if d > 0.5 {
        (f + 1.0) as u8
    } else {
        let fi = f as u8;
        if fi % 2 == 1 {
            fi + 1
        } else {
            fi
        }
    }
}

fn narrow_idx_value(kind: u8, n: f64) -> f64 {
    match kind {
        IDX_KIND_F32 => (n as f32) as f64,
        IDX_KIND_F64 | IDX_KIND_ARRAY => n,
        IDX_KIND_I32 => f64::from(js_to_uint32(n) as i32),
        IDX_KIND_U32 => f64::from(js_to_uint32(n)),
        IDX_KIND_U8 => f64::from(js_to_uint32(n) as u8),
        IDX_KIND_I8 => f64::from(js_to_uint32(n) as u8 as i8),
        IDX_KIND_U16 => f64::from(js_to_uint32(n) as u16),
        IDX_KIND_I16 => f64::from(js_to_uint32(n) as u16 as i16),
        IDX_KIND_CLAMP => f64::from(js_to_uint8_clamp(n)),
        _ => n,
    }
}

pub(crate) fn try_index_set(
    slot: u32,
    idx: u32,
    value: &BoaValue,
    ctx: &mut Context,
) -> Option<JsResult<bool>> {
    if idx >= IDX_LEASE_MAX as u32 {
        return None;
    }
    let bi = idx_bucket(slot);
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return None;
    }
    // Fast single-borrow hit when the slot is already leased and value is numeric.
    let fast = IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        let buf_id;
        {
            let b = table.buckets[bi].as_mut()?;
            if b.slot != slot || b.epoch != epoch || b.kind == 0 {
                return None;
            }
            if b.kind == IDX_KIND_V8_OBJ_ARRAY {
                return Some(2u8);
            }
            if idx >= u32::from(b.len) {
                return Some(if b.kind != IDX_KIND_ARRAY { 1u8 } else { 2u8 });
            }
            let IdxLeaseData::Numbers(vals) = &mut b.data else {
                return Some(2u8);
            };
            let Some(n) = boa_number_exact(value) else {
                return Some(3u8);
            };
            vals[idx as usize] = narrow_idx_value(b.kind, n);
            b.dirty = true;
            buf_id = b.buf_id;
        }
        drop_alias_buckets(&mut table, bi, buf_id);
        IDX_DIRTY.with(|c| c.set(true));
        boa_lease_mark_dirty();
        Some(1u8)
    });
    match fast {
        Some(1) => return Some(Ok(true)),
        Some(2) => return None,
        Some(3) => {
            super::boa_bridge::flush_boa_to_v8_leases();
            return None;
        }
        _ => {}
    }
    if !ensure_index_lease(slot, ctx) {
        return None;
    }
    let (kind, len) = idx_lease_meta(slot)?;
    if kind == IDX_KIND_V8_OBJ_ARRAY {
        return None;
    }
    if idx >= u32::from(len) {
        if kind != IDX_KIND_ARRAY {
            return Some(Ok(true));
        }
        return None;
    }
    let Some(n) = boa_number_exact(value) else {
        super::boa_bridge::flush_boa_to_v8_leases();
        return None;
    };
    let narrowed = narrow_idx_value(kind, n);
    idx_lease_set_value(slot, idx, narrowed).map(|ok| Ok(ok))
}

// Drops every index lease without writeback; only legal when no dirty slot is pending.
pub(crate) fn invalidate_all() {
    if !IDX_LIVE.with(Cell::get) {
        return;
    }
    IDX_LIVE.with(|c| c.set(false));
    IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        for b in table.buckets.iter_mut() {
            if let Some(slot) = b.as_mut() {
                if !slot.dirty {
                    slot.kind = 0;
                    slot.len = 0;
                    slot.buf_id = 0;
                    slot.pristine = false;
                    slot.pristine_set = false;
                }
            }
        }
    });
}

// Writes back every dirty slot through one bulk call per slot; clears dirty flags.
pub(crate) fn flush_dirty() -> bool {
    if !IDX_DIRTY.with(Cell::get) {
        return false;
    }
    let mut wrote = false;
    for bi in 0..IDX_LEASE_SLOTS {
        let pending = IDX_LEASES.with(|cell| {
            let mut table = cell.borrow_mut();
            let slot = table.buckets[bi].as_mut()?;
            if !slot.dirty {
                return None;
            }
            slot.dirty = false;
            let IdxLeaseData::Numbers(vals) = &slot.data else {
                return None;
            };
            let len = usize::from(slot.len).min(vals.len());
            for (i, &val) in vals[..len].iter().enumerate() {
                let bits = val.to_bits();
                BRIDGE_IDX_BUF[i * 2].store(bits as u32, Ordering::Relaxed);
                BRIDGE_IDX_BUF[i * 2 + 1].store((bits >> 32) as u32, Ordering::Relaxed);
            }
            Some((slot.slot, slot.kind, slot.len))
        });
        if let Some((slot_id, kind, len)) = pending {
            wrote = true;
            if kind == IDX_KIND_ARRAY {
                let _ = v8_arr_writeback(slot_id, u32::from(len));
            } else {
                let _ = v8_ta_writeback(slot_id, u32::from(len));
            }
        }
    }
    IDX_DIRTY.with(|c| c.set(false));
    wrote
}

struct TakenLeaseGuard {
    taken: [Option<(usize, Box<IdxLeaseSlot>)>; 8],
    count: usize,
}

impl Drop for TakenLeaseGuard {
    fn drop(&mut self) {
        let mut any_dirty = false;
        IDX_LEASES.with(|cell| {
            let mut table = cell.borrow_mut();
            for item in self.taken[..self.count].iter_mut() {
                if let Some((bi, slot)) = item.take() {
                    let dirty_buf = if slot.dirty {
                        any_dirty = true;
                        slot.buf_id
                    } else {
                        0
                    };
                    table.buckets[bi] = Some(slot);
                    if dirty_buf != 0 {
                        drop_alias_buckets(&mut table, bi, dirty_buf);
                    }
                }
            }
        });
        if any_dirty {
            IDX_DIRTY.with(|c| c.set(true));
            boa_lease_mark_dirty();
        }
    }
}

fn arm_index_lease_cf(slot: u32) -> bool {
    if v8_lease_state() != 0 {
        return false;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return false;
    }
    let bucket_busy = IDX_LEASES.with(|cell| {
        let table = cell.borrow();
        table.buckets[idx_bucket(slot)]
            .as_ref()
            .is_some_and(|b| b.dirty || (b.kind != 0 && b.epoch == epoch && b.slot != slot))
    });
    if bucket_busy {
        return false;
    }
    ret_meta_set(IDX_STATE_WORD, 0);
    let r = v8_index_snapshot(slot);
    let pristine = ret_meta_load(IDX_META_WORD);
    let buf_id = ret_meta_load(IDX_BUF_WORD);
    crate::js::dom_fastpath::arm_v8_ran();
    let Some((kind, len, buf_id, pristine, pristine_set)) =
        decode_index_snapshot(r, pristine, buf_id)
    else {
        return false;
    };
    if idx_buf_aliased(slot, epoch, buf_id) {
        return false;
    }
    store_snapshot_lease(slot, epoch, kind, len, buf_id, pristine, pristine_set);
    true
}

fn numeric_lease_ready(slot: u32, epoch: u32) -> bool {
    IDX_LEASES.with(|cell| {
        let table = cell.borrow();
        table.buckets[idx_bucket(slot)].as_ref().is_some_and(|b| {
            b.slot == slot
                && b.epoch == epoch
                && idx_kind_to_host(b.kind).is_some()
                && matches!(b.data, IdxLeaseData::Numbers(_))
        })
    })
}

// Grants temporary mutable slices to active numeric index leases for a pure numeric loop.
// Taking buckets into a RAII guard guarantees zero aliasing and restores slots on unwind.
pub(crate) fn with_numeric_leases(
    targets: &[&JsObject],
    f: &mut dyn FnMut(&mut [HostNumericLease<'_>]),
) -> bool {
    if targets.is_empty() || targets.len() > 8 {
        return false;
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return false;
    }
    let mut slots = [0u32; 8];
    for (i, target) in targets.iter().enumerate() {
        let Some(handle) = read_v8_handle_slots(target) else {
            return false;
        };
        let Some(slot) = fast_v8_slot(handle) else {
            return false;
        };
        slots[i] = slot;
    }
    for &slot in &slots[..targets.len()] {
        if !numeric_lease_ready(slot, epoch) && !arm_index_lease_cf(slot) {
            return false;
        }
    }
    let epoch = boa_to_v8_epoch();
    if epoch == 0 {
        return false;
    }
    let mut guard = TakenLeaseGuard {
        taken: [const { None }; 8],
        count: 0,
    };
    let ok = IDX_LEASES.with(|cell| {
        let mut table = cell.borrow_mut();
        let mut seen_bufs = [0u32; 8];
        for &slot in &slots[..targets.len()] {
            let bi = idx_bucket(slot);
            let Some(entry) = table.buckets[bi].take() else {
                return false;
            };
            let aliased = entry.buf_id != 0
                && seen_bufs[..guard.count].contains(&entry.buf_id);
            let valid = !aliased
                && entry.slot == slot
                && entry.epoch == epoch
                && idx_kind_to_host(entry.kind).is_some()
                && matches!(entry.data, IdxLeaseData::Numbers(_));
            seen_bufs[guard.count] = entry.buf_id;
            guard.taken[guard.count] = Some((bi, entry));
            guard.count += 1;
            if !valid {
                return false;
            }
        }
        true
    });
    if !ok {
        return false;
    }
    let n = guard.count;
    let mut dummy_dirty = [false; 8];
    let mut leases: [HostNumericLease<'_>; 8] = dummy_dirty.each_mut().map(|d| HostNumericLease {
        vals: &mut [],
        kind: HostIndexKind::DenseArray,
        dirty: d,
    });
    for (dst, entry) in leases[..n].iter_mut().zip(guard.taken[..n].iter_mut()) {
        let Some((_, slot)) = entry.as_mut() else {
            return false;
        };
        let Some(kind) = idx_kind_to_host(slot.kind) else {
            return false;
        };
        let IdxLeaseData::Numbers(vals) = &mut slot.data else {
            return false;
        };
        dst.vals = vals;
        dst.kind = kind;
        dst.dirty = &mut slot.dirty;
    }
    f(&mut leases[..n]);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reset_leases() {
        IDX_LEASES.with(|cell| {
            let mut table = cell.borrow_mut();
            for slot in table.buckets.iter_mut().flatten() {
                slot.kind = 0;
                slot.len = 0;
                slot.buf_id = 0;
                slot.dirty = false;
                slot.pristine = false;
                slot.pristine_set = false;
            }
        });
        IDX_DIRTY.with(|c| c.set(false));
        IDX_LIVE.with(|c| c.set(false));
    }

    fn put_buf_values(values: &[f64]) {
        for (i, &val) in values.iter().enumerate() {
            let bits = val.to_bits();
            BRIDGE_IDX_BUF[i * 2].store(bits as u32, Ordering::Relaxed);
            BRIDGE_IDX_BUF[i * 2 + 1].store((bits >> 32) as u32, Ordering::Relaxed);
        }
    }

    #[test]
    fn lease_table_alias_write_invalidates_sibling_snapshots() {
        reset_leases();
        put_buf_values(&[1.5, 2.5, 3.5]);
        record_packed_typed_snapshot(11, u32::from(IDX_KIND_U8) | (3 << 8), 901);
        put_buf_values(&[4.0, 5.0, 6.0]);
        record_packed_typed_snapshot(12, u32::from(IDX_KIND_U8) | (3 << 8), 901);
        assert_eq!(try_typed_slot_buf_id(11), Some(901));
        assert_eq!(try_typed_slot_buf_id(12), Some(901));
        assert!(idx_lease_set_value(11, 1, 9.0).is_some());
        assert_eq!(try_typed_slot_buf_id(11), Some(901));
        assert_eq!(try_typed_slot_buf_id(12), Some(901));
        IDX_LEASES.with(|cell| {
            let table = cell.borrow();
            let b = table.buckets[idx_bucket(11)].as_ref().unwrap();
            let IdxLeaseData::Numbers(vals) = &b.data else {
                panic!("numbers expected");
            };
            assert_eq!(vals[1], 9.0);
            assert!(b.dirty);
            let sib = table.buckets[idx_bucket(12)].as_ref().unwrap();
            assert!(matches!(sib.data, IdxLeaseData::Empty));
            assert!(!sib.dirty);
        });
        assert!(has_dirty_buf_id(901));
        reset_leases();
    }

    #[test]
    fn lease_table_flush_and_drop_keeps_only_requested_slot() {
        reset_leases();
        put_buf_values(&[1.0, 2.0]);
        record_packed_typed_snapshot(21, u32::from(IDX_KIND_F32) | (2 << 8), 902);
        record_packed_typed_snapshot(22, u32::from(IDX_KIND_F32) | (2 << 8), 902);
        record_packed_typed_snapshot(23, u32::from(IDX_KIND_F32) | (2 << 8), 903);
        flush_and_drop_buf_id(902, Some(22));
        assert_eq!(try_typed_slot_buf_id(21), None);
        assert_eq!(try_typed_slot_buf_id(22), Some(902));
        assert_eq!(try_typed_slot_buf_id(23), Some(903));
        flush_and_drop_buf_id(902, None);
        assert_eq!(try_typed_slot_buf_id(22), None);
        assert_eq!(try_typed_slot_buf_id(23), Some(903));
        reset_leases();
    }

    fn record_typed(
        slot: u32,
        kind: u8,
        len: u16,
        buf_id: u32,
        pristine_set: bool,
        values: &[f64],
    ) {
        let mut kind_len = u32::from(kind) | (u32::from(len) << 8);
        if pristine_set {
            kind_len |= IDX_PRISTINE_SET_FLAG;
        }
        put_buf_values(values);
        record_packed_typed_snapshot(slot, kind_len, buf_id);
    }

    fn slot_numbers(slot: u32) -> Option<Vec<f64>> {
        IDX_LEASES.with(|cell| {
            let table = cell.borrow();
            let b = table.buckets[idx_bucket(slot)].as_ref()?;
            if b.slot != slot {
                return None;
            }
            match &b.data {
                IdxLeaseData::Numbers(vals) => Some(vals.to_vec()),
                _ => None,
            }
        })
    }

    fn slot_dirty(slot: u32) -> bool {
        IDX_LEASES.with(|cell| {
            let table = cell.borrow();
            table.buckets[idx_bucket(slot)]
                .as_ref()
                .filter(|b| b.slot == slot)
                .is_some_and(|b| b.dirty)
        })
    }

    fn mark_dirty(slot: u32) {
        IDX_LEASES.with(|cell| {
            let mut table = cell.borrow_mut();
            let b = table.buckets[idx_bucket(slot)].as_mut().unwrap();
            b.dirty = true;
        });
    }

    #[test]
    fn local_typed_set_copies_between_distinct_buffers() {
        reset_leases();
        record_typed(1, IDX_KIND_U8, 4, 501, true, &[1.0, 2.0, 3.0, 4.0]);
        record_typed(2, IDX_KIND_U8, 2, 502, false, &[9.0, 8.0]);
        assert!(try_local_typed_set(1, 2, 1.0, 1));
        assert_eq!(slot_numbers(1), Some(vec![1.0, 9.0, 8.0, 4.0]));
        assert_eq!(slot_numbers(2), Some(vec![9.0, 8.0]));
        assert!(slot_dirty(1));
        assert!(!slot_dirty(2));
        assert!(IDX_DIRTY.with(Cell::get));
        assert!(has_dirty_buf_id(501));
        assert!(!has_dirty_buf_id(502));
        reset_leases();
    }

    #[test]
    fn local_typed_set_same_buffer_drops_source_alias_data() {
        reset_leases();
        record_typed(
            1,
            IDX_KIND_U8,
            8,
            601,
            true,
            &[0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0],
        );
        record_typed(3, IDX_KIND_U8, 2, 601, false, &[20.0, 21.0]);
        assert!(try_local_typed_set(1, 3, 2.0, 1));
        assert_eq!(
            slot_numbers(1),
            Some(vec![0.0, 1.0, 20.0, 21.0, 4.0, 5.0, 6.0, 7.0])
        );
        assert!(slot_dirty(1));
        assert_eq!(slot_numbers(3), None);
        assert!(!slot_dirty(3));
        assert!(has_dirty_buf_id(601));
        assert_eq!(try_typed_slot_buf_id(3), Some(601));
        reset_leases();
    }

    #[test]
    fn local_typed_set_rejects_invalid_offsets_and_bounds() {
        reset_leases();
        record_typed(1, IDX_KIND_U8, 4, 701, true, &[1.0, 2.0, 3.0, 4.0]);
        record_typed(2, IDX_KIND_U8, 2, 702, false, &[9.0, 8.0]);
        for (offset, has_offset) in [
            (f64::NAN, 1),
            (f64::INFINITY, 1),
            (1.5, 1),
            (-1.0, 1),
            (3.0, 1),
            (300.0, 1),
        ] {
            assert!(!try_local_typed_set(1, 2, offset, has_offset));
        }
        assert_eq!(slot_numbers(1), Some(vec![1.0, 2.0, 3.0, 4.0]));
        assert!(!slot_dirty(1));
        assert!(!IDX_DIRTY.with(Cell::get));
        assert!(try_local_typed_set(1, 2, 2.0, 1));
        assert_eq!(slot_numbers(1), Some(vec![1.0, 2.0, 9.0, 8.0]));
        reset_leases();

        record_typed(1, IDX_KIND_U8, 4, 703, true, &[1.0, 2.0, 3.0, 4.0]);
        record_typed(2, IDX_KIND_U8, 2, 704, false, &[9.0, 8.0]);
        assert!(try_local_typed_set(1, 2, f64::NAN, 0));
        assert_eq!(slot_numbers(1), Some(vec![9.0, 8.0, 3.0, 4.0]));
        reset_leases();
    }

    #[test]
    fn local_typed_set_rejects_kind_mismatch_and_unverified_set() {
        reset_leases();
        record_typed(1, IDX_KIND_U8, 4, 801, true, &[1.0, 2.0, 3.0, 4.0]);
        record_typed(2, IDX_KIND_F32, 2, 802, false, &[9.0, 8.0]);
        assert!(!try_local_typed_set(1, 2, 0.0, 0));
        assert_eq!(slot_numbers(1), Some(vec![1.0, 2.0, 3.0, 4.0]));
        assert!(!slot_dirty(1));
        reset_leases();

        record_typed(1, IDX_KIND_U8, 4, 803, false, &[1.0, 2.0, 3.0, 4.0]);
        record_typed(2, IDX_KIND_U8, 2, 804, false, &[9.0, 8.0]);
        assert!(!try_local_typed_set(1, 2, 0.0, 0));
        assert!(!slot_dirty(1));
        reset_leases();

        record_typed(1, IDX_KIND_U8, 4, 805, true, &[1.0, 2.0, 3.0, 4.0]);
        assert!(try_local_typed_set(1, 1, 0.0, 0));
        assert_eq!(slot_numbers(1), Some(vec![1.0, 2.0, 3.0, 4.0]));
        assert!(!slot_dirty(1));
        assert!(!try_local_typed_set(1, 1, 1.0, 1));
        assert!(!slot_dirty(1));
        reset_leases();
    }

    #[test]
    fn local_typed_set_rejects_dirty_buffer_aliases() {
        reset_leases();
        record_typed(1, IDX_KIND_U8, 4, 901, true, &[1.0, 2.0, 3.0, 4.0]);
        record_typed(2, IDX_KIND_U8, 2, 902, false, &[9.0, 8.0]);
        record_typed(3, IDX_KIND_U8, 2, 901, false, &[5.0, 6.0]);
        mark_dirty(3);
        assert!(!try_local_typed_set(1, 2, 0.0, 0));
        assert_eq!(slot_numbers(1), Some(vec![1.0, 2.0, 3.0, 4.0]));
        assert!(!slot_dirty(1));
        reset_leases();

        record_typed(1, IDX_KIND_U8, 4, 903, true, &[1.0, 2.0, 3.0, 4.0]);
        record_typed(2, IDX_KIND_U8, 2, 904, false, &[9.0, 8.0]);
        record_typed(4, IDX_KIND_U8, 2, 904, false, &[5.0, 6.0]);
        mark_dirty(4);
        assert!(!try_local_typed_set(1, 2, 0.0, 0));
        assert_eq!(slot_numbers(1), Some(vec![1.0, 2.0, 3.0, 4.0]));
        assert!(!slot_dirty(1));
        reset_leases();

        record_typed(1, IDX_KIND_U8, 4, 905, true, &[1.0, 2.0, 3.0, 4.0]);
        record_typed(2, IDX_KIND_U8, 2, 905, false, &[9.0, 8.0]);
        mark_dirty(1);
        assert!(!try_local_typed_set(1, 2, 0.0, 0));
        assert_eq!(slot_numbers(1), Some(vec![1.0, 2.0, 3.0, 4.0]));
        assert_eq!(slot_numbers(2), Some(vec![9.0, 8.0]));
        assert!(slot_dirty(1));
        reset_leases();
    }
}
