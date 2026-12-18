// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Flat epoch-guarded property lease table, free of Boa and wasm types for host tests.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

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

#[derive(Clone, Copy)]
struct NegLeaseSlot {
    slot: u32,
    epoch: u32,
    neg_obj: bool,
    len: u8,
    keys: [u32; 8],
}

impl NegLeaseSlot {
    const EMPTY: Self = Self {
        slot: 0,
        epoch: 0,
        neg_obj: false,
        len: 0,
        keys: [0; 8],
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
        }
        if obj_ineligible {
            bucket.neg_obj = true;
            bucket.len = 0;
        } else if !bucket.neg_obj && !bucket.keys[..usize::from(bucket.len)].contains(&key_id) {
            if usize::from(bucket.len) >= NEG_LEASE_KEYS {
                bucket.neg_obj = true;
                bucket.len = 0;
            } else {
                bucket.keys[usize::from(bucket.len)] = key_id;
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
            bucket.keys[i] = bucket.keys[len - 1];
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

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct PropLeaseEntry {
    bits: u64,
    slot: u32,
    key_id: u32,
    epoch: u32,
    proto_epoch: u32,
    aux: u32,
    flags: u8,
    tag: u8,
    meta: u16,
}
const _: () = assert!(std::mem::size_of::<PropLeaseEntry>() == 32);

impl PropLeaseEntry {
    const EMPTY: Self = Self {
        bits: 0,
        slot: 0,
        key_id: 0,
        epoch: 0,
        proto_epoch: 0,
        aux: 0,
        flags: 0,
        tag: 0,
        meta: 0,
    };

    #[inline]
    fn val(&self) -> LeaseVal {
        LeaseVal {
            tag: self.tag & TAG_MASK,
            aux: self.aux,
            bits: self.bits,
        }
    }

    #[inline]
    pub(crate) fn value_tag(&self) -> u8 {
        self.tag & TAG_MASK
    }

    #[inline]
    pub(crate) fn bits(&self) -> u64 {
        self.bits
    }

    #[inline]
    pub(crate) fn aux(&self) -> u32 {
        self.aux
    }

    #[inline]
    pub(crate) fn flags(&self) -> u8 {
        self.flags & PROP_FLAG_VALUES
    }

    #[inline]
    pub(crate) fn proto_epoch(&self) -> u32 {
        self.proto_epoch
    }

    #[inline]
    pub(crate) fn meta(&self) -> u16 {
        self.meta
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
    dirty: Vec<u16>,
    recorded: Vec<u16>,
    inherited: Vec<InheritedMeta>,
    inherited_free: Vec<u16>,
}

impl PropLeaseTable {
    pub(crate) const fn new() -> Self {
        Self {
            entries: [const { PropLeaseEntry::EMPTY }; PROP_LEASE_ENTRIES],
            dirty: Vec::new(),
            recorded: Vec::new(),
            inherited: Vec::new(),
            inherited_free: Vec::new(),
        }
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
        let e = &entries[base];
        if e.key_id == key_id && e.slot == slot && e.epoch == epoch {
            return Some(base);
        }
        let e = &entries[base + 1];
        if e.key_id == key_id && e.slot == slot && e.epoch == epoch {
            return Some(base + 1);
        }
        None
    }

    fn release_meta(&mut self, idx: usize) {
        let meta = self.entries[idx].meta;
        if meta == 0 {
            return;
        }
        self.entries[idx].meta = 0;
        self.inherited[(meta - 1) as usize] = InheritedMeta {
            key_gen: 0,
            holder_slot: 0,
        };
        self.inherited_free.push(meta - 1);
    }

    fn store_meta(&mut self, idx: usize, key_gen: u32, holder_slot: u32) -> bool {
        let meta = self.entries[idx].meta;
        if meta != 0 {
            self.inherited[(meta - 1) as usize] = InheritedMeta {
                key_gen,
                holder_slot,
            };
            return true;
        }
        let slot = if let Some(slot) = self.inherited_free.pop() {
            self.inherited[slot as usize] = InheritedMeta {
                key_gen,
                holder_slot,
            };
            slot
        } else {
            if self.inherited.len() >= PROP_LEASE_ENTRIES {
                return false;
            }
            let slot = self.inherited.len() as u16;
            self.inherited.push(InheritedMeta {
                key_gen,
                holder_slot,
            });
            slot
        };
        self.entries[idx].meta = slot + 1;
        true
    }

    #[inline]
    fn mark_recorded(&mut self, idx: usize) {
        let e = &mut self.entries[idx];
        if e.tag & TAG_RECORDED != 0 {
            return;
        }
        e.tag |= TAG_RECORDED;
        self.recorded.push(idx as u16);
    }

    fn clear_entry(&mut self, idx: usize) {
        self.release_meta(idx);
        self.entries[idx] = PropLeaseEntry::EMPTY;
    }

    fn choose_way(&self, base: usize, epoch: u32) -> Option<usize> {
        for way in 0..PROP_LEASE_WAYS {
            let e = &self.entries[base + way];
            let reusable = e.key_id == 0 || (e.epoch != epoch && e.flags & PROP_FLAG_DIRTY == 0);
            if reusable {
                return Some(base + way);
            }
        }
        for way in 0..PROP_LEASE_WAYS {
            if self.entries[base + way].flags & PROP_FLAG_DIRTY == 0 {
                return Some(base + way);
            }
        }
        None
    }

    #[inline]
    pub(crate) fn find_hit(
        &mut self,
        slot: u32,
        key_id: u32,
        epoch: u32,
    ) -> Option<&PropLeaseEntry> {
        let base = Self::base(slot, key_id);
        let idx = Self::find(&self.entries, base, slot, key_id, epoch)?;
        self.entries[idx].tag |= TAG_HIT;
        Some(&self.entries[idx])
    }

    #[inline]
    pub(crate) fn contains(&self, slot: u32, key_id: u32, epoch: u32) -> bool {
        let base = Self::base(slot, key_id);
        Self::find(&self.entries, base, slot, key_id, epoch).is_some()
    }

    #[inline]
    pub(crate) fn inherited_key_gen(&self, meta: u16) -> u32 {
        meta.checked_sub(1)
            .and_then(|idx| self.inherited.get(usize::from(idx)))
            .map_or(0, |m| m.key_gen)
    }

    #[inline]
    pub(crate) fn lookup(
        &mut self,
        slot: u32,
        key_id: u32,
        epoch: u32,
    ) -> Option<LeaseHit> {
        let e = *self.find_hit(slot, key_id, epoch)?;
        let flags = e.flags & PROP_FLAG_VALUES;
        if flags & PROP_FLAG_INHERITED != 0 {
            if e.meta != 0 {
                let meta = self.inherited[(e.meta - 1) as usize];
                return Some(LeaseHit {
                    val: e.val(),
                    flags,
                    proto_epoch: e.proto_epoch,
                    key_gen: meta.key_gen,
                    holder_slot: meta.holder_slot,
                });
            }
            return Some(LeaseHit {
                val: e.val(),
                flags,
                proto_epoch: e.proto_epoch,
                key_gen: 0,
                holder_slot: 0,
            });
        }
        Some(LeaseHit {
            val: e.val(),
            flags,
            proto_epoch: e.proto_epoch,
            key_gen: 0,
            holder_slot: e.slot,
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
            let reusable = e.key_id == 0 || (e.epoch != epoch && e.flags & PROP_FLAG_DIRTY == 0);
            if reusable {
                return false;
            }
            dirty_occupied |= e.flags & PROP_FLAG_DIRTY != 0;
        }
        dirty_occupied
    }

    pub(crate) fn record(
        &mut self,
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
            } else if self.entries[idx].meta != 0 {
                self.release_meta(idx);
            }
            let keep = self.entries[idx].tag & !TAG_MASK;
            let e = &mut self.entries[idx];
            e.flags = (flags & PROP_FLAG_VALUES) | (e.flags & (PROP_FLAG_LISTED | PROP_FLAG_DIRTY));
            e.tag = (val.tag & TAG_MASK) | keep;
            e.aux = val.aux;
            e.bits = val.bits;
            e.proto_epoch = proto_epoch;
            self.mark_recorded(idx);
            return true;
        }
        let Some(idx) = self.choose_way(base, epoch) else {
            return false;
        };
        if self.entries[idx].key_id != 0 {
            self.release_meta(idx);
        }
        self.entries[idx] = PropLeaseEntry {
            bits: val.bits,
            slot,
            key_id,
            epoch,
            proto_epoch,
            aux: val.aux,
            flags: flags & PROP_FLAG_VALUES,
            tag: val.tag & TAG_MASK,
            meta: 0,
        };
        if inherited && !self.store_meta(idx, key_gen, holder_slot) {
            self.entries[idx] = PropLeaseEntry::EMPTY;
            return false;
        }
        self.mark_recorded(idx);
        true
    }

    #[inline]
    pub(crate) fn try_set_scalar(
        &mut self,
        slot: u32,
        key_id: u32,
        val: LeaseVal,
        epoch: u32,
        creatable: impl FnOnce() -> bool,
    ) -> Option<u8> {
        let base = Self::base(slot, key_id);
        if let Some(idx) = Self::find(&self.entries, base, slot, key_id, epoch) {
            let e = &mut self.entries[idx];
            if e.flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) != 0 {
                return None;
            }
            if e.flags & PROP_FLAG_WRITABLE == 0 {
                return Some(0);
            }
            e.tag = (e.tag & !TAG_MASK) | (val.tag & TAG_MASK);
            e.aux = val.aux;
            e.bits = val.bits;
            if e.flags & PROP_FLAG_DIRTY == 0 {
                e.flags |= PROP_FLAG_DIRTY;
                if e.flags & PROP_FLAG_LISTED == 0 {
                    e.flags |= PROP_FLAG_LISTED;
                    self.dirty.push(idx as u16);
                }
            }
            return Some(1);
        }
        if !creatable() {
            return None;
        }
        let Some(idx) = self.choose_way(base, epoch) else {
            return None;
        };
        if self.entries[idx].key_id != 0 {
            self.release_meta(idx);
        }
        self.entries[idx] = PropLeaseEntry {
            bits: val.bits,
            slot,
            key_id,
            epoch,
            proto_epoch: 0,
            aux: val.aux,
            flags: PROP_FLAG_WRITABLE
                | PROP_FLAG_ENUMERABLE
                | PROP_FLAG_CONFIGURABLE
                | PROP_FLAG_NEW
                | PROP_FLAG_DIRTY
                | PROP_FLAG_LISTED,
            tag: val.tag & TAG_MASK,
            meta: 0,
        };
        self.dirty.push(idx as u16);
        self.mark_recorded(idx);
        Some(2)
    }

    #[inline]
    pub(crate) fn update(
        &mut self,
        slot: u32,
        key_id: u32,
        val: LeaseVal,
        epoch: u32,
    ) -> Option<bool> {
        let base = Self::base(slot, key_id);
        let idx = Self::find(&self.entries, base, slot, key_id, epoch)?;
        let e = &mut self.entries[idx];
        if e.flags & (PROP_FLAG_VIRTUAL | PROP_FLAG_INHERITED) != 0 {
            return None;
        }
        if e.flags & PROP_FLAG_WRITABLE == 0 {
            return Some(false);
        }
        e.tag = (e.tag & !TAG_MASK) | (val.tag & TAG_MASK);
        e.aux = val.aux;
        e.bits = val.bits;
        if e.flags & PROP_FLAG_DIRTY == 0 {
            e.flags |= PROP_FLAG_DIRTY;
            if e.flags & PROP_FLAG_LISTED == 0 {
                e.flags |= PROP_FLAG_LISTED;
                self.dirty.push(idx as u16);
            }
        }
        self.mark_recorded(idx);
        Some(true)
    }

    pub(crate) fn remove(&mut self, slot: u32, key_id: u32, epoch: u32) {
        let base = Self::base(slot, key_id);
        let Some(idx) = Self::find(&self.entries, base, slot, key_id, epoch) else {
            return;
        };
        if self.entries[idx].flags & PROP_FLAG_DIRTY == 0 {
            self.clear_entry(idx);
        }
    }

    pub(crate) fn take_new(&mut self, slot: u32, key_id: u32, epoch: u32) -> bool {
        let base = Self::base(slot, key_id);
        let Some(idx) = Self::find(&self.entries, base, slot, key_id, epoch) else {
            return false;
        };
        let e = &self.entries[idx];
        if e.flags & PROP_FLAG_DIRTY == 0 || e.flags & PROP_FLAG_NEW == 0 {
            return false;
        }
        self.clear_entry(idx);
        true
    }

    pub(crate) fn has_dirty_key(&self, key_id: u32, epoch: u32) -> bool {
        self.dirty.iter().any(|&idx| {
            let e = &self.entries[usize::from(idx)];
            e.key_id == key_id && e.epoch == epoch && e.flags & PROP_FLAG_DIRTY != 0
        })
    }

    pub(crate) fn take_dirty(&mut self) -> Vec<(u32, u32, LeaseVal)> {
        let dirty = std::mem::take(&mut self.dirty);
        let mut out = Vec::with_capacity(dirty.len());
        for idx in dirty {
            let e = &mut self.entries[usize::from(idx)];
            e.flags &= !PROP_FLAG_LISTED;
            if e.key_id == 0 || e.flags & PROP_FLAG_DIRTY == 0 {
                continue;
            }
            e.flags &= !(PROP_FLAG_DIRTY | PROP_FLAG_NEW);
            out.push((e.slot, e.key_id, e.val()));
        }
        out
    }

    // Recorded entries never read before invalidation become one-shot negatives.
    pub(crate) fn recorded_unhit(&mut self, epoch: u32) -> Vec<(u32, u32)> {
        let recorded = std::mem::take(&mut self.recorded);
        let mut out = Vec::new();
        for idx in recorded {
            let idx = usize::from(idx);
            let e = &mut self.entries[idx];
            if e.key_id == 0 || e.epoch != epoch || e.tag & TAG_RECORDED == 0 {
                continue;
            }
            e.tag &= !TAG_RECORDED;
            if e.tag & TAG_HIT == 0 && e.flags & PROP_FLAG_DIRTY == 0 {
                out.push((e.slot, e.key_id));
                self.release_meta(idx);
                self.entries[idx] = PropLeaseEntry::EMPTY;
            }
        }
        out
    }

    pub(crate) fn clear_recorded(&mut self) {
        let recorded = std::mem::take(&mut self.recorded);
        for idx in recorded {
            let e = &mut self.entries[usize::from(idx)];
            e.tag &= !TAG_RECORDED;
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
        assert!(table.recorded_unhit(1).is_empty(), "hit entries stay leased");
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
        let mut table = PropLeaseTable::new();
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
        assert_eq!(table.inherited_free.len(), 1);
        record_plain(&mut table, 2, 2, 5, 1);
        let hit = table.lookup(2, 2, 1).unwrap();
        assert_eq!(hit.holder_slot, 2);
    }

    #[test]
    fn new_property_leases_take_new_drops_pending_write() {
        let mut table = PropLeaseTable::new();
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
        assert!(table.lookup(7, 9, 1), "ninth key makes the whole object negative");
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
}
