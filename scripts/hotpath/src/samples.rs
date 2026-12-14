// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

use std::collections::HashSet;
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::Value;

#[derive(Default)]
pub struct Samples {
    names: HashSet<&'static str>,
}

impl Samples {
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub fn record(&mut self, batch: &Value, suffix: &str) -> Result<()> {
        let dropped = batch["dropped"]
            .as_u64()
            .context("missing Wasm hotpath data")?;
        ensure!(dropped == 0, "dropped {dropped} Wasm timing samples");
        for sample in batch["samples"]
            .as_array()
            .context("missing Wasm samples")?
        {
            let name = sample[0].as_str().context("missing Wasm function name")?;
            let ns = sample[1].as_u64().context("missing Wasm duration")?;
            let label = self.intern(&format!("{name}{suffix}"))?;
            hotpath::record_external_timing(label, Duration::from_nanos(ns));
        }
        Ok(())
    }

    // Hotpath holds static labels until shutdown. Bound the number and size of strings
    // retained across all the isolates and benchmark cases in this process.
    fn intern(&mut self, name: &str) -> Result<&'static str> {
        if let Some(&key) = self.names.get(name) {
            return Ok(key);
        }
        ensure!(
            self.names.len() < 128 && name.len() <= 512,
            "too many or oversized Wasm labels"
        );
        let key: &'static str = Box::leak(name.to_owned().into_boxed_str());
        self.names.insert(key);
        Ok(key)
    }
}
