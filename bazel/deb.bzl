"""Unpack the selected Debian binaries with Bazel's built-in archive readers.
Repository evaluation must also work on clients without dpkg."""

def _deb_impl(ctx):
    ctx.download_and_extract(ctx.attr.urls, sha256 = ctx.attr.sha256, type = "deb")
    ctx.extract("data.tar.xz")
    ctx.file("BUILD.bazel", "exports_files(%s)\n" % json.encode(ctx.attr.files))

deb = repository_rule(
    implementation = _deb_impl,
    attrs = {
        "urls": attr.string_list(mandatory = True, allow_empty = False),
        "sha256": attr.string(mandatory = True),
        "files": attr.string_list(mandatory = True),
    },
)
