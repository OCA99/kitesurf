// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! A Boa realm's iterable methods are snapshotted before page code can replace them, so a V8
//! intrinsic method still maps to the realm's original function after a page patch.

#![cfg(test)]

use boa_engine::{Context, JsObject, JsString, Source};

use crate::js::boa_array_iter::{
    boa_array_iter_method, snapshot_boa_array_iter_methods, ARRAY_ITER_METHOD_NAMES,
};

#[test]
fn snapshot_keeps_intrinsic_methods_after_page_replacement() {
    let mut ctx = Context::default();
    let array_proto = ctx.intrinsics().constructors().array().prototype();
    let originals: Vec<JsObject> = ARRAY_ITER_METHOD_NAMES
        .iter()
        .map(|name| {
            array_proto
                .get(JsString::from(*name), &mut ctx)
                .expect("intrinsic method")
                .as_object()
                .expect("intrinsic method is callable")
        })
        .collect();
    snapshot_boa_array_iter_methods(&mut ctx);

    ctx.eval(Source::from_bytes(
        b"for (const name of ['entries', 'keys', 'values', 'forEach']) {\
            Array.prototype[name] = function replacement() {};\
          }",
    ))
    .expect("page patch");

    for (offset, name) in ARRAY_ITER_METHOD_NAMES.iter().enumerate() {
        let replaced = array_proto
            .get(JsString::from(*name), &mut ctx)
            .expect("patched method")
            .as_object()
            .expect("patched method is callable");
        assert!(
            !JsObject::equals(&originals[offset], &replaced),
            "{name} must be replaced on the live prototype"
        );
        let snapshotted = boa_array_iter_method(offset, &mut ctx)
            .unwrap_or_else(|| panic!("{name} snapshot missing"));
        assert!(
            JsObject::equals(&originals[offset], &snapshotted),
            "{name} must return the realm's original intrinsic"
        );
    }
}
