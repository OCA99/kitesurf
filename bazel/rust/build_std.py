# Copyright (c) 2026 Cloudflare, Inc.
# Licensed under the Apache 2.0 license: https://opensource.org/licenses/Apache-2.0

import fcntl
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys


def build(settings, work):
    rustc = Path(settings["rustc"]).absolute()
    cargo = Path(settings["cargo"]).absolute()
    version = subprocess.check_output([rustc, "-vV"], text=True)
    info = dict(line.split(": ", 1) for line in version.splitlines() if ": " in line)
    host = info["host"]

    # Cargo may update the library lockfile. Both trees need stable paths because rustc
    # can otherwise include the sandbox's canonical source path in crate metadata.
    shutil.copytree(settings["library"], work / "library")
    (work / "src").mkdir()
    (work / "src/lib.rs").touch()
    (work / "Cargo.toml").write_text(settings["profile"])
    home = work / ".cargo-home"
    home.mkdir()
    vendor = work / "vendor"
    shutil.copytree(settings["vendor"], vendor)
    (home / "config.toml").write_text(
        '[source.crates-io]\nreplace-with = "vendored"\n'
        '[source.vendored]\ndirectory = "vendor"\n'
        "[target.wasm32-unknown-unknown]\n"
        f"rustflags = {json.dumps(settings['rustflags'])}\n"
    )

    # Cargo hashes configured rustflags. Apply path remapping after that hash so changing
    # the action directory cannot change every standard library crate's identity.
    wrapper = work / "rustc-wrapper"
    wrapper.write_text(
        '#!/bin/sh\nexec "$@" --remap-path-prefix="$HOME=/rustc/$COMMIT" '
        '--remap-path-prefix="$VENDOR=/rust/deps" --remap-path-scope=all\n'
    )
    wrapper.chmod(0o755)
    # Bazel's link flags can refer to execroot-relative files, but Cargo runs rustc in
    # the source directory. Keep the Apple SDK environment and the toolchain's own flags.
    linker = work / "linker"
    command = shlex.join([settings["linker"], *settings["link_flags"]])
    linker.write_text(f'#!/bin/sh\ncd "$EXECROOT" || exit 1\nexec {command} "$@"\n')
    linker.chmod(0o755)
    env = {
        **os.environ,
        "EXECROOT": Path.cwd(),
        "HOME": work,
        "PATH": os.devnull if settings["sysroot"] else os.defpath,
        "CARGO_HOME": home,
        "CARGO_TARGET_DIR": work / "target",
        "RUSTC": rustc,
        "RUSTC_WRAPPER": wrapper,
        "__CARGO_TESTS_ONLY_SRC_ROOT": work / "library",
        "COMMIT": info["commit-hash"],
        "VENDOR": vendor,
        "HOST_CC": Path(settings["cc"]).absolute(),
        "HOST_AR": Path(settings["ar"]).absolute(),
    }
    if settings["sysroot"]:
        env["HOST_CFLAGS"] = "--sysroot=" + str(Path(settings["sysroot"]).absolute())
    env["CARGO_TARGET_" + host.upper().replace("-", "_") + "_LINKER"] = linker

    target = "wasm32-unknown-unknown"
    subprocess.run(
        [
            cargo,
            "build",
            "--quiet",
            "--release",
            "--offline",
            "--target",
            target,
            "-Zbuild-std=" + ",".join(settings["build_std"]),
        ],
        cwd=work,
        env=env,
        check=True,
    )
    deps = work / "target" / target / "release/deps"
    crates = sorted(
        p.name[3:].split("-")[0]
        for p in deps.glob("lib*.rlib")
        if not p.name.startswith("libstd_stub")
    )
    if crates != sorted(settings["crates"]):
        raise RuntimeError(
            f"build-std produced {crates}, expected {settings['crates']}"
        )
    for crate in crates:
        (source,) = deps.glob(f"lib{crate}-*.rlib")
        shutil.copyfile(source, Path(settings["out"]) / f"lib{crate}.rlib")


def main():
    # Cargo hashes the absolute standard library source path before rustc can remap it.
    # Local actions can share /tmp, so serialize only builds using the same scratch directory.
    root = Path("/tmp/kitesurf-build-std")
    root.mkdir(mode=0o700, exist_ok=True)
    fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        info = os.fstat(fd)
        if info.st_uid != os.getuid() or info.st_mode & 0o077:
            raise PermissionError(f"Expected a private scratch directory at {root}")
        fcntl.flock(fd, fcntl.LOCK_EX)
        work = root / "work"
        if work.exists():
            shutil.rmtree(work)
        work.mkdir()
        try:
            build(json.loads(sys.argv[1]), work)
        finally:
            shutil.rmtree(work)
    finally:
        os.close(fd)


if __name__ == "__main__":
    main()
