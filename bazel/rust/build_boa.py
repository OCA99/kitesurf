# Copyright (c) 2026 Cloudflare, Inc.
# Licensed under the Apache 2.0 license: https://opensource.org/licenses/Apache-2.0

import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib


def build(settings, work):
    source = Path(settings["source"]).absolute()
    vendor = work / "vendor"
    lock = tomllib.loads((source / "Cargo.lock").read_text())
    for package in lock["package"]:
        if "source" not in package:
            continue
        key = package["name"] + "-" + package["version"]
        with tarfile.open(source.parent / "crates" / (key + ".crate")) as archive:
            archive.extractall(vendor, filter="data")
        (vendor / key / ".cargo-checksum.json").write_text(
            json.dumps({"files": {}, "package": package["checksum"]})
        )
    (work / "config.toml").write_text(
        '[source.crates-io]\nreplace-with = "vendored"\n'
        f'[source.vendored]\ndirectory = {json.dumps(str(vendor))}\n'
    )

    # Bazel supplies execroot-relative sysroot and linker flags. Cargo changes
    # directories before invoking the linker, including for build scripts.
    linker = work / "linker"
    command = shlex.join([settings["linker"], *settings["link_flags"]])
    linker.write_text(f'#!/bin/sh\ncd "$EXECROOT" || exit 1\nexec {command} "$@"\n')
    linker.chmod(0o755)
    target = work / "target"
    subprocess.run(
        [
            Path(settings["cargo"]).absolute(),
            "build",
            "--quiet",
            "--frozen",
            "--release",
            "--jobs=4",
            "--manifest-path",
            "tests/tester/Cargo.toml",
            "--features",
            "boa_engine/js,serde_json/float_roundtrip",
            "--bin",
            "boa_tester",
        ],
        cwd=source,
        env={
            **os.environ,
            "HOME": work,
            "EXECROOT": Path.cwd(),
            "CARGO_HOME": work,
            "CARGO_TARGET_DIR": target,
            "CARGO_PROFILE_RELEASE_LTO": "off",
            "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "16",
            "CARGO_PROFILE_RELEASE_OPT_LEVEL": "2",
            "CARGO_PROFILE_RELEASE_STRIP": "debuginfo",
            "RUSTC": Path(settings["rustc"]).absolute(),
            "CARGO_ENCODED_RUSTFLAGS": f"-Clinker={linker}\x1f--remap-path-prefix={work}=/build",
        },
        check=True,
    )
    shutil.copy(target / "release/boa_tester", settings["out"])


with tempfile.TemporaryDirectory() as temp:
    build(json.loads(sys.argv[1]), Path(temp).absolute())
