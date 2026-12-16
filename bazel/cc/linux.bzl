"""Linux native toolchains for execution on either supported CPU."""

load("@toolchains_llvm//toolchain:rules.bzl", "llvm_toolchain")
load(":llvm.bzl", "LLVM_VERSION")

# Chromium's Debian Bullseye sysroots pin the glibc ABI independently of the build machine.
# Source: chromium/src/build/linux/sysroot_scripts/sysroots.json.
_SYSROOTS = {
    "x86_64": "f851add76bdae472fb6c94b4f920bc4a132d85ac607951391297f636af7e934e",
    "aarch64": "278c36fe3a785d7f89fbe3f46956899a3bd49fe665f68dc667d6f626a951fcd6",
}

_PACKAGES = [
    "libatomic1",
    "libc6",
    "libc6-dev",
    "libcrypt-dev",
    "libcrypt1",
    "libgcc-10-dev",
    "libgcc-s1",
    "linux-libc-dev",
]

def _package_files(ctx):
    files = {}
    for package in _PACKAGES:
        manifest = ctx.read("sysroot/debian/%s/DEBIAN/md5sums" % package)
        for row in manifest.splitlines():
            path = row.split("  ", 1)[1]
            files[path] = True

    # Unused netfilter headers differ only in case. Drop both spellings so the input tree
    # is identical on case-sensitive Linux and case-insensitive macOS clients.
    counts = {}
    for path in files:
        key = path.lower()
        counts[key] = counts.get(key, 0) + 1
    return {path: True for path in files if counts[path.lower()] == 1}

def _sysroot_impl(ctx):
    digest = _SYSROOTS[ctx.attr.cpu]
    ctx.download_and_extract(
        url = "https://commondatastorage.googleapis.com/chrome-linux-sysroot/" + digest,
        sha256 = digest,
        type = "tar.xz",
        output = "sysroot",
    )
    files = _package_files(ctx)
    root = ctx.path("sysroot").realpath
    prefix = str(root) + "/"
    directories = [root]

    # dpkg omits symlinks from md5sums. Retain aliases to selected files, never links to
    # directories or outside this archive. The rest of the desktop SDK need not enter the CAS.
    for i in range(100000):
        if i == len(directories):
            break
        for entry in directories[i].readdir():
            if not entry.exists:
                ctx.delete(entry)
                continue
            resolved = str(entry.realpath)
            if entry.is_dir and resolved == str(entry):
                directories.append(entry)
            elif not resolved.startswith(prefix) or resolved[len(prefix):] not in files:
                ctx.delete(entry)
    if i != len(directories):
        fail("Unexpectedly many directories in the Linux sysroot")
    for directory in reversed(directories[1:]):
        if not directory.readdir():
            ctx.delete(directory)

    ctx.file("sysroot/BUILD.bazel", """filegroup(
    name = "sysroot",
    srcs = ["."],
    visibility = ["//visibility:public"],
)
""")

linux_sysroot = repository_rule(
    implementation = _sysroot_impl,
    attrs = {"cpu": attr.string(mandatory = True, values = _SYSROOTS.keys())},
)

def _linux_cc_impl(ctx):
    for cpu in _SYSROOTS:
        llvm_toolchain(
            name = "kitesurf_llvm_" + cpu,
            exec_arch = cpu,
            exec_os = "linux",
            llvm_version = LLVM_VERSION,
            toolchain_roots = {"": str(Label("@kitesurf_clang_%s//:bin" % cpu)).split(":")[0]},
            sysroot = {"linux-" + cpu: str(Label("@kitesurf_sysroot_%s//sysroot:sysroot" % cpu))},
        )
    return ctx.extension_metadata(reproducible = True)

linux_cc = module_extension(implementation = _linux_cc_impl)
