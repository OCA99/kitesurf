"""Build Boa's native conformance runner with the execution platform's toolchain."""

load("@rules_cc//cc:action_names.bzl", "ACTION_NAMES")
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")

def _boa_tester_impl(ctx):
    out = ctx.actions.declare_file(ctx.label.name)
    cc = ctx.attr._cc[cc_common.CcToolchainInfo]
    features = cc_common.configure_features(ctx = ctx, cc_toolchain = cc)
    link = {
        "action_name": ACTION_NAMES.cpp_link_executable,
        "feature_configuration": features,
    }
    variables = cc_common.create_link_variables(cc_toolchain = cc, feature_configuration = features)
    python = ctx.attr._python[platform_common.ToolchainInfo].py3_runtime
    ctx.actions.run(
        executable = python.interpreter,
        arguments = ["-I", ctx.file._driver.path, json.encode({
            "source": ctx.file._lock.dirname,
            "cargo": ctx.file._cargo.path,
            "rustc": ctx.file._rustc.path,
            "linker": cc_common.get_tool_for_action(**link),
            "link_flags": cc_common.get_memory_inefficient_command_line(variables = variables, **link),
            "out": out.path,
        })],
        inputs = depset([ctx.file._driver, ctx.file._rustc, ctx.file._cargo], transitive = [
            cc.all_files,
            python.files,
            ctx.attr._sources.files,
            ctx.attr._rustc_lib.files,
            ctx.attr._std.files,
            ctx.attr._lld.files,
            ctx.attr._lld.default_runfiles.files,
        ]),
        env = cc_common.get_environment_variables(variables = variables, **link),
        outputs = [out],
        mnemonic = "BuildBoaTester",
        progress_message = "Building Boa's Test262 runner offline",
        toolchain = None,
    )
    return [DefaultInfo(executable = out)]

boa_tester = rule(
    implementation = _boa_tester_impl,
    executable = True,
    fragments = ["cpp"],
    attrs = {
        "_sources": attr.label(default = "@boa_tester//:sources"),
        "_lock": attr.label(default = "@boa_tester//:boa/Cargo.lock", allow_single_file = True),
        "_driver": attr.label(default = "//bazel/rust:build_boa.py", allow_single_file = True),
        "_cc": attr.label(default = "@rules_cc//cc:current_cc_toolchain", cfg = "exec"),
        "_python": attr.label(default = "@rules_python//python:current_py_toolchain", cfg = "exec"),
        "_cargo": attr.label(default = "//bazel/rust:exec_cargo", cfg = "exec", allow_single_file = True),
        "_rustc": attr.label(default = "//bazel/rust:exec_rustc", cfg = "exec", allow_single_file = True),
        "_rustc_lib": attr.label(default = "//bazel/rust:exec_rustc_lib", cfg = "exec"),
        "_std": attr.label(default = "//bazel/rust:host_std", cfg = "exec"),
        "_lld": attr.label(default = "//bazel/rust:exec_rust-lld", cfg = "exec"),
    },
)
