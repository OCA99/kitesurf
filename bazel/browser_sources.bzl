"""Resolve npm artifacts from the pinned upstream lockfiles during repository
fetch, so the offline build action needs neither registry access nor an npm cache."""

def _supported(pkg):
    # The client may be a Mac targeting Linux. Fetch the union of execution platforms,
    # not the optional native binaries matching the machine that evaluated this rule.
    return all([
        any([v in pkg[key] for v in values])
        for key, values in [
            ("os", ["linux", "darwin"]),
            ("cpu", ["arm64", "x64"]),
            ("libc", ["glibc"]),
        ]
        if key in pkg
    ])

def _browser_sources_impl(ctx):
    ctx.download(
        url = "https://codeload.github.com/%s/tar.gz/%s" % (ctx.attr.project, ctx.attr.revision),
        output = "source.tar.gz",
        sha256 = ctx.attr.sha256,
    )
    prefix = ctx.attr.project.split("/")[-1] + "-" + ctx.attr.revision
    ctx.extract("source.tar.gz", output = "src", strip_prefix = prefix)
    downloads = {}
    locks = {}
    for lock in ctx.attr.locks:
        packages = json.decode(ctx.read("src/" + lock))["packages"]
        entries = {}
        for path, pkg in packages.items():
            if "node_modules/" not in path or pkg.get("link") or not _supported(pkg):
                continue
            name = pkg.get("name", path.split("node_modules/")[-1])
            version = pkg["version"]
            integrity = pkg.get("integrity") or ctx.attr.integrities.get(name + "@" + version)
            if not integrity:
                fail("missing integrity for %s@%s" % (name, version))
            url = pkg.get("resolved") or "https://registry.npmjs.org/%s/-/%s-%s.tgz" % (name, name.split("/")[-1], version)
            if not url.startswith("https://registry.npmjs.org/"):
                fail("unexpected npm source: " + url)
            if integrity not in downloads:
                file = "deps/%s.tgz" % len(downloads)
                downloads[integrity] = (file, ctx.download(url, output = file, integrity = integrity, block = False))
            entries[path] = downloads[integrity][0]
        locks[lock] = entries
    ctx.delete("src")
    for _, download in downloads.values():
        download.wait()
    ctx.file("tarballs.json", json.encode(locks))
    ctx.file("BUILD.bazel", """
exports_files(["source.tar.gz", "tarballs.json"])
filegroup(name = "tarballs", srcs = glob(["deps/*.tgz"]), visibility = ["//visibility:public"])
""")

browser_sources = repository_rule(
    implementation = _browser_sources_impl,
    attrs = {
        "project": attr.string(mandatory = True),
        "revision": attr.string(mandatory = True),
        "sha256": attr.string(mandatory = True),
        "locks": attr.string_list(default = ["package-lock.json"]),
        "integrities": attr.string_dict(),
    },
)
