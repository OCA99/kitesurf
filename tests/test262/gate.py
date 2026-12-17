# Copyright (c) 2026 Cloudflare, Inc.
# Licensed under the Apache 2.0 license: https://opensource.org/licenses/Apache-2.0

from collections import Counter
import difflib
import json
from pathlib import Path
import sys


def check(expectations, *reports):
    cases = {}
    for report in reports:
        shard = json.loads(Path(report).read_text())
        if cases.keys() & shard.keys():
            raise ValueError(f"Duplicate Test262 results in {report}")
        cases.update(shard)

    counts = Counter(cases.values())
    print(
        f"Test262: {len(cases)} total, {counts['O']} passed, {counts['F']} failed, "
        f"{counts['I']} ignored, {counts['P']} panics"
    )
    expected = Path(expectations).read_text().splitlines(keepends=True)
    actual = [f"total {len(cases)}\n"]
    actual.extend(f"{status} {name}\n" for name, status in sorted(cases.items()) if status != "O")
    if expected != actual:
        sys.stderr.writelines(difflib.unified_diff(expected, actual, "expected", "observed", n=0))
        return 1
    if not cases or counts.keys() - {"O", "F", "I"}:
        raise ValueError("Missing results, panic or unknown Test262 status")
    return 0


if __name__ == "__main__":
    sys.exit(check(*sys.argv[1:]))
