"""Extract only the Linux release files used by the native toolchain."""

LLVM_VERSION = "22.1.8"

_RELEASES = {
    "aarch64": ("ARM64", "805efad2bb91cb4967fa569e0881d10c0f69c04461cf671cccbae19f547acc34"),
    "x86_64": ("X64", "df0e1ecf16caf3489a272a5eea4eec9b0d82878f6477fa309504f918a0006384"),
}

# The full archive expands to 12 GB. Keep the tools referenced by toolchains_llvm's wrappers
# and filegroups, including the targets of the clang, ld.lld and llvm-strip symlinks.
_FILES = [
    "bin/clang",
    "bin/clang++",
    "bin/clang-cpp",
    "bin/clang-format",
    "bin/clang-tidy",
    "bin/clangd",
    "bin/ld.lld",
    "bin/ld64.lld",
    "bin/lld",
    "bin/llvm-ar",
    "bin/llvm-as",
    "bin/llvm-cov",
    "bin/llvm-dwp",
    "bin/llvm-nm",
    "bin/llvm-objcopy",
    "bin/llvm-objdump",
    "bin/llvm-profdata",
    "bin/llvm-strip",
    "include/c++",
    "include/*-linux-gnu/c++",
    "lib/*-linux-gnu/libc++*.a",
    "lib/*-linux-gnu/libunwind.a",
]

def _llvm_impl(ctx):
    cpu, digest = _RELEASES[ctx.attr.cpu]
    release = "LLVM-%s-Linux-%s" % (LLVM_VERSION, cpu)
    url = "https://github.com/llvm/llvm-project/releases/download/llvmorg-%s/%s.tar.xz"

    # Extraction runs on the client, not the execution platform. In particular a Mac needs
    # a Darwin tar binary even when the toolchain it unpacks will run on Linux.
    os = "darwin" if ctx.os.name == "mac os x" else "linux"
    arch = "arm64" if ctx.os.arch in ("aarch64", "arm64") else "amd64"
    tar = ctx.path(Label("@bsd_tar_toolchains_%s_%s//:tar" % (os, arch)))
    ctx.download(url = url % (LLVM_VERSION, release), sha256 = digest, output = "llvm.tar.xz")
    major = LLVM_VERSION.split(".")[0]
    files = _FILES + ["bin/clang-" + major, "lib/clang/" + major]
    result = ctx.execute(
        [tar, "-xf", "llvm.tar.xz", "--strip-components=1"] + [release + "/" + f for f in files],
        timeout = 600,
    )
    if result.return_code:
        fail("Cannot extract %s: %s" % (release, result.stderr))
    ctx.delete("llvm.tar.xz")
    template = ctx.read(Label("@toolchains_llvm//toolchain:BUILD.llvm_repo.tpl"))
    ctx.file("BUILD.bazel", template.format(LLVM_VERSION = major))
    return ctx.repo_metadata(reproducible = True)

linux_llvm = repository_rule(
    implementation = _llvm_impl,
    attrs = {"cpu": attr.string(mandatory = True, values = _RELEASES.keys())},
)
