"""Build each test workspace once so parallel specs and report generation
cannot install different dependency versions or rebuild the same checkout."""

load("@aspect_rules_js//js:defs.bzl", "js_run_binary")
load("//bazel:paths.bzl", "bin_relative", "exec_path")

def browser_workspace(suite, exec_properties):
    """A tarball preserves the relative npm workspace links even when local
    sandboxes and remote executors materialize runfiles differently."""
    repo = "@%s_sources//:" % suite
    srcs = [
        repo + "source.tar.gz",
        repo + "tarballs.json",
        "@browser_npm//file",
        "//bazel:archive_tar",
        "//bazel:fixture_git",
    ]
    js_run_binary(
        name = "workspace",
        tool = "//scripts:" + suite + "_build",
        srcs = srcs + [repo + "tarballs"] + select({
            "@platforms//os:macos": [],
            "//conditions:default": ["//bazel:busybox"],
        }),
        copy_srcs_to_bin = False,
        args = [suite] + [exec_path(src) for src in srcs] + [
            bin_relative(native.package_name() + "/workspace.tar.gz"),
        ] + select({
            "@platforms//os:macos": ["/bin/sh"],
            "//conditions:default": [exec_path("//bazel:busybox")],
        }),
        outs = ["workspace.tar.gz"],
        exec_properties = exec_properties,
        mnemonic = "BrowserWorkspace",
        progress_message = "Preparing " + suite + " offline",
        resource_set = "cpu_4",
    )
