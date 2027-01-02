#!/usr/bin/env python3
"""Black-box checks of the k6 command line; run against Grafana k6 and k6-rs separately.
python3 crates/k6-conformance/tests/cli_regressions.py --bin target/debug/k6-rs
No Python dependencies.

Grafana k6 must pass every case, which shows that the case describes k6. Where k6-rs is
known to differ, KNOWN_GAPS names the issue and what k6-rs does instead. Such a case must
fail in exactly that way: any other failure is a new regression, and a crash or a timeout
is never a known gap. Once the case passes, this script fails until the entry is removed,
so that the fix stays covered.
"""
from __future__ import annotations

import argparse
import http.server
import json
import re
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path


@dataclass
class Result:
    exit: int
    output: str
    seconds: float

    def count(self, marker: str) -> int:
        return self.output.count(marker)


Runner = Callable[..., Result]


class Crash(Exception):
    """The binary died instead of reporting a result."""


@dataclass
class Gap:
    """How the only run of a case differs from k6 until the issue is fixed."""

    issue: int
    exit: int
    iterations: range
    symptom: str = ""  # a regular expression that the output must match

    def explains(self, result: Result) -> bool:
        return (
            result.exit == self.exit
            and result.count("ITER") in self.iterations
            and re.search(self.symptom, result.output) is not None
        )


def exactly(count: int) -> range:
    return range(count, count + 1)


KNOWN_GAPS = {
    # Runs for 10 seconds.
    "no_options_run_one_iteration": Gap(52, 0, range(2, 1000), r"iterations in 1\d\.\d+s"),
    "statements_may_share_a_line": Gap(16, 1, exactly(0), "unsupported keyword: export"),
    "vu_ids_start_at_one": Gap(53, 0, exactly(4), r"vu0 iter0\."),
    # Reading the properties throws.
    "execution_identity": Gap(16, 0, exactly(0), "errored: 6 iterations"),
    # Ends the iteration, but not the run.
    "test_abort_stops_the_run": Gap(16, 0, exactly(3), "errored: 3 iterations"),
    # Runs the default function instead.
    "missing_exec_function_is_rejected": Gap(16, 0, exactly(1)),
    "unknown_scenario_field_is_rejected": Gap(62, 0, exactly(1)),
    # Accepted without an effect.
    "min_iteration_duration": Gap(16, 0, exactly(3)),
    "execution_segment": Gap(16, 0, exactly(4)),
    "rps": Gap(16, 0, exactly(6)),
}


def check(condition: bool, message: str) -> None:
    if not condition:
        raise AssertionError(message)


def rejected_or(result: Result, honored: bool, message: str) -> None:
    """An option that is not supported must stop the test before it generates load."""
    rejected = result.exit != 0 and result.count("ITER") == 0
    check(rejected or result.exit == 0, f"exit {result.exit} after {result.count('ITER')} iterations")
    check(rejected or honored, f"accepted but ignored: {message}")


def no_options_run_one_iteration(run: Runner) -> None:
    result = run("import { sleep } from 'k6'; export default function () { console.log('ITER'); sleep(0.1); }")
    check(result.exit == 0, f"exit {result.exit}")
    check(result.count("ITER") == 1, f"{result.count('ITER')} iterations in {result.seconds:.1f}s")


def explicit_iterations_are_exact(run: Runner) -> None:
    source = """
export const options = { vus: 2, iterations: 7 };
export default function () { console.log('ITER'); }"""
    for flags, expected in (((), 7), (("-i", "3"), 3)):  # the flag takes precedence
        result = run(source, *flags)
        ran = result.count("ITER")
        check(result.exit == 0 and ran == expected, f"{flags}: exit {result.exit}, ran {ran} of {expected}")


def statements_may_share_a_line(run: Runner) -> None:
    result = run("export const options = { iterations: 1 }; export default function () { console.log('ITER'); }")
    check(result.exit == 0 and result.count("ITER") == 1, f"exit {result.exit}, ran {result.count('ITER')}")


def vu_ids_start_at_one(run: Runner) -> None:
    result = run("""
export const options = { scenarios: { a: { executor: 'per-vu-iterations', vus: 2, iterations: 2 } } };
export default function () { console.log(`ITER vu${__VU} iter${__ITER}.`); }""")
    check(result.exit == 0, f"exit {result.exit}")
    for vu in (1, 2):
        for iteration in (0, 1):
            check(result.count(f"vu{vu} iter{iteration}.") == 1, f"vu {vu} iteration {iteration}: {result.output}")


def execution_identity(run: Runner) -> None:
    result = run("""
import exec from 'k6/execution';
import { sleep } from 'k6';
export const options = { scenarios: { ident: { executor: 'shared-iterations', vus: 2, iterations: 6 } } };
export default function () {
  const { scenario, vu, instance } = exec;
  console.log(`ITER ${scenario.name} ${scenario.executor} active${instance.vusActive}`);
  console.log(`iteration${scenario.iterationInTest}. same:${vu.idInTest === __VU}`);
  sleep(0.1);
}""")
    check(result.exit == 0, f"exit {result.exit}")
    check(result.count("ITER ident shared-iterations active2") == 6, f"scenario metadata: {result.output}")
    check(result.count("same:true") == 6, "VU id")
    for iteration in range(6):
        check(result.count(f"iteration{iteration}.") == 1, f"iteration {iteration} is not unique")


def test_abort_stops_the_run(run: Runner) -> None:
    result = run("""
import exec from 'k6/execution';
export const options = { vus: 1, iterations: 3 };
export default function () { console.log('ITER'); exec.test.abort('enough'); console.log('AFTER'); }
export function teardown() { console.log('TEARDOWN'); }""")
    check(result.exit == 108, f"exit {result.exit}")
    check(result.count("ITER") == 1 and result.count("AFTER") == 0, "the run continued")
    check(result.count("TEARDOWN") == 1, "teardown after the abort")


def unknown_executor_is_rejected(run: Runner) -> None:
    for name in ("nope", "externally-controlled"):
        result = run(f"""
export const options = {{ scenarios: {{ a: {{ executor: '{name}', vus: 1, maxVUs: 1, duration: '1s' }} }} }};
export default function () {{ console.log('ITER'); }}""")
        check(result.exit == 104 and result.count("ITER") == 0, f"{name}: exit {result.exit}")


def unknown_flag_is_rejected(run: Runner) -> None:
    result = run("export default function () { console.log('ITER'); }", "--no-such-flag")
    check(result.exit != 0 and result.count("ITER") == 0, f"exit {result.exit}")


def missing_exec_function_is_rejected(run: Runner) -> None:
    result = run("""
export const options = { scenarios: { a: { executor: 'per-vu-iterations', exec: 'missing' } } };
export default function () { console.log('ITER'); }""")
    check(result.exit == 104 and result.count("ITER") == 0, f"exit {result.exit}, ran {result.count('ITER')}")


def unknown_scenario_field_is_rejected(run: Runner) -> None:
    result = run("""
export const options = { scenarios: { a: { executor: 'shared-iterations', iteration: 5 } } };
export default function () { console.log('ITER'); }""")
    check(result.exit == 104 and result.count("ITER") == 0, f"exit {result.exit}, ran {result.count('ITER')}")


def min_iteration_duration(run: Runner) -> None:
    result = run("""
export const options = { vus: 1, iterations: 3, minIterationDuration: '400ms' };
export default function () { console.log('ITER'); }""")
    rejected_or(result, result.seconds >= 0.8, f"3 iterations took {result.seconds:.2f}s")


def execution_segment(run: Runner) -> None:
    result = run("""
export const options = { vus: 2, iterations: 4, executionSegment: '0:1/2', executionSegmentSequence: '0,1/2,1' };
export default function () { console.log('ITER'); }""")
    rejected_or(result, result.count("ITER") == 2, f"half of 4 iterations is not {result.count('ITER')}")


def rps(run: Runner) -> None:
    result = run("""
import http from 'k6/http';
export const options = { vus: 1, iterations: 6, rps: 5 };
export default function () { console.log('ITER'); http.get(__ENV.K6_TEST_URL); }""")
    rejected_or(result, result.seconds >= 0.8, f"6 requests at 5/s took {result.seconds:.2f}s")


CASES = [
    no_options_run_one_iteration,
    explicit_iterations_are_exact,
    statements_may_share_a_line,
    vu_ids_start_at_one,
    execution_identity,
    test_abort_stops_the_run,
    unknown_executor_is_rejected,
    unknown_flag_is_rejected,
    missing_exec_function_is_rejected,
    unknown_scenario_field_is_rejected,
    min_iteration_duration,
    execution_segment,
    rps,
]


def evaluate(case: Callable[[Runner], None], run: Runner, gap: Gap | None) -> tuple[str, str]:
    """The status of a case and the reason."""
    results: list[Result] = []

    def recorded(source: str, *flags: str) -> Result:
        results.append(run(source, *flags))
        return results[-1]

    try:
        case(recorded)
    except Crash as failure:
        return "FAIL", str(failure)
    except subprocess.TimeoutExpired as failure:
        return "FAIL", f"timed out after {failure.timeout:g}s"
    except AssertionError as failure:
        # Some messages include the whole output. The first line is enough here.
        error = str(failure).partition("\n")[0]
        if gap is None:
            return "FAIL", error
        if len(results) == 1 and gap.explains(results[0]):
            return "KNOWN GAP", f"#{gap.issue}: {error}"
        ran = ", ".join(f"exit {r.exit} after {r.count('ITER')} iterations" for r in results)
        return "FAIL", f"not the known gap #{gap.issue}: {error} ({ran})"
    if gap is not None:
        return "FIXED", f"#{gap.issue}: passes now, so remove it from KNOWN_GAPS"
    return "PASS", ""


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self) -> None:
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, format: str, *args: object) -> None:
        pass


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--bin", required=True)
    parser.add_argument("--report-json", type=Path, help="write the results to this file")
    parser.add_argument("--timeout", type=float, default=60, help="seconds for each run of the binary")
    args = parser.parse_args()
    version = subprocess.run([args.bin, "--version"], capture_output=True, text=True, check=True).stdout.strip()
    gaps = KNOWN_GAPS if version.startswith("k6-rs") else {}

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{server.server_port}/"

    results: list[dict[str, str]] = []
    with tempfile.TemporaryDirectory(prefix="k6-cli-") as directory:
        script = Path(directory) / "script.js"

        def run(source: str, *flags: str) -> Result:
            script.write_text(source)
            start = time.monotonic()
            done = subprocess.run(
                [args.bin, "run", "--env", f"K6_TEST_URL={url}", *flags, str(script)],
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=args.timeout, check=False,
            )
            # A panic can also end just one thread, and leave the exit code alone.
            if done.returncode < 0 or "panicked at" in done.stdout:
                raise Crash(f"crashed with exit {done.returncode}")
            return Result(done.returncode, done.stdout, time.monotonic() - start)

        for case in CASES:
            name = case.__name__
            status, error = evaluate(case, run, gaps.get(name))
            results.append({"case": name, "status": status, "detail": error})
            print(f"{status:9}  {name}  {error}".rstrip())
    server.shutdown()

    ok = all(r["status"] in ("PASS", "KNOWN GAP") for r in results)
    if args.report_json:
        report = {"binary": version, "ok": ok, "cases": results}
        args.report_json.write_text(json.dumps(report, indent=2) + "\n")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
