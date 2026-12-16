"""Build wasm32 std with the same pinned nightly and flags as the core crate."""

load("@rules_cc//cc:action_names.bzl", "ACTION_NAMES")
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@wasm32_unwind_std//:flags.bzl", "BUILD_STD", "RUSTFLAGS")

STD_CRATES = [
    "addr2line",
    "adler2",
    "alloc",
    "cfg_if",
    "compiler_builtins",
    "core",
    "dlmalloc",
    "gimli",
    "hashbrown",
    "libc",
    "memchr",
    "miniz_oxide",
    "object",
    "panic_abort",
    "panic_unwind",
    "proc_macro",
    "rustc_demangle",
    "rustc_literal_escaper",
    "rustc_std_workspace_alloc",
    "rustc_std_workspace_core",
    "std",
    "std_detect",
    "unwind",
]

_PROFILE = """\
[package]
name = "std_stub"
version = "0.0.0"
edition = "2021"

[lib]
crate-type = ["cdylib", "rlib"]

[profile.release]
opt-level = 3
lto = true
codegen-units = 1

[workspace]
"""

def _wasm_std_impl(ctx):
    outputs = [
        ctx.actions.declare_file("lib/rustlib/wasm32-unknown-unknown/lib/lib%s.rlib" % crate)
        for crate in STD_CRATES
    ]
    rustc = ctx.file._rustc
    cargo = ctx.file._cargo
    # The target platform is wasm32, but Cargo compiles and links its build scripts for
    # the executor. Resolving CC and Python in target configuration would select neither.
    cc = ctx.attr._host_cc[cc_common.CcToolchainInfo]
    features = cc_common.configure_features(ctx = ctx, cc_toolchain = cc)
    link = {
        "action_name": ACTION_NAMES.cpp_link_executable,
        "feature_configuration": features,
    }
    variables = cc_common.create_link_variables(cc_toolchain = cc, feature_configuration = features)
    python = ctx.attr._python[platform_common.ToolchainInfo].py3_runtime
    args = ctx.actions.args()
    args.add_all(["-I", ctx.file._driver.path])
    args.add(json.encode({
        "library": ctx.file.library.path,
        "vendor": ctx.file.vendor.path,
        "out": outputs[0].dirname,
        "rustc": rustc.path,
        "cargo": cargo.path,
        "cc": cc.compiler_executable,
        "ar": cc.ar_executable,
        "sysroot": cc.sysroot,
        "linker": cc_common.get_tool_for_action(**link),
        "link_flags": cc_common.get_memory_inefficient_command_line(variables = variables, **link),
        "crates": STD_CRATES,
        "profile": _PROFILE,
        "rustflags": RUSTFLAGS,
        "build_std": BUILD_STD,
    }))
    ctx.actions.run(
        executable = python.interpreter,
        env = cc_common.get_environment_variables(variables = variables, **link),
        arguments = [args],
        inputs = depset([ctx.file._driver, ctx.file.library, ctx.file.vendor, rustc, cargo], transitive = [
            cc.all_files,
            python.files,
            ctx.attr._rustc_lib.files,
            ctx.attr._host_std.files,
            ctx.attr._linker.files,
            ctx.attr._linker.default_runfiles.files,
        ]),
        outputs = outputs,
        mnemonic = "RustBuildStd",
        progress_message = "cargo -Zbuild-std for wasm32 (%s)" % ",".join(BUILD_STD),
        toolchain = None,
    )
    return [DefaultInfo(files = depset(outputs))]

wasm_std = rule(
    implementation = _wasm_std_impl,
    fragments = ["cpp"],
    attrs = {
        "library": attr.label(mandatory = True, allow_single_file = True),
        "vendor": attr.label(mandatory = True, allow_single_file = True),
        "_driver": attr.label(default = "//bazel/rust:build_std.py", allow_single_file = True),
        "_host_cc": attr.label(default = "@rules_cc//cc:current_cc_toolchain", cfg = "exec"),
        "_python": attr.label(default = "@rules_python//python:current_py_toolchain", cfg = "exec"),
        "_cargo": attr.label(
            default = "//bazel/rust:exec_cargo",
            cfg = "exec",
            allow_single_file = True,
        ),
        "_host_std": attr.label(
            default = "//bazel/rust:host_std",
            cfg = "exec",
        ),
        "_linker": attr.label(default = "//bazel/rust:exec_rust-lld", cfg = "exec"),
        "_rustc": attr.label(
            default = "//bazel/rust:exec_rustc",
            cfg = "exec",
            allow_single_file = True,
        ),
        "_rustc_lib": attr.label(default = "//bazel/rust:exec_rustc_lib", cfg = "exec"),
    },
)
