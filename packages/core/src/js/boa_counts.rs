// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

use std::collections::BTreeMap;

use boa_engine::{ast, gc, parser, Context, Script, Source};
use wasm_bindgen::prelude::*;

fn take() -> BTreeMap<&'static str, u64> {
    let alloc = crate::swap_alloc::take_counts();
    let counts = ast::ks_counts::take()
        .chain(parser::ks_counts::take())
        .chain(boa_engine::ks_counts::take())
        .chain(gc::ks_counts::take())
        .chain(alloc)
        .filter(|(_, n)| *n != 0)
        .collect();
    // Materializing a report allocates too. Don't charge it to the next phase
    // or let the measurement allocate inside the allocator it observes.
    crate::swap_alloc::take_counts();
    counts
}

#[wasm_bindgen]
pub fn ks_boa_counts(src: &str) -> Result<String, JsValue> {
    gc::force_collect();
    drop(take());
    let mut ctx = Context::default();
    let context = take();
    let script =
        Script::parse(Source::from_bytes(src), None, &mut ctx).map_err(|e| e.to_string())?;
    let parse = take();
    script.codeblock(&mut ctx).map_err(|e| e.to_string())?;
    let compile = take();
    let value = script.evaluate(&mut ctx).map_err(|e| e.to_string())?;
    let execute = take();
    let result = value.display().to_string();
    drop((value, script, ctx));
    gc::force_collect();
    let cleanup = take();
    Ok(serde_json::json!({
        "result": result, "context": context, "parse": parse,
        "compile": compile, "execute": execute, "cleanup": cleanup,
    })
    .to_string())
}
