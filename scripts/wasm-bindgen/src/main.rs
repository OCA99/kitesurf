// Copyright (c) 2026 Cloudflare, Inc.
// Licensed under the Apache 2.0 license found in the LICENSE file or at:
// https://opensource.org/licenses/Apache-2.0

//! `wasm-bindgen` built from the vendor-patched `wasm-bindgen-cli-support`, whose glue the
//! patched macro and runtime need (scripts/patches/wasm-bindgen-*). It takes the command line
//! the builds pass, `<wasm> --out-dir <dir> [--out-name <name>] --target web [--typescript]`,
//! and sets every other option the way the upstream CLI does when that option is absent.

use anyhow::{bail, Context, Result};
use std::path::PathBuf;
use wasm_bindgen_cli_support::Bindgen;

struct Args {
    input: PathBuf,
    out_dir: PathBuf,
    out_name: Option<String>,
}

fn parse(mut argv: impl Iterator<Item = String>) -> Result<Args> {
    let mut input = None;
    let mut out_dir = None;
    let mut out_name = None;
    let mut target = None;
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--out-dir" => out_dir = Some(argv.next().context("--out-dir needs a value")?),
            "--out-name" => out_name = Some(argv.next().context("--out-name needs a value")?),
            "--target" => target = Some(argv.next().context("--target needs a value")?),
            // Upstream accepts this deprecated flag as a no-op: TypeScript is on by default.
            "--typescript" => {}
            flag if flag.starts_with('-') => bail!("unsupported option {flag}"),
            path if input.is_none() => input = Some(path.to_owned()),
            extra => bail!("unexpected argument {extra}"),
        }
    }
    if target.as_deref() != Some("web") {
        bail!("only --target web is supported");
    }
    Ok(Args {
        input: input.context("missing input wasm")?.into(),
        out_dir: out_dir.context("missing --out-dir")?.into(),
        out_name,
    })
}

fn main() -> Result<()> {
    let args = parse(std::env::args().skip(1))?;
    let mut bindgen = Bindgen::new();
    bindgen.web(true)?;
    // The upstream CLI passes each of these from a flag that is off by default.
    #[allow(deprecated)]
    bindgen
        .input_path(&args.input)
        .browser(false)?
        .debug(false)
        .demangle(true)
        .keep_lld_exports(false)
        .keep_debug(false)
        .split_debug_info(false)
        .remove_name_section(false)
        .remove_producers_section(false)
        .typescript(true)
        .omit_imports(false)
        .omit_default_module_path(false)
        .split_linked_modules(false)
        .js_string_builtins(false)
        .ts_typed_array_buffers(false)
        .reference_types(false)
        .reset_state_function(false)
        .force_enable_abort_handler(false);
    if let Some(name) = &args.out_name {
        bindgen.out_name(name);
    }
    bindgen.generate(&args.out_dir)
}
