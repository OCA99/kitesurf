// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! Boa evaluation of page expressions and its bridge to the V8 page isolate.

#[cfg(ks_boa_counts)]
mod boa_counts;
#[cfg(ks_boa_phases)]
mod boa_phases;
pub(crate) mod boa_array_iter;
#[cfg(target_arch = "wasm32")]
pub(crate) mod boa_eval;
#[cfg(target_arch = "wasm32")]
pub(crate) mod boa_bridge;
#[cfg(target_arch = "wasm32")]
pub(crate) mod boa_rejections;
pub(crate) mod boa_cc_graph;
#[cfg(target_arch = "wasm32")]
pub(crate) mod dom_fastpath;
#[cfg(target_arch = "wasm32")]
pub(crate) mod index_lease;
pub(crate) mod lease_table;
#[cfg(target_arch = "wasm32")]
pub(crate) mod exports;
pub(crate) mod import_scripts;
pub(crate) mod v8_scalar_plan;
// Only the wasm-only boa bridge and the wasm clock read it.
#[cfg(target_arch = "wasm32")]
pub(crate) mod internals;

#[cfg(test)]
mod tests;
