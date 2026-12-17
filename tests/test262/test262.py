# Copyright (c) 2026 Cloudflare, Inc.
# Licensed under the Apache 2.0 license: https://opensource.org/licenses/Apache-2.0

from contextlib import ExitStack
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import tomllib
import zipfile
import zlib


def split(revision, archive, shared, *shards):
    prefix = f"test262-{revision}/"
    with ExitStack() as stack:
        support = stack.enter_context(zipfile.ZipFile(shared, "w"))
        outputs = [stack.enter_context(zipfile.ZipFile(p, "w")) for p in shards]
        with tarfile.open(archive, "r|gz") as source:
            for entry in source:
                if not entry.isfile():
                    continue
                if not entry.name.startswith(prefix):
                    raise ValueError(f"Test262 archive does not match Boa pin {revision}")
                name = entry.name[len(prefix):]
                if not name.startswith(("harness/", "test/")):
                    continue
                # Modules import sibling tests as well as fixtures. Keep directories
                # together and give every shard the harness and non-test files.
                dest = support
                if (
                    name.startswith("test/")
                    and name.endswith(".js")
                    and not name.endswith("FIXTURE.js")
                ):
                    directory = name.rpartition("/")[0].encode()
                    dest = outputs[zlib.crc32(directory) % len(outputs)]
                dest.writestr(
                    zipfile.ZipInfo(name), source.extractfile(entry).read(), zipfile.ZIP_DEFLATED
                )


def results(suite, prefix=""):
    prefix += suite["n"] + "/"
    for case in suite.get("t", []):
        yield prefix + case["n"] + ".js", case["r"]
    for child in suite.get("s", []):
        yield from results(child, prefix)


def run(config, revision, runner, shared, shard, output):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        with zipfile.ZipFile(shared) as support, zipfile.ZipFile(shard) as tests:
            support.extractall(root)
            tests.extractall(root)
            names = set(tests.namelist())

        # Boa's JSON reporter reads the revision from this ref even when
        # --test262-path points to an archive rather than a Git checkout.
        ref = root / ".git/refs/heads/main"
        ref.parent.mkdir(parents=True)
        ref.write_text(revision + "\n")
        report = root / "report"
        subprocess.run(
            [
                runner, "run", "--config", config, "--test262-path", root,
                "--disable-parallelism", "--output", report,
            ],
            env={"TZ": "UTC", "HOME": tmp},
            stdout=subprocess.DEVNULL,
            check=True,
            timeout=240,
        )
        suite = json.loads((report / "latest.json").read_text())["r"]
        cases = dict(results(suite))
        if not names or cases.keys() != names or len(cases) != suite["a"]["t"]:
            raise ValueError(f"Incomplete Test262 results for {shard}: {names ^ cases.keys()}")
        Path(output).write_text(json.dumps(cases, sort_keys=True))


if __name__ == "__main__":
    command, config, *args = sys.argv[1:]
    revision = tomllib.loads(Path(config).read_text())["commit"]
    if command == "split":
        split(revision, *args)
    elif command == "run":
        run(config, revision, *args)
    else:
        sys.exit(f"Unknown Test262 command: {command}")
