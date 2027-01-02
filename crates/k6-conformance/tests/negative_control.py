#!/usr/bin/env python3
"""Prove that the conformance gate can fail. Runs 01_http_get with a k6-rs that misbehaves
and expects the harness to report it. Takes the binaries from K6_BIN and K6RS_BIN.
python3 crates/k6-conformance/tests/negative_control.py --harness target/debug/k6-conformance
"""
import argparse
import json
import os
import shlex
import subprocess
import sys
import tempfile
from pathlib import Path

# Arguments that are added to `k6-rs run`, and the findings that they must cause.
FAULTS: dict[str, tuple[list[str], set[tuple[str, str]]]] = {
    "no fault": ([], set()),
    "one request is missing": (
        ["--iterations", "9"],
        {("requests", "<k6rs> GET /get"), ("drift", "http_reqs"), ("drift", "http_req_failed")},
    ),
    # The client still counts ten requests, as k6 does.
    "no request reaches the server": (
        ["--env", "K6_TEST_URL=http://127.0.0.1:1"],
        {("requests", "<k6rs> GET /get"), ("failed-requests", "<k6rs> GET 0")},
    ),
}


def findings(harness: str, k6rs: str, flags: list[str], directory: Path) -> set[tuple[str, str]]:
    wrapper = directory / "k6-rs"
    # The flags go last, where they override those of the harness.
    wrapper.write_text(
        f'#!/bin/sh\n[ "$1" = run ] || exec {shlex.quote(k6rs)} "$@"\n'
        f'exec {shlex.quote(k6rs)} "$@" {shlex.join(flags)}\n'
    )
    wrapper.chmod(0o755)
    report = directory / "report.json"
    result = subprocess.run(
        [harness, "run", "--filter", "01_http_get", "--k6rs-bin", str(wrapper), "--report-json", str(report)],
        capture_output=True, text=True, timeout=120, check=False,
    )
    found = {(f["kind"], f["selector"]) for s in json.loads(report.read_text())["scripts"] for f in s["findings"]}
    if (result.returncode == 0) != (not found):
        raise AssertionError(f"exit {result.returncode} with findings {found}")
    return found


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--harness", required=True)
    args = parser.parse_args()
    k6rs = str(Path(os.environ.get("K6RS_BIN", "target/debug/k6-rs")).resolve())
    ok = True
    for name, (flags, expected) in FAULTS.items():
        with tempfile.TemporaryDirectory(prefix="k6-control-") as directory:
            found = findings(args.harness, k6rs, flags, Path(directory))
        # Other findings may follow from the fault, but without a fault there are none.
        passed = expected <= found if expected else not found
        ok &= passed
        print(f"{'PASS' if passed else 'FAIL'}  {name}: {len(found)} findings")
        if not passed:
            print(f"  expected {sorted(expected)}\n  found {sorted(found)}")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
