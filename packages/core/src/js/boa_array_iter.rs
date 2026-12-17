// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Snapshots a Boa realm's own `Array.prototype` iterable methods before page scripts can
//! replace them, in the realm's host-defined data so the snapshot lives as long as the realm.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

use boa_engine::{Context, JsObject, JsString};

pub(crate) const ARRAY_ITER_METHOD_NAMES: [&str; 4] = ["entries", "keys", "values", "forEach"];

struct BoaArrayIterMethods {
    methods: [Option<JsObject>; 4],
}

impl boa_engine::gc::Finalize for BoaArrayIterMethods {}
// SAFETY: traces every snapshotted method, the only GC-managed fields.
unsafe impl boa_engine::gc::Trace for BoaArrayIterMethods {
    boa_engine::gc::custom_trace!(this, mark, {
        for method in this.methods.iter().flatten() {
            mark(method);
        }
    });
}
impl boa_engine::JsData for BoaArrayIterMethods {}

/// Records the active realm's current `Array.prototype` iterable methods.
pub(crate) fn snapshot_boa_array_iter_methods(ctx: &mut Context) {
    let realm = ctx.realm().clone();
    let array_proto = ctx.intrinsics().constructors().array().prototype();
    let methods = std::array::from_fn(|index| {
        array_proto
            .get(JsString::from(ARRAY_ITER_METHOD_NAMES[index]), ctx)
            .ok()
            .and_then(|value| value.as_object())
    });
    let _ = realm
        .host_defined_mut()
        .insert(BoaArrayIterMethods { methods });
}

fn snapshot_method(offset: usize, ctx: &Context) -> Option<Option<JsObject>> {
    let realm = ctx.realm();
    let host = realm.host_defined();
    host.get::<BoaArrayIterMethods>()
        .map(|snapshot| snapshot.methods[offset].clone())
}

/// Returns the snapshotted method at `offset`, snapshotting the realm once if absent.
pub(crate) fn boa_array_iter_method(offset: usize, ctx: &mut Context) -> Option<JsObject> {
    if offset >= ARRAY_ITER_METHOD_NAMES.len() {
        return None;
    }
    match snapshot_method(offset, ctx) {
        Some(method) => method,
        None => {
            snapshot_boa_array_iter_methods(ctx);
            snapshot_method(offset, ctx).flatten()
        }
    }
}
