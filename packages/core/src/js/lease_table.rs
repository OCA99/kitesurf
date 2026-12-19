// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Flat epoch-guarded property lease table, free of Boa and wasm types for host tests.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use std::cell::{Cell, RefCell};

pub(crate) const LV_UNDEF: u8 = 0;
pub(crate) const LV_NULL: u8 = 1;
pub(crate) const LV_FALSE: u8 = 2;
pub(crate) const LV_TRUE: u8 = 3;
pub(crate) const LV_NUM: u8 = 4;
pub(crate) const LV_STR: u8 = 5;
pub(crate) const LV_OBJ: u8 = 6;
pub(crate) const LV_V8_FN: u8 = 7;
pub(crate) const LV_BOA_STR: u8 = 8;
pub(crate) const PROP_FLAG_WRITABLE: u8 = 1;
pub(crate) const PROP_FLAG_ENUMERABLE: u8 = 2;
pub(crate) const PROP_FLAG_CONFIGURABLE: u8 = 4;
pub(crate) const PROP_FLAG_VIRTUAL: u8 = 8;
pub(crate) const PROP_FLAG_INHERITED: u8 = 16;
pub(crate) const PROP_FLAG_NEW: u8 = 32;

const PROP_FLAG_LISTED: u8 = 0x40;
const PROP_FLAG_DIRTY: u8 = 0x80;
const PROP_FLAG_VALUES: u8 = !(PROP_FLAG_LISTED | PROP_FLAG_DIRTY);
const PROP_LEASE_SETS: usize = 256;
const PROP_LEASE_WAYS: usize = 2;
const PROP_LEASE_ENTRIES: usize = PROP_LEASE_SETS * PROP_LEASE_WAYS;
pub(crate) const ENUM_LEASE_SLOTS: usize = 64;
const TAG_MASK: u8 = 0x0f;
const TAG_HIT: u8 = 0x10;
const TAG_RECORDED: u8 = 0x20;

const NEG_LEASE_SLOTS: usize = 256;
const NEG_LEASE_KEYS: usize = 8;
const _: () = assert!(NEG_LEASE_KEYS == 8);

#[derive(Clone, Copy)]
struct NegLeaseSlot {
    slot: u32,
    epoch: u32,
    neg_obj: bool,
    len: u8,
    plan_rejected: u8,
    keys: [u32; NEG_LEASE_KEYS],
}

impl NegLeaseSlot {
    const EMPTY: Self = Self {
        slot: 0,
        epoch: 0,
        neg_obj: false,
        len: 0,
        plan_rejected: 0,
        keys: [0; NEG_LEASE_KEYS],
    };
}

// Non-leaseable property cache: up to eight keys per object, then the object is blanket
// non-leaseable. A hit means the get must run `obj[key]`, never a cached value.
pub(crate) struct NegLeaseTable {
    slots: [NegLeaseSlot; NEG_LEASE_SLOTS],
}

impl NegLeaseTable {
    pub(crate) const fn new() -> Self {
        Self {
            slots: [NegLeaseSlot::EMPTY; NEG_LEASE_SLOTS],
        }
    }

    #[inline]
    fn bucket(slot: u32) -> usize {
        (slot as usize) & (NEG_LEASE_SLOTS - 1)
    }

    pub(crate) fn lookup(&self, slot: u32, key_id: u32, epoch: u32) -> bool {
        if epoch == 0 {
            return false;
        }
        let bucket = &self.slots[Self::bucket(slot)];
        bucket.slot == slot
            && bucket.epoch == epoch
            && (bucket.neg_obj || bucket.keys[..usize::from(bucket.len)].contains(&key_id))
    }

    pub(crate) fn lookup_negative_state(&self, slot: u32, key_id: u32, epoch: u32) -> u8 {
        if epoch == 0 {
            return 0;
        }
        let bucket = &self.slots[Self::bucket(slot)];
        if bucket.slot != slot || bucket.epoch != epoch {
            return 0;
        }
        if bucket.neg_obj {
            return if bucket.plan_rejected != 0 { 2 } else { 1 };
        }
        let len = usize::from(bucket.len);
        let Some(i) = bucket.keys[..len].iter().position(|&k| k == key_id) else {
            return 0;
        };
        if bucket.plan_rejected & (1u8 << i) != 0 {
            2
        } else {
            1
        }
    }

    pub(crate) fn mark_negative_plan_rejected(&mut self, slot: u32, key_id: u32, epoch: u32) {
        if epoch == 0 {
            return;
        }
        let bucket = &mut self.slots[Self::bucket(slot)];
        if bucket.slot != slot || bucket.epoch != epoch {
            return;
        }
        if bucket.neg_obj {
            bucket.plan_rejected = 0xff;
            return;
        }
        let len = usize::from(bucket.len);
        if let Some(i) = bucket.keys[..len].iter().position(|&k| k == key_id) {
            bucket.plan_rejected |= 1u8 << i;
        }
    }

    pub(crate) fn record(&mut self, slot: u32, key_id: u32, epoch: u32, obj_ineligible: bool) {
        if epoch == 0 {
            return;
        }
        let bucket = &mut self.slots[Self::bucket(slot)];
        if bucket.slot != slot || bucket.epoch != epoch {
            bucket.slot = slot;
            bucket.epoch = epoch;
            bucket.neg_obj = false;
            bucket.len = 0;
            bucket.plan_rejected = 0;
        }
        if obj_ineligible {
            bucket.neg_obj = true;
            bucket.len = 0;
            bucket.plan_rejected = 0;
        } else if !bucket.neg_obj && !bucket.keys[..usize::from(bucket.len)].contains(&key_id) {
            if usize::from(bucket.len) >= NEG_LEASE_KEYS {
                bucket.neg_obj = true;
                bucket.len = 0;
                bucket.plan_rejected = 0;
            } else {
                let i = usize::from(bucket.len);
                bucket.keys[i] = key_id;
                bucket.plan_rejected &= !(1u8 << i);
                bucket.len += 1;
            }
        }
    }

    pub(crate) fn clear_slot(&mut self, slot: u32) {
        let bucket = &mut self.slots[Self::bucket(slot)];
        if bucket.slot == slot {
            *bucket = NegLeaseSlot::EMPTY;
        }
    }

    pub(crate) fn clear_key(&mut self, slot: u32, key_id: u32) {
        let bucket = &mut self.slots[Self::bucket(slot)];
        if bucket.slot != slot {
            return;
        }
        if bucket.neg_obj {
            *bucket = NegLeaseSlot::EMPTY;
            return;
        }
        let len = usize::from(bucket.len);
        if let Some(i) = bucket.keys[..len].iter().position(|&k| k == key_id) {
            let last = len - 1;
            let last_bit = (bucket.plan_rejected >> last) & 1;
            bucket.plan_rejected &= !(1u8 << i) & !(1u8 << last);
            if last_bit != 0 {
                bucket.plan_rejected |= 1u8 << i;
            }
            bucket.keys[i] = bucket.keys[last];
            bucket.len -= 1;
        }
    }
}

struct EnumLeaseSlot<K> {
    handle: u64,
    epoch: u32,
    proto_kind: u8,
    keys: Option<std::rc::Rc<[K]>>,
}

impl<K> EnumLeaseSlot<K> {
    const EMPTY: Self = Self {
        handle: 0,
        epoch: 0,
        proto_kind: 0,
        keys: None,
    };
}

pub(crate) struct EnumLeaseTable<K> {
    slots: [EnumLeaseSlot<K>; ENUM_LEASE_SLOTS],
}

impl<K> EnumLeaseTable<K> {
    pub(crate) const fn new() -> Self {
        Self {
            slots: [const { EnumLeaseSlot::EMPTY }; ENUM_LEASE_SLOTS],
        }
    }

    fn bucket(handle: u64) -> usize {
        ((handle as u32).wrapping_mul(0x9e37_79b1) >> 26) as usize
    }

    pub(crate) fn lookup(&self, handle: u64, epoch: u32) -> Option<(u8, std::rc::Rc<[K]>)> {
        let b = &self.slots[Self::bucket(handle)];
        if b.handle != handle || b.epoch != epoch {
            return None;
        }
        b.keys
            .as_ref()
            .map(|keys| (b.proto_kind, std::rc::Rc::clone(keys)))
    }

    pub(crate) fn record(
        &mut self,
        handle: u64,
        epoch: u32,
        proto_kind: u8,
        keys: std::rc::Rc<[K]>,
    ) {
        let b = &mut self.slots[Self::bucket(handle)];
        b.handle = handle;
        b.epoch = epoch;
        b.proto_kind = proto_kind;
        b.keys = Some(keys);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LeaseVal {
    pub(crate) tag: u8,
    pub(crate) aux: u32,
    pub(crate) bits: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LeaseHit {
    pub(crate) val: LeaseVal,
    pub(crate) flags: u8,
    pub(crate) proto_epoch: u32,
    pub(crate) key_gen: u32,
    pub(crate) holder_slot: u32,
}

const ATTRS_FLAGS_SHIFT: u32 = 32;
const ATTRS_TAG_SHIFT: u32 = 40;
const ATTRS_META_SHIFT: u32 = 48;
const ATTRS_FLAGS_MASK: u64 = 0xff << ATTRS_FLAGS_SHIFT;
const ATTRS_TAG_MASK: u64 = 0xff << ATTRS_TAG_SHIFT;
const ATTRS_META_MASK: u64 = 0xffff << ATTRS_META_SHIFT;

#[inline]
fn attrs_tag(attrs: u64) -> u8 {
    ((attrs >> ATTRS_TAG_SHIFT) as u8) & TAG_MASK
}

#[inline]
fn attrs_inherited(attrs: u64) -> bool {
    ((attrs >> ATTRS_FLAGS_SHIFT) as u8) & PROP_FLAG_INHERITED != 0
}

#[inline]
fn attrs_meta(attrs: u64) -> u16 {
    (attrs >> ATTRS_META_SHIFT) as u16
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScalarUpdate {
    Updated,
    ReadOnly,
    Declined,
    Miss,
}

// Four 64-bit words: packed identity, value bits, epoch/proto epoch, aux/flags/tag/meta.
#[repr(C)]
pub(crate) struct PropLeaseEntry {
    id: Cell<u64>,
    bits: Cell<u64>,
    epoch_proto: Cell<u64>,
    aux_attrs: Cell<u64>,
}
const _: () = assert!(std::mem::size_of::<PropLeaseEntry>() == 32);

impl PropLeaseEntry {
    const EMPTY: Self = Self {
        id: Cell::new(0),
        bits: Cell::new(0),
        epoch_proto: Cell::new(0),
        aux_attrs: Cell::new(0),
    };

    #[inline]
    fn pack_id(slot: u32, key_id: u32) -> u64 {
        (u64::from(slot) << 32) | u64::from(key_id)
    }

    #[inline]
    fn key_id(&self) -> u32 {
        self.id.get() as u32
    }

    #[inline]
    fn slot(&self) -> u32 {
        (self.id.get() >> 32) as u32
    }

    #[inline]
    fn epoch(&self) -> u32 {
        self.epoch_proto.get() as u32
    }

    #[inline]
    fn raw_flags(&self) -> u8 {
        (self.aux_attrs.get() >> ATTRS_FLAGS_SHIFT) as u8
    }

    #[inline]
    fn raw_tag(&self) -> u8 {
        (self.aux_attrs.get() >> ATTRS_TAG_SHIFT) as u8
    }

    #[inline]
    fn meta_raw(&self) -> u16 {
        (self.aux_attrs.get() >> ATTRS_META_SHIFT) as u16
    }

    #[inline]
    fn set_tag(&self, tag: u8) {
        let attrs = self.aux_attrs.get();
        self.aux_attrs
            .set((attrs & !ATTRS_TAG_MASK) | (u64::from(tag) << ATTRS_TAG_SHIFT));
    }

    #[inline]
    fn set_flags(&self, flags: u8) {
        let attrs = self.aux_attrs.get();
        self.aux_attrs
            .set((attrs & !ATTRS_FLAGS_MASK) | (u64::from(flags) << ATTRS_FLAGS_SHIFT));
    }

    #[inline]
    fn set_meta(&self, meta: u16) {
        let attrs = self.aux_attrs.get();
        self.aux_attrs
            .set((attrs & !ATTRS_META_MASK) | (u64::from(meta) << ATTRS_META_SHIFT));
    }

    #[allow(clippy::too_many_arguments)]
    fn init(
        &self,
        slot: u32,
        key_id: u32,
        bits: u64,
        epoch: u32,
        proto_epoch: u32,
        aux: u32,
        flags: u8,
        tag: u8,
        meta: u16,
    ) {
        self.id.set(Self::pack_id(slot, key_id));
        self.bits.set(bits);
        self.epoch_proto
            .set(u64::from(epoch) | (u64::from(proto_epoch) << 32));
        self.aux_attrs.set(
            u64::from(aux)
                | (u64::from(flags) << ATTRS_FLAGS_SHIFT)
                | (u64::from(tag) << ATTRS_TAG_SHIFT)
                | (u64::from(meta) << ATTRS_META_SHIFT),
        );
    }

    fn clear(&self) {
        self.id.set(0);
        self.bits.set(0);
        self.epoch_proto.set(0);
        self.aux_attrs.set(0);
    }

    #[inline]
    fn val(&self) -> LeaseVal {
        let attrs = self.aux_attrs.get();
        LeaseVal {
            tag: ((attrs >> ATTRS_TAG_SHIFT) as u8) & TAG_MASK,
            aux: attrs as u32,
            bits: self.bits.get(),
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn value_tag(&self) -> u8 {
        ((self.aux_attrs.get() >> ATTRS_TAG_SHIFT) as u8) & TAG_MASK
    }

    #[inline]
    pub(crate) fn bits(&self) -> u64 {
        self.bits.get()
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn aux(&self) -> u32 {
        self.aux_attrs.get() as u32
    }

    #[inline]
    pub(crate) fn flags(&self) -> u8 {
        self.raw_flags() & PROP_FLAG_VALUES
    }

    #[inline]
    pub(crate) fn proto_epoch(&self) -> u32 {
        (self.epoch_proto.get() >> 32) as u32
    }

    #[inline]
    pub(crate) fn meta(&self) -> u16 {
        (self.aux_attrs.get() >> ATTRS_META_SHIFT) as u16
    }
}

#[derive(Clone, Copy)]
struct InheritedMeta {
    key_gen: u32,
    holder_slot: u32,
}

// 512 fixed entries in 256 two-way sets: 16 KiB total, one 64-byte cache line per set.
// Inherited-only generation and holder slots live in a small side table.
pub(crate) struct PropLeaseTable {
    entries: [PropLeaseEntry; PROP_LEASE_ENTRIES],
    dirty: RefCell<Vec<u16>>,
    recorded: RefCell<Vec<u16>>,
    inherited: RefCell<Vec<InheritedMeta>>,
    inherited_free: RefCell<Vec<u16>>,
}

impl PropLeaseTable {
    pub(crate) const fn new() -> Self {
        Self {
            entries: [const { PropLeaseEntry::EMPTY }; PROP_LEASE_ENTRIES],
            dirty: RefCell::new(Vec::new()),
            recorded: RefCell::new(Vec::new()),
            inherited: RefCell::new(Vec::new()),
            inherited_free: RefCell::new(Vec::new()),
        }
    }

    // Interior-mutable entries need no RefCell guard on the hot path; these keep
    // `PROP_LEASES.with(|cell| cell.borrow()...)` call sites working unchanged.
    #[inline]
    pub(crate) fn borrow(&self) -> &Self {
        self
    }

    #[inline]
    pub(crate) fn borrow_mut(&self) -> &Self {
        self
    }

    #[inline]
    fn base(slot: u32, key_id: u32) -> usize {
        let h = slot.wrapping_mul(0x9e37_79b1) ^ key_id.wrapping_mul(0x85eb_ca6b);
        ((h ^ (h >> 16)) as usize & (PROP_LEASE_SETS - 1)) * PROP_LEASE_WAYS
    }

    #[inline]
    fn find(
        entries: &[PropLeaseEntry; PROP_LEASE_ENTRIES],
        base: usize,
        slot: u32,
        key_id: u32,
        epoch: u32,
    ) -> Option<usize> {
        let id = PropLeaseEntry::pack_id(slot, key_id);
        let e = &entries[base];
        if e.id.get() == id && e.epoch() == epoch {
            return Some(base);
        }
        let e = &entries[base + 1];
        if e.id.get() == id && e.epoch() == epoch {
            return Some(base + 1);
        }
        None
    }

    fn release_meta(&self, idx: usize) {
        let meta = self.entries[idx].meta_raw();
        if meta == 0 {
            return;
        }
        self.entries[idx].set_meta(0);
        self.inherited.borrow_mut()[(meta - 1) as usize] = InheritedMeta {
            key_gen: 0,
            holder_slot: 0,
        };
        self.inherited_free.borrow_mut().push(meta - 1);
    }

    fn store_meta(&self, idx: usize, key_gen: u32, holder_slot: u32) -> bool {
        let meta = self.entries[idx].meta_raw();
        if meta != 0 {
            self.inherited.borrow_mut()[(meta - 1) as usize] = InheritedMeta {
                key_gen,
                holder_slot,
            };
            return true;
        }
        let slot = {
            let mut inherited = self.inherited.borrow_mut();
            let mut free = self.inherited_free.borrow_mut();
            if let Some(slot) = free.pop() {
                inherited[slot as usize] = InheritedMeta {
                    key_gen,
                    holder_slot,
                };
                slot
            } else {
                if inherited.len() >= PROP_LEASE_ENTRIES {
                    return false;
                }
                let slot = inherited.len() as u16;
                inherited.push(InheritedMeta {
                    key_gen,
                    holder_slot,
                });
                slot
            }
        };
        self.entries[idx].set_meta(slot + 1);
        true
    }

    #[inline]
    fn mark_recorded(&self, idx: usize) {
        let e = &self.entries[idx];
        let tag = e.raw_tag();
        if tag & TAG_RECORDED != 0 {
            return;
        }
        e.set_tag(tag | TAG_RECORDED);
        self.recorded.borrow_mut().push(idx as u16);
    }

    fn clear_entry(&self, idx: usize) {
        self.release_meta(idx);
        self.entries[idx].clear();
    }

    fn choose_way(&self, base: usize, epoch: u32) -> Option<usize> {
        let mut stale_idx = None;
        let mut stale_age = 0u32;
        for way in 0..PROP_LEASE_WAYS {
            let e = &self.entries[base + way];
            if e.key_id() == 0 {
                return Some(base + way);
            }
            if e.epoch() != epoch && e.raw_flags() & PROP_FLAG_DIRTY == 0 {
                let age = epoch.wrapping_sub(e.epoch()).max(1);
                if age > stale_age {
                    stale_age = age;
                    stale_idx = Some(base + way);
                }
            }
        }
        if stale_idx.is_some() {
            return stale_idx;
        }
        for way in 0..PROP_LEASE_WAYS {
            if self.entries[base + way].raw_flags() & PROP_FLAG_DIRTY == 0 {
                return Some(base + way);
            }
        }
        None
    }

    #[inline]
    pub(crate) fn find_hit(&self, slot: u32, key_id: u32, epoch: u32) -> Option<&PropLeaseEntry> {
        let base = Self::base(slot, key_id);
        let idx = Self::find(&self.entries, base, slot, key_id, epoch)?;
        let e = &self.entries[idx];
        let tag = e.raw_tag();
        if tag & TAG_HIT == 0 {
            e.set_tag(tag | TAG_HIT);
        }
        Some(e)
    }

    #[inline]
    pub(crate) fn contains(&self, slot: u32, key_id: u32, epoch: u32) -> bool {
        let base = Self::base(slot, key_id);
        Self::find(&self.entries, base, slot, key_id, epoch).is_some()
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn resolve_entry_idx(&self, slot: u32, key_id: u32, epoch: u32) -> Option<usize> {
        let base = Self::base(slot, key_id);
        Self::find(&self.entries, base, slot, key_id, epoch)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn read_entry_at(
        &self,
        idx: usize,
        slot: u32,
        key_id: u32,
        epoch: u32,
    ) -> Option<(u8, u64, u8)> {
        let e = self.entries.get(idx)?;
        if e.id.get() != PropLeaseEntry::pack_id(slot, key_id) || e.epoch() != epoch {
            return None;
        }
        Self::mark_hit(e);
        Some((e.value_tag(), e.bits(), e.flags()))
    }

    #[inline]
    pub(crate) fn read_own_num(
        &self,
        slot: u32,
        key_id: u32,
        epoch: u32,
    ) -> Option<(usize, f64, bool)> {
        let idx = self.resolve_entry_idx(slot, key_id, epoch)?;
        let e = self.entries.get(idx)?;
        let raw_flags = e.raw_flags();
        if raw_flags & (PROP_FLAG_INHERITED | PROP_FLAG_VIRTUAL) != 0 || e.value_tag() != LV_NUM {
            return None;
        }
        Self::mark_hit(e);
        Some((
            idx,
            f64::from_bits(e.bits()),
            raw_flags & PROP_FLAG_WRITABLE != 0,
        ))
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn read_entry_aux_at(
        &self,
        idx: usize,
        slot: u32,
        key_id: u32,
        epoch: u32,
    ) -> Option<u32> {
        let e = self.entries.get(idx)?;
        if e.id.get() != PropLeaseEntry::pack_id(slot, key_id) || e.epoch() != epoch {
            return None;
        }
        Some(e.aux())
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn write_num_at(
        &self,
        idx: usize,
        slot: u32,
        key_id: u32,
        epoch: u32,
        val: f64,
    ) -> bool {
        let Some(e) = self.entries.get(idx) else {
            return false;
        };
        if e.id.get() != PropLeaseEntry::pack_id(slot, key_id) || e.epoch() != epoch {
            return false;
        }
        let flags = e.raw_flags();
        if flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) != 0 || flags & PROP_FLAG_WRITABLE == 0
        {
            return false;
        }
        Self::mark_hit(e);
        self.write_scalar(
            idx,
            LeaseVal {
                tag: LV_NUM,
                aux: 0,
                bits: val.to_bits(),
            },
            true,
        );
        true
    }

    #[inline]
    fn mark_hit(e: &PropLeaseEntry) -> u64 {
        let attrs = e.aux_attrs.get();
        let hit_bit = u64::from(TAG_HIT) << ATTRS_TAG_SHIFT;
        if attrs & hit_bit == 0 {
            let marked = attrs | hit_bit;
            e.aux_attrs.set(marked);
            marked
        } else {
            attrs
        }
    }

    // One packed-attrs read serves the caller's tag/flags/meta checks and the hit mark.
    #[inline]
    pub(crate) fn with_hit<R>(
        &self,
        slot: u32,
        key_id: u32,
        epoch: u32,
        f: impl FnOnce(&PropLeaseEntry, u64, u32) -> R,
    ) -> Option<R> {
        let base = Self::base(slot, key_id);
        let id = PropLeaseEntry::pack_id(slot, key_id);
        let e0 = &self.entries[base];
        let mut hit = None;
        if e0.id.get() == id {
            let ep = e0.epoch_proto.get();
            if ep as u32 == epoch {
                hit = Some((e0, ep));
            }
        }
        if hit.is_none() {
            let e1 = &self.entries[base + 1];
            if e1.id.get() == id {
                let ep = e1.epoch_proto.get();
                if ep as u32 == epoch {
                    hit = Some((e1, ep));
                }
            }
        }
        let (e, ep) = hit?;
        let attrs = Self::mark_hit(e);
        Some(f(e, attrs, (ep >> 32) as u32))
    }

    #[inline]
    pub(crate) fn attrs_tag_of(attrs: u64) -> u8 {
        attrs_tag(attrs)
    }

    #[inline]
    pub(crate) fn attrs_inherited_of(attrs: u64) -> bool {
        attrs_inherited(attrs)
    }

    #[inline]
    pub(crate) fn attrs_meta_of(attrs: u64) -> u16 {
        attrs_meta(attrs)
    }

    #[inline]
    pub(crate) fn inherited_key_gen(&self, meta: u16) -> u32 {
        meta.checked_sub(1)
            .and_then(|idx| {
                self.inherited
                    .borrow()
                    .get(usize::from(idx))
                    .map(|m| m.key_gen)
            })
            .unwrap_or(0)
    }

    #[inline]
    pub(crate) fn lookup(&self, slot: u32, key_id: u32, epoch: u32) -> Option<LeaseHit> {
        let e = self.find_hit(slot, key_id, epoch)?;
        let flags = e.flags();
        if flags & PROP_FLAG_INHERITED != 0 {
            let meta = e.meta();
            if meta != 0 {
                let meta = {
                    let inherited = self.inherited.borrow();
                    inherited[(meta - 1) as usize]
                };
                return Some(LeaseHit {
                    val: e.val(),
                    flags,
                    proto_epoch: e.proto_epoch(),
                    key_gen: meta.key_gen,
                    holder_slot: meta.holder_slot,
                });
            }
            return Some(LeaseHit {
                val: e.val(),
                flags,
                proto_epoch: e.proto_epoch(),
                key_gen: 0,
                holder_slot: 0,
            });
        }
        Some(LeaseHit {
            val: e.val(),
            flags,
            proto_epoch: e.proto_epoch(),
            key_gen: 0,
            holder_slot: e.slot(),
        })
    }

    pub(crate) fn needs_flush_for(&self, slot: u32, key_id: u32, epoch: u32) -> bool {
        let base = Self::base(slot, key_id);
        if Self::find(&self.entries, base, slot, key_id, epoch).is_some() {
            return false;
        }
        let mut dirty_occupied = false;
        for way in 0..PROP_LEASE_WAYS {
            let e = &self.entries[base + way];
            let reusable =
                e.key_id() == 0 || (e.epoch() != epoch && e.raw_flags() & PROP_FLAG_DIRTY == 0);
            if reusable {
                return false;
            }
            dirty_occupied |= e.raw_flags() & PROP_FLAG_DIRTY != 0;
        }
        dirty_occupied
    }

    #[inline]
    fn write_scalar(&self, idx: usize, val: LeaseVal, mark_recorded: bool) {
        let e = &self.entries[idx];
        let attrs = e.aux_attrs.get();
        let flags = (attrs >> ATTRS_FLAGS_SHIFT) as u8;
        let tag = (((attrs >> ATTRS_TAG_SHIFT) as u8) & !TAG_MASK) | (val.tag & TAG_MASK);
        let mut flags_out = flags;
        let mut listed_new = false;
        if flags & PROP_FLAG_DIRTY == 0 {
            flags_out |= PROP_FLAG_DIRTY;
            if flags & PROP_FLAG_LISTED == 0 {
                flags_out |= PROP_FLAG_LISTED;
                listed_new = true;
            }
        }
        e.aux_attrs.set(
            u64::from(val.aux)
                | (u64::from(flags_out) << ATTRS_FLAGS_SHIFT)
                | (u64::from(tag) << ATTRS_TAG_SHIFT)
                | (attrs & ATTRS_META_MASK),
        );
        e.bits.set(val.bits);
        if listed_new {
            self.dirty.borrow_mut().push(idx as u16);
        }
        if mark_recorded {
            self.mark_recorded(idx);
        }
    }

    pub(crate) fn record(
        &self,
        slot: u32,
        key_id: u32,
        flags: u8,
        val: LeaseVal,
        epoch: u32,
        proto_epoch: u32,
        key_gen: u32,
        holder_slot: u32,
    ) -> bool {
        let base = Self::base(slot, key_id);
        let inherited = flags & PROP_FLAG_INHERITED != 0;
        if let Some(idx) = Self::find(&self.entries, base, slot, key_id, epoch) {
            if inherited {
                if !self.store_meta(idx, key_gen, holder_slot) {
                    return false;
                }
            } else if self.entries[idx].meta_raw() != 0 {
                self.release_meta(idx);
            }
            let e = &self.entries[idx];
            let attrs = e.aux_attrs.get();
            let old_flags = (attrs >> ATTRS_FLAGS_SHIFT) as u8;
            let keep = ((attrs >> ATTRS_TAG_SHIFT) as u8) & !TAG_MASK;
            let new_flags =
                (flags & PROP_FLAG_VALUES) | (old_flags & (PROP_FLAG_LISTED | PROP_FLAG_DIRTY));
            let new_tag = (val.tag & TAG_MASK) | keep;
            e.aux_attrs.set(
                u64::from(val.aux)
                    | (u64::from(new_flags) << ATTRS_FLAGS_SHIFT)
                    | (u64::from(new_tag) << ATTRS_TAG_SHIFT)
                    | (attrs & ATTRS_META_MASK),
            );
            e.bits.set(val.bits);
            e.epoch_proto
                .set(u64::from(epoch) | (u64::from(proto_epoch) << 32));
            self.mark_recorded(idx);
            return true;
        }
        let Some(idx) = self.choose_way(base, epoch) else {
            return false;
        };
        if self.entries[idx].key_id() != 0 {
            self.release_meta(idx);
        }
        let e = &self.entries[idx];
        e.init(
            slot,
            key_id,
            val.bits,
            epoch,
            proto_epoch,
            val.aux,
            flags & PROP_FLAG_VALUES,
            val.tag & TAG_MASK,
            0,
        );
        if inherited && !self.store_meta(idx, key_gen, holder_slot) {
            e.clear();
            return false;
        }
        self.mark_recorded(idx);
        true
    }

    pub(crate) fn mark_entry_hit(&self, slot: u32, key_id: u32, epoch: u32) {
        let base = Self::base(slot, key_id);
        if let Some(idx) = Self::find(&self.entries, base, slot, key_id, epoch) {
            let e = &self.entries[idx];
            e.set_tag(e.raw_tag() | TAG_HIT);
        }
    }

    #[inline]
    pub(crate) fn try_update_scalar(
        &self,
        slot: u32,
        key_id: u32,
        tag: u8,
        aux: u32,
        bits: u64,
        epoch: u32,
    ) -> ScalarUpdate {
        let base = Self::base(slot, key_id);
        let id = PropLeaseEntry::pack_id(slot, key_id);
        let e = &self.entries[base];
        let idx = if e.id.get() == id && e.epoch() == epoch {
            base
        } else {
            let e = &self.entries[base + 1];
            if e.id.get() == id && e.epoch() == epoch {
                base + 1
            } else {
                return ScalarUpdate::Miss;
            }
        };
        let e = &self.entries[idx];
        let attrs = e.aux_attrs.get();
        let flags = (attrs >> ATTRS_FLAGS_SHIFT) as u8;
        if flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) != 0 {
            return ScalarUpdate::Declined;
        }
        if flags & PROP_FLAG_WRITABLE == 0 {
            return ScalarUpdate::ReadOnly;
        }
        let tag_byte = (((attrs >> ATTRS_TAG_SHIFT) as u8) & !TAG_MASK) | (tag & TAG_MASK);
        let (flags_out, listed_new) = if flags & PROP_FLAG_DIRTY == 0 {
            (
                flags | PROP_FLAG_DIRTY | PROP_FLAG_LISTED,
                flags & PROP_FLAG_LISTED == 0,
            )
        } else {
            (flags, false)
        };
        e.aux_attrs.set(
            u64::from(aux)
                | (u64::from(flags_out) << ATTRS_FLAGS_SHIFT)
                | (u64::from(tag_byte) << ATTRS_TAG_SHIFT)
                | (attrs & ATTRS_META_MASK),
        );
        e.bits.set(bits);
        if listed_new {
            self.dirty.borrow_mut().push(idx as u16);
        }
        ScalarUpdate::Updated
    }

    // Marks dirty only if `replace` succeeds, so a failed string swap leaves the lease clean.
    #[inline]
    pub(crate) fn try_boa_str_replace_slot(
        &self,
        slot: u32,
        key_id: u32,
        epoch: u32,
        replace: impl FnOnce(u32) -> bool,
    ) -> Option<u32> {
        let base = Self::base(slot, key_id);
        let idx = Self::find(&self.entries, base, slot, key_id, epoch)?;
        let e = &self.entries[idx];
        let attrs = e.aux_attrs.get();
        let flags = (attrs >> ATTRS_FLAGS_SHIFT) as u8;
        if flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) != 0
            || flags & PROP_FLAG_WRITABLE == 0
            || e.value_tag() != LV_BOA_STR
        {
            return None;
        }
        let aux = e.aux();
        if !replace(aux) {
            return None;
        }
        let (flags_out, listed_new) = if flags & PROP_FLAG_DIRTY == 0 {
            (
                flags | PROP_FLAG_DIRTY | PROP_FLAG_LISTED,
                flags & PROP_FLAG_LISTED == 0,
            )
        } else {
            (flags, false)
        };
        e.aux_attrs
            .set((attrs & !ATTRS_FLAGS_MASK) | (u64::from(flags_out) << ATTRS_FLAGS_SHIFT));
        e.bits.set(0);
        if listed_new {
            self.dirty.borrow_mut().push(idx as u16);
        }
        Some(aux)
    }

    #[inline]
    pub(crate) fn create_scalar(
        &self,
        slot: u32,
        key_id: u32,
        tag: u8,
        aux: u32,
        bits: u64,
        epoch: u32,
    ) -> Option<u8> {
        let base = Self::base(slot, key_id);
        let idx = self.choose_way(base, epoch)?;
        if self.entries[idx].key_id() != 0 {
            self.release_meta(idx);
        }
        self.entries[idx].init(
            slot,
            key_id,
            bits,
            epoch,
            0,
            aux,
            PROP_FLAG_WRITABLE
                | PROP_FLAG_ENUMERABLE
                | PROP_FLAG_CONFIGURABLE
                | PROP_FLAG_NEW
                | PROP_FLAG_DIRTY
                | PROP_FLAG_LISTED,
            tag & TAG_MASK,
            0,
        );
        self.dirty.borrow_mut().push(idx as u16);
        self.mark_recorded(idx);
        Some(2)
    }

    #[inline]
    pub(crate) fn try_set_scalar(
        &self,
        slot: u32,
        key_id: u32,
        val: LeaseVal,
        epoch: u32,
        creatable: impl FnOnce() -> bool,
    ) -> Option<u8> {
        match self.try_update_scalar(slot, key_id, val.tag, val.aux, val.bits, epoch) {
            ScalarUpdate::Updated => Some(1),
            ScalarUpdate::ReadOnly => Some(0),
            ScalarUpdate::Declined => None,
            ScalarUpdate::Miss => {
                if !creatable() {
                    return None;
                }
                self.create_scalar(slot, key_id, val.tag, val.aux, val.bits, epoch)
            }
        }
    }

    #[inline]
    pub(crate) fn update(&self, slot: u32, key_id: u32, val: LeaseVal, epoch: u32) -> Option<bool> {
        let base = Self::base(slot, key_id);
        let idx = Self::find(&self.entries, base, slot, key_id, epoch)?;
        let flags = self.entries[idx].raw_flags();
        if flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) != 0 {
            return None;
        }
        if flags & PROP_FLAG_WRITABLE == 0 {
            return Some(false);
        }
        self.write_scalar(idx, val, true);
        Some(true)
    }

    pub(crate) fn remove(&self, slot: u32, key_id: u32, epoch: u32) {
        let base = Self::base(slot, key_id);
        let Some(idx) = Self::find(&self.entries, base, slot, key_id, epoch) else {
            return;
        };
        if self.entries[idx].raw_flags() & PROP_FLAG_DIRTY == 0 {
            self.clear_entry(idx);
        }
    }

    pub(crate) fn take_new(&self, slot: u32, key_id: u32, epoch: u32) -> bool {
        let base = Self::base(slot, key_id);
        let Some(idx) = Self::find(&self.entries, base, slot, key_id, epoch) else {
            return false;
        };
        let flags = self.entries[idx].raw_flags();
        if flags & PROP_FLAG_DIRTY == 0 || flags & PROP_FLAG_NEW == 0 {
            return false;
        }
        self.clear_entry(idx);
        true
    }

    pub(crate) fn has_dirty_key(&self, key_id: u32, epoch: u32) -> bool {
        self.dirty.borrow().iter().any(|&idx| {
            let e = &self.entries[usize::from(idx)];
            e.key_id() == key_id && e.epoch() == epoch && e.raw_flags() & PROP_FLAG_DIRTY != 0
        })
    }

    pub(crate) fn take_dirty(&self) -> Vec<(u32, u32, LeaseVal)> {
        let dirty = {
            let mut dirty = self.dirty.borrow_mut();
            std::mem::take(&mut *dirty)
        };
        let mut out = Vec::with_capacity(dirty.len());
        for idx in dirty {
            let e = &self.entries[usize::from(idx)];
            let raw = e.raw_flags();
            let cleaned = raw & !PROP_FLAG_LISTED;
            if e.key_id() == 0 || raw & PROP_FLAG_DIRTY == 0 {
                e.set_flags(cleaned);
                continue;
            }
            e.set_flags(cleaned & !(PROP_FLAG_DIRTY | PROP_FLAG_NEW));
            out.push((e.slot(), e.key_id(), e.val()));
        }
        out
    }

    // Small dirty writes take the stack batch; non-batchable values use take_dirty.
    pub(crate) fn take_dirty_batch(
        &self,
        out: &mut [(u32, u32, LeaseVal)],
        allow_boa_str: bool,
    ) -> Option<usize> {
        let mut dirty = self.dirty.borrow_mut();
        if dirty.len() > out.len() {
            return None;
        }
        for &idx in dirty.iter() {
            let e = &self.entries[usize::from(idx)];
            let raw = e.raw_flags();
            let tag = e.value_tag();
            let allowed = tag <= LV_STR || (allow_boa_str && tag == LV_BOA_STR);
            if e.key_id() != 0 && raw & PROP_FLAG_DIRTY != 0 && !allowed {
                return None;
            }
        }
        let mut n = 0usize;
        for &idx in dirty.iter() {
            let e = &self.entries[usize::from(idx)];
            let raw = e.raw_flags();
            let cleaned = raw & !PROP_FLAG_LISTED;
            if e.key_id() == 0 || raw & PROP_FLAG_DIRTY == 0 {
                e.set_flags(cleaned);
                continue;
            }
            e.set_flags(cleaned & !(PROP_FLAG_DIRTY | PROP_FLAG_NEW));
            out[n] = (e.slot(), e.key_id(), e.val());
            n += 1;
        }
        dirty.clear();
        Some(n)
    }

    // Recorded entries never read before invalidation become one-shot negatives.
    #[cfg(test)]
    pub(crate) fn recorded_unhit(&self, epoch: u32) -> Vec<(u32, u32)> {
        let recorded = {
            let mut recorded = self.recorded.borrow_mut();
            std::mem::take(&mut *recorded)
        };
        let mut out = Vec::new();
        for idx in recorded {
            let idx = usize::from(idx);
            let e = &self.entries[idx];
            let tag = e.raw_tag();
            if e.key_id() == 0 || e.epoch() != epoch || tag & TAG_RECORDED == 0 {
                continue;
            }
            let cleared = tag & !TAG_RECORDED;
            e.set_tag(cleared);
            if cleared & TAG_HIT == 0 && e.raw_flags() & PROP_FLAG_DIRTY == 0 {
                out.push((e.slot(), e.key_id()));
                self.release_meta(idx);
                e.clear();
            }
        }
        out
    }

    pub(crate) fn clear_recorded(&self) {
        let recorded = {
            let mut recorded = self.recorded.borrow_mut();
            std::mem::take(&mut *recorded)
        };
        for idx in recorded {
            let e = &self.entries[usize::from(idx)];
            e.set_tag(e.raw_tag() & !TAG_RECORDED);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_base(slot: u32, key_id: u32) -> usize {
        Self::base(slot, key_id)
    }
}

const STR_HASH_SEED: u64 = 0x2545_f491_4f6c_dd1d;
const STR_HASH_PRIME: u64 = 0x100_0000_01b3;
const STR_SEEN_SLOTS: usize = 512;

fn str_hash_finish(len: usize, mut hash: u64) -> u64 {
    hash ^= (len as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    if hash == 0 {
        1
    } else {
        hash
    }
}

pub(crate) fn str_hash_bytes(len: usize, bytes: &[u8]) -> u64 {
    let mut hash = STR_HASH_SEED;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(STR_HASH_PRIME);
    }
    str_hash_finish(len, hash)
}

pub(crate) fn str_hash_units(len: usize, units: &[u16]) -> u64 {
    let mut hash = STR_HASH_SEED ^ 1;
    for &u in units {
        hash ^= u64::from(u);
        hash = hash.wrapping_mul(STR_HASH_PRIME);
    }
    str_hash_finish(len, hash)
}

// Direct-mapped two-hit filter: a short string interns only on its second sighting.
pub(crate) struct StrSeenHashes {
    slots: [u64; STR_SEEN_SLOTS],
}

impl StrSeenHashes {
    pub(crate) const fn new() -> Self {
        Self {
            slots: [0; STR_SEEN_SLOTS],
        }
    }

    pub(crate) fn seen_twice(&mut self, hash: u64) -> bool {
        debug_assert_ne!(hash, 0);
        let slot = (hash as usize) & (STR_SEEN_SLOTS - 1);
        if self.slots[slot] == hash {
            true
        } else {
            self.slots[slot] = hash;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(bits: u64) -> LeaseVal {
        LeaseVal {
            tag: LV_NUM,
            aux: 0,
            bits,
        }
    }

    const ALL_FLAGS: u8 = PROP_FLAG_WRITABLE | PROP_FLAG_ENUMERABLE | PROP_FLAG_CONFIGURABLE;

    fn collision_pair(slot: u32, base_key: u32) -> (u32, u32) {
        let want = PropLeaseTable::set_base(slot, base_key);
        let mut key = base_key + 1;
        while PropLeaseTable::set_base(slot, key) != want {
            key += 1;
        }
        (base_key, key)
    }

    fn record_plain(table: &mut PropLeaseTable, slot: u32, key: u32, bits: u64, epoch: u32) {
        assert!(table.record(slot, key, ALL_FLAGS, num(bits), epoch, 0, 0, slot));
    }

    #[test]
    fn hit_miss_and_two_way_collision() {
        let mut table = PropLeaseTable::new();
        let (k0, k1) = collision_pair(7, 1);
        assert_eq!(
            PropLeaseTable::set_base(7, k0),
            PropLeaseTable::set_base(7, k1)
        );
        record_plain(&mut table, 7, k0, 11, 1);
        record_plain(&mut table, 7, k1, 22, 1);
        record_plain(&mut table, 8, 1, 33, 1);
        let a = table.lookup(7, k0, 1).unwrap();
        assert_eq!((a.val.tag, a.val.bits, a.flags), (LV_NUM, 11, ALL_FLAGS));
        let b = table.lookup(7, k1, 1).unwrap();
        assert_eq!(b.val.bits, 22);
        let c = table.lookup(8, 1, 1).unwrap();
        assert_eq!(c.val.bits, 33);
        assert!(table.lookup(9, 1, 1).is_none());
        assert!(table.lookup(8, 1, 2).is_none());
    }

    #[test]
    fn find_hit_marks_hit_and_exposes_inherited_key_gen() {
        let mut table = PropLeaseTable::new();
        record_plain(&mut table, 4, 2, 9, 1);
        let hit = table.find_hit(4, 2, 1).unwrap();
        assert_eq!(
            (hit.value_tag(), hit.flags(), hit.bits(), hit.aux()),
            (LV_NUM, ALL_FLAGS, 9, 0)
        );
        assert!(table.find_hit(4, 3, 1).is_none());
        assert!(table.contains(4, 2, 1));
        assert!(!table.contains(4, 2, 2));
        table.record(5, 6, ALL_FLAGS | PROP_FLAG_INHERITED, num(3), 1, 7, 11, 9);
        let meta = {
            let entry = table.find_hit(5, 6, 1).unwrap();
            assert_eq!(entry.value_tag(), LV_NUM);
            entry.meta()
        };
        assert_ne!(meta, 0);
        assert_eq!(table.inherited_key_gen(meta), 11);
        assert!(
            table.recorded_unhit(1).is_empty(),
            "hit entries stay leased"
        );
    }

    #[test]
    fn with_hit_reads_packed_attrs_and_marks_hit() {
        let table = PropLeaseTable::new();
        table.record(
            3,
            4,
            ALL_FLAGS | PROP_FLAG_INHERITED,
            num(5),
            1,
            0xdead_beef,
            9,
            10,
        );
        let (tag, bits, inherited, proto_epoch, meta) = table
            .with_hit(3, 4, 1, |entry, attrs, ep| {
                (
                    PropLeaseTable::attrs_tag_of(attrs),
                    entry.bits(),
                    PropLeaseTable::attrs_inherited_of(attrs),
                    ep,
                    PropLeaseTable::attrs_meta_of(attrs),
                )
            })
            .unwrap();
        assert_eq!(
            (tag, bits, inherited, proto_epoch),
            (LV_NUM, 5, true, 0xdead_beef)
        );
        assert_ne!(meta, 0);
        assert_eq!(table.inherited_key_gen(meta), 9);
        assert!(table.with_hit(3, 4, 2, |_, _, _| ()).is_none());
        assert!(table.recorded_unhit(1).is_empty());
        assert!(table.lookup(3, 4, 1).is_some());
    }

    #[test]
    fn epoch_guard_invalidates_and_reuses_stale_ways() {
        let mut table = PropLeaseTable::new();
        record_plain(&mut table, 1, 1, 1, 4);
        assert!(table.update(1, 1, num(2), 4) == Some(true));
        assert!(table.lookup(1, 1, 4).is_some());
        assert!(table.lookup(1, 1, 5).is_none());
        assert!(table.update(1, 1, num(3), 5).is_none());
        record_plain(&mut table, 1, 1, 7, 5);
        let v = table.lookup(1, 1, 5).unwrap();
        assert_eq!(v.val.bits, 7);
        let dirty = table.take_dirty();
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].2.bits, 2);
    }

    #[test]
    fn dirty_writes_coalesce_and_preserve_write_order() {
        let mut table = PropLeaseTable::new();
        record_plain(&mut table, 1, 1, 0, 1);
        record_plain(&mut table, 2, 2, 0, 1);
        assert_eq!(table.update(1, 1, num(10), 1), Some(true));
        assert_eq!(table.update(2, 2, num(20), 1), Some(true));
        assert_eq!(table.update(1, 1, num(11), 1), Some(true));
        assert_eq!(table.update(4, 4, num(99), 1), None);
        let dirty = table.take_dirty();
        assert_eq!(
            dirty,
            vec![(1, 1, num(11)), (2, 2, num(20))],
            "coalesced and in first-dirty order"
        );
        assert!(table.take_dirty().is_empty());
        assert!(table.has_dirty_key(1, 1) == false);
        table.update(1, 1, num(12), 1);
        assert!(table.has_dirty_key(1, 1));
        assert!(!table.has_dirty_key(1, 2));
    }

    #[test]
    fn dirty_remove_keeps_pending_write_but_clean_remove_clears() {
        let mut table = PropLeaseTable::new();
        record_plain(&mut table, 1, 1, 0, 1);
        record_plain(&mut table, 2, 2, 0, 1);
        table.update(1, 1, num(5), 1);
        table.remove(1, 1, 1);
        assert!(table.lookup(1, 1, 1).is_some());
        table.remove(2, 2, 1);
        assert!(table.lookup(2, 2, 1).is_none());
        assert_eq!(table.take_dirty(), vec![(1, 1, num(5))]);
    }

    #[test]
    fn read_only_virtual_and_inherited_updates_decline() {
        let table = PropLeaseTable::new();
        table.record(1, 1, PROP_FLAG_ENUMERABLE, num(1), 1, 0, 0, 1);
        table.record(1, 2, ALL_FLAGS | PROP_FLAG_VIRTUAL, num(2), 1, 0, 0, 1);
        table.record(1, 3, ALL_FLAGS | PROP_FLAG_INHERITED, num(3), 1, 7, 5, 9);
        assert_eq!(table.update(1, 1, num(9), 1), Some(false));
        assert_eq!(table.update(1, 2, num(9), 1), None);
        assert_eq!(table.update(1, 3, num(9), 1), None);
        let hit = table.lookup(1, 3, 1).unwrap();
        assert_eq!((hit.proto_epoch, hit.key_gen, hit.holder_slot), (7, 5, 9));
        assert!(table.take_dirty().is_empty());
    }

    #[test]
    fn inherited_meta_is_released_when_entry_is_reused() {
        let mut table = PropLeaseTable::new();
        table.record(1, 1, ALL_FLAGS | PROP_FLAG_INHERITED, num(1), 1, 3, 4, 9);
        table.remove(1, 1, 1);
        assert!(table.lookup(1, 1, 1).is_none());
        assert_eq!(table.inherited_free.borrow().len(), 1);
        record_plain(&mut table, 2, 2, 5, 1);
        let hit = table.lookup(2, 2, 1).unwrap();
        assert_eq!(hit.holder_slot, 2);
    }

    #[test]
    fn new_property_leases_take_new_drops_pending_write() {
        let table = PropLeaseTable::new();
        assert_eq!(table.try_set_scalar(1, 5, num(9), 1, || false), None);
        assert_eq!(table.try_set_scalar(1, 5, num(9), 1, || true), Some(2));
        let hit = table.lookup(1, 5, 1).unwrap();
        assert_eq!(hit.flags & PROP_FLAG_NEW, PROP_FLAG_NEW);
        assert!(table.has_dirty_key(5, 1));
        assert!(table.take_new(1, 5, 1));
        assert!(table.lookup(1, 5, 1).is_none());
        assert!(table.take_dirty().is_empty());
    }

    #[test]
    fn scalar_updates_only_check_creatability_on_a_miss() {
        let mut table = PropLeaseTable::new();
        record_plain(&mut table, 1, 1, 4, 1);
        let checks = std::cell::Cell::new(0);
        let mut creatable = || {
            checks.set(checks.get() + 1);
            true
        };
        assert_eq!(
            table.try_set_scalar(1, 1, num(5), 1, &mut creatable),
            Some(1)
        );
        assert_eq!(checks.get(), 0);
        assert_eq!(
            table.try_set_scalar(1, 2, num(6), 1, &mut creatable),
            Some(2)
        );
        assert_eq!(checks.get(), 1);
        assert_eq!(table.take_dirty(), vec![(1, 1, num(5)), (1, 2, num(6))]);
    }

    #[test]
    fn recorded_unhit_converts_only_unread_entries() {
        let mut table = PropLeaseTable::new();
        record_plain(&mut table, 1, 1, 1, 3);
        record_plain(&mut table, 2, 2, 2, 3);
        assert!(table.lookup(2, 2, 3).is_some());
        let unhit = table.recorded_unhit(3);
        assert_eq!(unhit, vec![(1, 1)]);
        assert!(table.lookup(1, 1, 3).is_none());
        assert!(table.lookup(2, 2, 3).is_some());
    }

    #[test]
    fn enum_lease_fills_on_first_snapshot_and_expires_by_epoch() {
        let mut table: EnumLeaseTable<u32> = EnumLeaseTable::new();
        assert!(table.lookup(77, 1).is_none());
        table.record(77, 1, 2, std::rc::Rc::from(vec![4, 5]));
        let (kind, keys) = table.lookup(77, 1).unwrap();
        assert_eq!((kind, keys.as_ref()), (2, &[4, 5][..]));
        assert!(table.lookup(77, 2).is_none());
        assert!(table.lookup(78, 1).is_none());
        table.record(77, 2, 1, std::rc::Rc::from(vec![9]));
        let (kind, keys) = table.lookup(77, 2).unwrap();
        assert_eq!((kind, keys.as_ref()), (1, &[9][..]));
        assert!(table.lookup(77, 1).is_none());
    }

    #[test]
    fn collision_with_dirty_way_requests_flush_before_record() {
        let mut table = PropLeaseTable::new();
        let (k0, k1) = collision_pair(3, 1);
        record_plain(&mut table, 3, k0, 1, 1);
        record_plain(&mut table, 3, k1, 2, 1);
        assert!(!table.needs_flush_for(3, k0, 1));
        table.update(3, k0, num(3), 1);
        let colliding_key = (1..u32::MAX)
            .find(|&k| {
                PropLeaseTable::set_base(3, k) == PropLeaseTable::set_base(3, k0)
                    && k != k0
                    && k != k1
            })
            .unwrap();
        assert!(table.needs_flush_for(3, colliding_key, 1));
        assert!(!table.needs_flush_for(3, k0, 1));
        record_plain(&mut table, 3, colliding_key, 4, 1);
        let dirty = table.take_dirty();
        assert_eq!(dirty, vec![(3, k0, num(3))]);
    }

    #[test]
    fn negative_lease_bucket_records_keys_and_promotes_to_object() {
        let mut table = NegLeaseTable::new();
        assert!(!table.lookup(7, 1, 1));
        assert!(!table.lookup(7, 1, 0));
        for key in 1..=8 {
            table.record(7, key, 1, false);
        }
        for key in 1..=8 {
            assert!(table.lookup(7, key, 1));
        }
        assert!(!table.lookup(7, 9, 1));
        assert!(!table.lookup(8, 1, 1));
        assert!(!table.lookup(7, 1, 2));
        table.record(7, 9, 1, false);
        assert!(
            table.lookup(7, 9, 1),
            "ninth key makes the whole object negative"
        );
        assert!(table.lookup(7, 42, 1));
        table.record(7, 1, 2, false);
        assert!(table.lookup(7, 1, 2));
        assert!(!table.lookup(7, 1, 1));
        table.record(9, 5, 2, true);
        assert!(table.lookup(9, 8, 2), "object-ineligible covers every key");
        table.record(7, 6, 2, true);
        assert!(table.lookup(7, 6, 2));
    }

    #[test]
    fn negative_lease_clears_slot_and_key() {
        let mut table = NegLeaseTable::new();
        table.record(7, 1, 1, false);
        table.record(7, 2, 1, false);
        table.clear_key(7, 1);
        assert!(!table.lookup(7, 1, 1));
        assert!(table.lookup(7, 2, 1));
        table.clear_slot(7);
        assert!(!table.lookup(7, 2, 1));
        table.record(9, 3, 1, true);
        assert!(table.lookup(9, 99, 1));
        table.clear_key(9, 3);
        assert!(!table.lookup(9, 99, 1));
        table.record(7, 1, 1, false);
        table.record(7 + NEG_LEASE_SLOTS as u32, 1, 1, false);
        table.clear_slot(7);
        assert!(!table.lookup(7, 1, 1));
        assert!(table.lookup(7 + NEG_LEASE_SLOTS as u32, 1, 1));
    }

    #[test]
    fn string_hash_is_nonzero_and_tracks_length_and_content() {
        assert_ne!(str_hash_bytes(0, &[]), 0);
        assert_ne!(str_hash_units(0, &[]), 0);
        let a = str_hash_bytes(1, b"a");
        assert_ne!(a, 0);
        assert_ne!(a, str_hash_bytes(1, b"b"));
        assert_ne!(a, str_hash_bytes(2, b"aa"));
        assert_ne!(str_hash_units(1, &[0x61]), 0);
        assert_ne!(str_hash_units(1, &[0x61]), str_hash_units(1, &[0x62]));
        // Identical bytes hash identically.
        assert_eq!(str_hash_bytes(3, b"abc"), str_hash_bytes(3, b"abc"));
        assert_eq!(
            str_hash_units(2, &[0x61, 0x62]),
            str_hash_units(2, &[0x61, 0x62])
        );
    }

    #[test]
    fn string_seen_filter_requires_two_hits_and_evicts_collisions() {
        let mut filter = StrSeenHashes::new();
        let hash = str_hash_bytes(5, b"hello");
        assert!(!filter.seen_twice(hash));
        assert!(filter.seen_twice(hash));
        assert!(filter.seen_twice(hash));
        let other = str_hash_bytes(5, b"world");
        assert!(!filter.seen_twice(other));
        assert!(filter.seen_twice(other));

        // Two hashes sharing a slot evict each other as the table is direct-mapped.
        let mut collision = StrSeenHashes::new();
        assert!(!collision.seen_twice(1));
        assert!(collision.seen_twice(1));
        assert!(!collision.seen_twice(1 + STR_SEEN_SLOTS as u64));
        assert!(!collision.seen_twice(1));
        assert!(collision.seen_twice(1));
    }

    #[test]
    fn packed_identity_does_not_alias_swapped_or_high_slot_keys() {
        let mut table = PropLeaseTable::new();
        record_plain(&mut table, 1, 2, 11, 1);
        record_plain(&mut table, 2, 1, 22, 1);
        assert_eq!(table.lookup(1, 2, 1).unwrap().val.bits, 11);
        assert_eq!(table.lookup(2, 1, 1).unwrap().val.bits, 22);
        assert!(table.lookup(1, 1, 1).is_none());
        assert!(table.lookup(2, 2, 1).is_none());

        let mut high = PropLeaseTable::new();
        record_plain(&mut high, u32::MAX, 7, 33, 1);
        assert_eq!(high.lookup(u32::MAX, 7, 1).unwrap().val.bits, 33);
        assert!(high.lookup(7, u32::MAX, 1).is_none());
        assert!(high.lookup(u32::MAX, 8, 1).is_none());
    }

    #[test]
    fn proto_epoch_survives_the_packed_epoch_word() {
        let table = PropLeaseTable::new();
        table.record(
            3,
            4,
            ALL_FLAGS | PROP_FLAG_INHERITED,
            num(5),
            1,
            0xdead_beef,
            9,
            10,
        );
        let hit = table.lookup(3, 4, 1).unwrap();
        assert_eq!(hit.proto_epoch, 0xdead_beef);
        assert_eq!((hit.key_gen, hit.holder_slot), (9, 10));
        assert!(table.lookup(3, 4, 2).is_none());
    }

    #[test]
    fn scalar_set_hit_preserves_identity_marks_and_coalesces_dirty() {
        let mut table = PropLeaseTable::new();
        record_plain(&mut table, 1, 1, 4, 1);
        assert!(table.find_hit(1, 1, 1).is_some());
        assert_eq!(table.try_set_scalar(1, 1, num(9), 1, || false), Some(1));
        assert_eq!(table.try_set_scalar(1, 1, num(10), 1, || false), Some(1));
        let hit = table.lookup(1, 1, 1).unwrap();
        assert_eq!(hit.val.bits, 10);
        assert_eq!(hit.holder_slot, 1);
        assert!(table.recorded_unhit(1).is_empty(), "hit entry stays leased");
        assert_eq!(table.take_dirty(), vec![(1, 1, num(10))]);
        assert!(table.take_dirty().is_empty());
        assert!(table.lookup(1, 1, 1).is_some());
    }

    #[test]
    fn slot_index_helpers_resolve_read_and_mark_hit() {
        let table = PropLeaseTable::new();
        table.record(2, 3, ALL_FLAGS, num(44), 5, 0, 0, 2);
        let idx = table.resolve_entry_idx(2, 3, 5).unwrap();
        assert!(table.resolve_entry_idx(2, 4, 5).is_none());
        assert!(table.resolve_entry_idx(2, 3, 6).is_none());
        let (tag, bits, attrs) = table.read_entry_at(idx, 2, 3, 5).unwrap();
        assert_eq!((tag, bits, attrs), (LV_NUM, 44, ALL_FLAGS));
        assert!(table.read_entry_at(idx, 2, 4, 5).is_none());
        assert!(table.read_entry_at(idx, 3, 3, 5).is_none());
        assert!(table.read_entry_at(idx, 2, 3, 6).is_none());
        assert!(table.read_entry_at(idx + 1000, 2, 3, 5).is_none());
        assert!(
            table.recorded_unhit(5).is_empty(),
            "a read marks the entry hit"
        );
    }

    #[test]
    fn write_num_at_updates_only_writable_data_entries() {
        let table = PropLeaseTable::new();
        table.record(1, 2, ALL_FLAGS, num(1), 3, 0, 0, 1);
        let idx = table.resolve_entry_idx(1, 2, 3).unwrap();
        assert!(table.write_num_at(idx, 1, 2, 3, 9.5));
        let (tag, bits, _) = table.read_entry_at(idx, 1, 2, 3).unwrap();
        assert_eq!((tag, bits), (LV_NUM, 9.5f64.to_bits()));
        assert_eq!(
            table.take_dirty(),
            vec![(
                1,
                2,
                LeaseVal {
                    tag: LV_NUM,
                    aux: 0,
                    bits: 9.5f64.to_bits(),
                }
            )]
        );
        assert!(!table.write_num_at(idx, 1, 2, 4, 2.0), "epoch must match");
        assert!(!table.write_num_at(idx, 1, 3, 3, 2.0), "key must match");
        assert!(!table.write_num_at(idx, 2, 2, 3, 2.0), "slot must match");
        assert!(!table.write_num_at(idx + 1000, 1, 2, 3, 2.0));
        table.record(1, 4, PROP_FLAG_ENUMERABLE, num(1), 3, 0, 0, 1);
        let ro = table.resolve_entry_idx(1, 4, 3).unwrap();
        assert!(!table.write_num_at(ro, 1, 4, 3, 2.0));
        table.record(1, 5, ALL_FLAGS | PROP_FLAG_VIRTUAL, num(1), 3, 0, 0, 1);
        let virt = table.resolve_entry_idx(1, 5, 3).unwrap();
        assert!(!table.write_num_at(virt, 1, 5, 3, 2.0));
        table.record(1, 6, ALL_FLAGS | PROP_FLAG_INHERITED, num(1), 3, 0, 0, 1);
        let inh = table.resolve_entry_idx(1, 6, 3).unwrap();
        assert!(!table.write_num_at(inh, 1, 6, 3, 2.0));
    }

    #[test]
    fn scalar_set_declines_read_only_virtual_and_inherited_entries() {
        let read_only = PropLeaseTable::new();
        read_only.record(1, 4, PROP_FLAG_ENUMERABLE, num(4), 1, 0, 0, 1);
        assert_eq!(read_only.try_set_scalar(1, 4, num(9), 1, || false), Some(0));
        let virtual_entry = PropLeaseTable::new();
        virtual_entry.record(1, 5, ALL_FLAGS | PROP_FLAG_VIRTUAL, num(5), 1, 0, 0, 1);
        assert_eq!(
            virtual_entry.try_set_scalar(1, 5, num(9), 1, || false),
            None
        );
        let inherited = PropLeaseTable::new();
        inherited.record(1, 6, ALL_FLAGS | PROP_FLAG_INHERITED, num(6), 1, 7, 11, 9);
        assert_eq!(inherited.try_set_scalar(1, 6, num(9), 1, || false), None);
    }

    #[test]
    fn dirty_batch_takes_small_scalars_and_falls_back_for_large_or_special() {
        let mut table = PropLeaseTable::new();
        record_plain(&mut table, 1, 1, 0, 1);
        record_plain(&mut table, 2, 2, 0, 1);
        assert_eq!(table.update(1, 1, num(10), 1), Some(true));
        assert_eq!(table.update(2, 2, num(20), 1), Some(true));
        let mut out = [(0, 0, num(0)); 8];
        assert_eq!(table.take_dirty_batch(&mut out, false), Some(2));
        assert_eq!(out[0], (1, 1, num(10)));
        assert_eq!(out[1], (2, 2, num(20)));
        assert!(table.take_dirty().is_empty());
        assert!(!table.has_dirty_key(1, 1));
        assert!(table.lookup(1, 1, 1).is_some());

        table.record(3, 3, ALL_FLAGS, num(0), 1, 0, 0, 3);
        assert_eq!(
            table.update(
                3,
                3,
                LeaseVal {
                    tag: LV_BOA_STR,
                    aux: 0,
                    bits: 0,
                },
                1,
            ),
            Some(true)
        );
        assert_eq!(table.take_dirty_batch(&mut out, false), None);
        assert_eq!(table.take_dirty().len(), 1);
        assert_eq!(table.take_dirty_batch(&mut out, false), Some(0));

        table.record(4, 4, ALL_FLAGS, num(0), 1, 0, 0, 4);
        assert_eq!(
            table.update(
                4,
                4,
                LeaseVal {
                    tag: LV_OBJ,
                    aux: 1,
                    bits: 2,
                },
                1,
            ),
            Some(true)
        );
        assert_eq!(table.take_dirty_batch(&mut out, false), None);
        assert_eq!(table.take_dirty().len(), 1);

        let mut keys = Vec::new();
        let mut bases = std::collections::HashSet::new();
        let mut key = 1u32;
        while keys.len() < 9 {
            if bases.insert(PropLeaseTable::set_base(5, key)) {
                keys.push(key);
            }
            key += 1;
        }
        for &k in keys.iter() {
            record_plain(&mut table, 5, k, 0, 1);
            assert_eq!(table.update(5, k, num(u64::from(k)), 1), Some(true));
        }
        assert_eq!(table.take_dirty_batch(&mut out, false), None);
        assert_eq!(table.take_dirty().len(), 9);
        assert_eq!(table.take_dirty_batch(&mut out, false), Some(0));
    }

    #[test]
    fn dirty_batch_accepts_boa_str_up_to_24_entries_when_enabled() {
        let table = PropLeaseTable::new();
        let mut keys = Vec::new();
        let mut bases = std::collections::HashSet::new();
        let mut key = 1u32;
        while keys.len() < 24 {
            if bases.insert(PropLeaseTable::set_base(6, key)) {
                keys.push(key);
            }
            key += 1;
        }
        for (i, &k) in keys.iter().enumerate() {
            let val = if i == 0 {
                LeaseVal {
                    tag: LV_BOA_STR,
                    aux: 7,
                    bits: 0,
                }
            } else {
                num(i as u64)
            };
            table.record(6, k, ALL_FLAGS, num(0), 1, 0, 0, 6);
            assert_eq!(table.update(6, k, val, 1), Some(true));
        }
        let mut small = [(0, 0, num(0)); 8];
        assert_eq!(table.take_dirty_batch(&mut small, true), None);
        assert_eq!(table.take_dirty().len(), 24);
        assert_eq!(table.take_dirty_batch(&mut small, true), Some(0));

        for (i, &k) in keys.iter().enumerate() {
            let val = if i == 0 {
                LeaseVal {
                    tag: LV_BOA_STR,
                    aux: 7,
                    bits: 0,
                }
            } else {
                num(i as u64)
            };
            assert_eq!(table.update(6, k, val, 1), Some(true));
        }
        let mut out = [(0, 0, num(0)); 24];
        assert_eq!(table.take_dirty_batch(&mut out, true), Some(24));
        assert_eq!(out[0].2.tag, LV_BOA_STR);
        assert_eq!(out[0].2.aux, 7);
        assert_eq!(out[23], (6, keys[23], num(23)));
        assert!(table.take_dirty().is_empty());

        table.record(7, 1, ALL_FLAGS, num(0), 1, 0, 0, 7);
        assert_eq!(
            table.update(
                7,
                1,
                LeaseVal {
                    tag: LV_OBJ,
                    aux: 1,
                    bits: 2,
                },
                1,
            ),
            Some(true)
        );
        assert_eq!(table.take_dirty_batch(&mut out, true), None);
        assert_eq!(table.take_dirty().len(), 1);
    }

    #[test]
    fn negative_lease_state_tracks_plan_rejection_and_clears_on_reuse() {
        let mut table = NegLeaseTable::new();
        table.record(7, 1, 1, false);
        table.record(7, 2, 1, false);
        assert_eq!(table.lookup_negative_state(7, 1, 1), 1);
        assert_eq!(table.lookup_negative_state(7, 2, 1), 1);
        assert_eq!(table.lookup_negative_state(7, 3, 1), 0);
        assert_eq!(table.lookup_negative_state(7, 1, 0), 0);
        assert_eq!(table.lookup_negative_state(7, 1, 2), 0);
        table.mark_negative_plan_rejected(7, 2, 1);
        assert_eq!(table.lookup_negative_state(7, 1, 1), 1);
        assert_eq!(table.lookup_negative_state(7, 2, 1), 2);
        table.clear_key(7, 1);
        assert_eq!(table.lookup_negative_state(7, 1, 1), 0);
        assert_eq!(table.lookup_negative_state(7, 2, 1), 2);
        table.record(7, 3, 1, false);
        assert_eq!(table.lookup_negative_state(7, 3, 1), 1);
        table.clear_key(7, 3);
        assert_eq!(table.lookup_negative_state(7, 2, 1), 2);
        table.clear_key(7, 2);
        assert_eq!(table.lookup_negative_state(7, 2, 1), 0);

        table.record(7, 1, 1, false);
        table.mark_negative_plan_rejected(7, 1, 1);
        assert_eq!(table.lookup_negative_state(7, 1, 1), 2);
        table.clear_slot(7);
        assert_eq!(table.lookup_negative_state(7, 1, 1), 0);

        table.record(7, 1, 1, false);
        table.record(7, 2, 1, false);
        table.clear_key(7, 1);
        table.mark_negative_plan_rejected(7, 2, 1);
        assert_eq!(table.lookup_negative_state(7, 2, 1), 2);
        table.clear_key(7, 2);
        assert_eq!(table.lookup_negative_state(7, 2, 1), 0);

        table.record(9, 1, 1, true);
        assert_eq!(table.lookup_negative_state(9, 42, 1), 1);
        table.mark_negative_plan_rejected(9, 42, 1);
        assert_eq!(table.lookup_negative_state(9, 42, 1), 2);
        table.record(9, 1, 2, true);
        assert_eq!(table.lookup_negative_state(9, 42, 2), 1);

        table.record(7, 1, 1, false);
        table.mark_negative_plan_rejected(7, 1, 1);
        assert_eq!(table.lookup_negative_state(7, 1, 1), 2);
        let wrapped = 7 + NEG_LEASE_SLOTS as u32;
        table.record(wrapped, 2, 1, false);
        assert_eq!(table.lookup_negative_state(7, 1, 1), 0);
        assert_eq!(table.lookup_negative_state(wrapped, 2, 1), 1);
        table.mark_negative_plan_rejected(wrapped, 2, 1);
        assert_eq!(table.lookup_negative_state(wrapped, 2, 1), 2);
        table.clear_slot(wrapped);
        assert_eq!(table.lookup_negative_state(wrapped, 2, 1), 0);
    }

    #[test]
    fn boa_str_replace_slot_updates_writable_own_entries_only() {
        let boa_str = |aux| LeaseVal {
            tag: LV_BOA_STR,
            aux,
            bits: 0,
        };
        let table = PropLeaseTable::new();
        table.record(1, 1, ALL_FLAGS, boa_str(5), 1, 0, 0, 1);
        let mut seen = Vec::new();
        assert_eq!(
            table.try_boa_str_replace_slot(1, 1, 1, |aux| {
                seen.push(aux);
                true
            }),
            Some(5)
        );
        assert_eq!(seen, vec![5]);
        assert_eq!(table.take_dirty().len(), 1);
        assert_eq!(table.try_boa_str_replace_slot(1, 1, 1, |_| true), Some(5));
        assert_eq!(table.take_dirty().len(), 1);
        assert!(table.take_dirty().is_empty());
        assert_eq!(table.try_boa_str_replace_slot(1, 1, 1, |_| false), None);
        assert!(table.take_dirty().is_empty());
        assert_eq!(table.try_boa_str_replace_slot(1, 1, 2, |_| true), None);
        assert_eq!(table.try_boa_str_replace_slot(2, 1, 1, |_| true), None);

        let read_only = PropLeaseTable::new();
        read_only.record(1, 2, PROP_FLAG_ENUMERABLE, boa_str(6), 1, 0, 0, 1);
        assert_eq!(read_only.try_boa_str_replace_slot(1, 2, 1, |_| true), None);
        assert!(read_only.take_dirty().is_empty());

        let virtual_entry = PropLeaseTable::new();
        virtual_entry.record(1, 3, ALL_FLAGS | PROP_FLAG_VIRTUAL, boa_str(7), 1, 0, 0, 1);
        assert_eq!(
            virtual_entry.try_boa_str_replace_slot(1, 3, 1, |_| true),
            None
        );

        let inherited = PropLeaseTable::new();
        inherited.record(
            1,
            4,
            ALL_FLAGS | PROP_FLAG_INHERITED,
            boa_str(8),
            1,
            7,
            11,
            9,
        );
        assert_eq!(inherited.try_boa_str_replace_slot(1, 4, 1, |_| true), None);

        let numeric = PropLeaseTable::new();
        numeric.record(1, 5, ALL_FLAGS, num(9), 1, 0, 0, 1);
        assert_eq!(numeric.try_boa_str_replace_slot(1, 5, 1, |_| true), None);
        assert!(numeric.take_dirty().is_empty());
    }
}
