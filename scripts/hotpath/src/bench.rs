// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

mod samples;

use std::collections::HashMap;
use std::process::Command;

use anyhow::{ensure, Context, Result};
use serde_json::Value;

#[hotpath::main(report = "functions-timing", limit = 0)]
fn instrumented(mut bench: Command) -> Result<()> {
    let out = bench
        .output()
        .context("running workerd bench with probes")?;
    let mut samples = samples::Samples::default();
    let mut batches = HashMap::<String, usize>::new();
    for line in std::str::from_utf8(&out.stderr)?.lines() {
        let Some(payload) = line.strip_prefix("HOTPATH:") else {
            eprintln!("{line}");
            continue;
        };
        let (case, batch): (String, Value) = serde_json::from_str(payload)?;
        ensure!(
            batch["samples"]
                .as_array()
                .is_some_and(|events| !events.is_empty()),
            "{case}: no probes fired inside timed batch"
        );
        samples.record(&batch, &format!(" [{case}]"))?;
        *batches.entry(case).or_default() += 1;
    }
    ensure!(
        out.status.success(),
        "instrumented workerd exited with {}",
        out.status
    );
    let report: Value = serde_json::from_slice(&out.stdout)?;
    let cases = report["groups"][0]["cases"]
        .as_array()
        .context("missing workerd cases")?;
    for case in cases {
        let name = case["name"].as_str().context("missing case name")?;
        ensure!(case["status"] == "ok", "{name}: {}", case["error"]);
        let count = case["wallNs"]["samples"]
            .as_array()
            .context("missing batches")?
            .len();
        ensure!(
            batches.remove(name) == Some(count),
            "incomplete Wasm samples for {name}"
        );
    }
    ensure!(
        batches.is_empty() && !samples.is_empty(),
        "missing or unmatched profiling data"
    );
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let mut bench = Command::new(args.next().context("missing workerd path")?);
    let mode = args.next().context("missing benchmark mode")?;
    bench.args(["bench", "--no-startup"]).args(args);
    if mode == "profile" {
        instrumented(bench)
    } else {
        let status = bench.status().context("running workerd bench")?;
        ensure!(status.success(), "workerd bench exited with {status}");
        Ok(())
    }
}
