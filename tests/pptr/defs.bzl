"""Run each allow-listed upstream Puppeteer spec file as its own cacheable Bazel action."""

load("@aspect_rules_js//js:defs.bzl", "js_run_binary")
load("//bazel:executors.bzl", "PPTR")
load("//bazel:paths.bzl", "bin_relative", "exec_path")

def pptr_spec(name, spec, exec_properties = PPTR, **kwargs):
    """Each spec needs its own engine and writable workspace, because
    Puppeteer's test harness may write output next to the sources."""
    js_run_binary(
        name = name,
        tool = "//scripts:pptr_spec",
        srcs = [
            ":workspace",
            "//bazel:archive_tar",
            "//packages/engine:assets",
            "//packages/engine:dist",
        ],
        outs = [name + "/results.json", name + "/pptr-run.log"],
        out_dirs = [name + "/test-results"],
        args = [
            "--spec",
            spec,
            "--dist",
            bin_relative("packages/engine/dist"),
            "--out-dir",
            bin_relative(native.package_name() + "/" + name),
        ] + select({
            "//bazel:keep_deviations_on": ["--keep-deviations"],
            "//conditions:default": [],
        }),
        env = {
            "KITESURF_BROWSER_WORKSPACE": exec_path(":workspace"),
            "KITESURF_ARCHIVE_TAR": exec_path("//bazel:archive_tar"),
        },
        exec_properties = exec_properties,
        # Each spec boots an engine; run locally all at once, they time out and drop connections.
        # The reservation only affects local scheduling and is not part of the action key.
        resource_set = "cpu_4",
        mnemonic = "PptrSpec",
        progress_message = "puppeteer %s" % spec,
        visibility = ["//scripts:__pkg__"],
        **kwargs
    )
