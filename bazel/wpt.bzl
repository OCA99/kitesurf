"""Bind the WPT archive and standalone WebIDL inputs to the same pin.
A stale archive must fail before it can populate the action cache."""

def _wpt_impl(ctx):
    pin = json.decode(ctx.read(ctx.attr.pin))
    if len(pin["sha256"]) != 64:
        fail("WPT requires an archive SHA-256 in the revision file")
    ctx.download(
        "https://codeload.github.com/web-platform-tests/wpt/tar.gz/" + pin["revision"],
        output = "wpt.tar.gz",
        sha256 = pin["sha256"],
    )
    ctx.file(".revision", pin["revision"] + "\n")

    # WebIDL checks read only interfaces. Don't make every test sandbox stage
    # the entire checkout or pass the 160k files through the remote input tree.
    os = "darwin" if ctx.os.name == "mac os x" else "linux"
    arch = "arm64" if ctx.os.arch in ("aarch64", "arm64") else "amd64"
    tar = ctx.path(Label("@bsd_tar_toolchains_%s_%s//:tar" % (os, arch)))
    result = ctx.execute([
        tar,
        "-xf",
        "wpt.tar.gz",
        "--strip-components=1",
        "wpt-" + pin["revision"] + "/interfaces",
    ])
    if result.return_code:
        fail(result.stderr)
    ctx.file("BUILD.bazel", """
exports_files([".revision", "wpt.tar.gz"])
filegroup(
    name = "idl",
    srcs = glob(["interfaces/*.idl"]) + [".revision"],
    visibility = ["//visibility:public"],
)
""")

wpt = repository_rule(
    implementation = _wpt_impl,
    attrs = {"pin": attr.label(mandatory = True, allow_single_file = True)},
)
