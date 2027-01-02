#!/usr/bin/env python3
"""Prove that the conformance gate can fail. Runs 01_http_get and cli_regressions.py with a
k6-rs that misbehaves and expects them to report it. Takes the binaries from K6_BIN and K6RS_BIN.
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

# What `k6-rs run` does instead in cli_regressions.py, and the seconds it may take. None of
# these may pass, or count as a known gap. `"$K6RS" "$@"` is the original command.
CLI_FAULTS: dict[str, tuple[str, float]] = {
    "k6-rs crashes": ("kill -SEGV $$", 60),
    "k6-rs hangs": ("exec sleep 60", 0.5),
    "k6-rs rejects every script": ("exit 1", 60),
    "k6-rs exits with a wrong code": ('"$K6RS" "$@"; exit 3', 60),
    "k6-rs panics in a thread": ("\"$K6RS\" \"$@\"; code=$?; echo \"thread 'vu' panicked at x.rs\"; exit $code", 60),
}

# Passes if k6-rs exits with any error and runs nothing, which some of the faults do.
ANY_ERROR_PASSES = "unknown_flag_is_rejected"


def write_wrapper(path: Path, k6rs: str, run: str) -> None:
    """A k6-rs whose `run` command is replaced by this shell code."""
    path.write_text(f'#!/bin/sh\nK6RS={shlex.quote(k6rs)}\n[ "$1" = run ] || exec "$K6RS" "$@"\n{run}\n')
    path.chmod(0o755)


def accepted_cases(k6rs: str, fault: str, timeout: float, directory: Path) -> list[str]:
    """The cases of cli_regressions.py that pass or count as known gaps despite the fault."""
    wrapper = directory / "k6-rs"
    write_wrapper(wrapper, k6rs, fault)
    report = directory / "report.json"
    script = Path(__file__).with_name("cli_regressions.py")
    result = subprocess.run(
        [sys.executable, str(script), "--bin", str(wrapper), "--timeout", str(timeout), "--report-json", str(report)],
        capture_output=True, text=True, timeout=300, check=False,
    )
    if result.returncode != 1 or not report.exists():
        raise AssertionError(f"exit {result.returncode}\n{result.stdout}{result.stderr}")
    return [
        f"{case['case']}: {case['status']}"
        for case in json.loads(report.read_text())["cases"]
        if case["status"] in ("PASS", "KNOWN GAP") and case["case"] != ANY_ERROR_PASSES
    ]


def findings(harness: str, k6rs: str, flags: list[str], directory: Path) -> set[tuple[str, str]]:
    wrapper = directory / "k6-rs"
    # The flags go last, where they override those of the harness.
    write_wrapper(wrapper, k6rs, f'exec "$K6RS" "$@" {shlex.join(flags)}')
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
    for name, (fault, timeout) in CLI_FAULTS.items():
        with tempfile.TemporaryDirectory(prefix="k6-control-") as directory:
            accepted = accepted_cases(k6rs, fault, timeout, Path(directory))
        ok &= not accepted
        print(f"{'FAIL' if accepted else 'PASS'}  {name}: {len(accepted)} cases accepted {accepted or ''}".rstrip())
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
