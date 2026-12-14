// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

use std::cell::{Cell, RefCell};

use wasm_bindgen::prelude::wasm_bindgen;

pub use hotpath_macros::measure;

const CAPACITY: usize = 4096;

thread_local! {
    static SAMPLES: RefCell<Vec<(&'static str, u64)>> = RefCell::new(Vec::with_capacity(CAPACITY));
    static DROPPED: Cell<u64> = const { Cell::new(0) };
}

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn performance_now() -> f64;
}

pub struct Location {
    pub file: &'static str,
    pub line: u32,
    pub column: u32,
}

pub fn register_location(_name: &'static str, _location: &'static Location) {}

pub fn drain() -> String {
    SAMPLES.with_borrow_mut(|samples| {
        let json = serde_json::json!({ "samples": samples, "dropped": DROPPED.replace(0) });
        samples.clear();
        json.to_string()
    })
}

fn record(name: &'static str, elapsed_ns: u64) {
    SAMPLES.with_borrow_mut(|samples| {
        if samples.len() < CAPACITY {
            samples.push((name, elapsed_ns));
        } else {
            DROPPED.set(DROPPED.get() + 1);
        }
    });
}

// The paths hotpath-macros 0.34 expands a sync `#[measure]` to; async fns and
// `log`/`future` expand to items this crate lacks, so they fail to compile.
pub mod functions {
    pub struct MeasurementGuardSync {
        name: &'static str,
        start: f64,
    }

    impl Drop for MeasurementGuardSync {
        fn drop(&mut self) {
            let elapsed_ms = super::performance_now() - self.start;
            super::record(self.name, (elapsed_ms * 1e6) as u64);
        }
    }

    pub fn build_measurement_guard_sync(
        name: &'static str,
        _wrapper: bool,
    ) -> MeasurementGuardSync {
        MeasurementGuardSync {
            name,
            start: super::performance_now(),
        }
    }

    pub fn function_name(site_type_name: &'static str, _is_async: bool) -> &'static str {
        site_type_name
            .strip_suffix("::__hotpath_site")
            .unwrap_or(site_type_name)
    }

    pub fn register_function_label(_label: &'static str, _symbol: Option<&'static str>) {}
}
