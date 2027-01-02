#!/usr/bin/env python3
"""Black-box checks of the k6 command line; run against Grafana k6 and k6-rs separately.
python3 crates/k6-conformance/tests/cli_regressions.py --bin target/debug/k6-rs
No Python dependencies.

Grafana k6 must pass every case, which shows that the case describes k6. Where k6-rs is
known to differ, KNOWN_GAPS names the issue. Such a case must fail: once it passes, this
script fails until the entry is removed, so that the fix stays covered.
"""
import argparse
import http.server
import json
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

KNOWN_GAPS = {
    "no_options_run_one_iteration": 52,
    "statements_may_share_a_line": 16,
    "vu_ids_start_at_one": 53,
    "execution_identity": 16,
    "test_abort_stops_the_run": 16,
    "missing_exec_function_is_rejected": 16,
    "unknown_scenario_field_is_rejected": 62,
    "min_iteration_duration": 16,
    "execution_segment": 16,
    "rps": 16,
}


@dataclass
class Result:
    exit: int
    output: str
    seconds: float

    def count(self, marker: str) -> int:
        return self.output.count(marker)


Runner = Callable[..., Result]


def check(condition: bool, message: str) -> None:
    if not condition:
        raise AssertionError(message)


def rejected_or(result: Result, honored: bool, message: str) -> None:
    """An option that is not supported must stop the test before it generates load."""
    rejected = result.exit != 0 and result.count("ITER") == 0
    check(rejected or honored, f"accepted but ignored: {message}")


def no_options_run_one_iteration(run: Runner) -> None:
    result = run("import { sleep } from 'k6'; export default function () { console.log('ITER'); sleep(0.1); }")
    check(result.exit == 0, f"exit {result.exit}")
    check(result.count("ITER") == 1, f"{result.count('ITER')} iterations in {result.seconds:.1f}s")


def explicit_iterations_are_exact(run: Runner) -> None:
    source = """
export const options = { vus: 2, iterations: 7 };
export default function () { console.log('ITER'); }"""
    check(run(source).count("ITER") == 7, "iterations of the script")
    check(run(source, "-i", "3").count("ITER") == 3, "--iterations takes precedence")


def statements_may_share_a_line(run: Runner) -> None:
    result = run("export const options = { iterations: 1 }; export default function () { console.log('ITER'); }")
    check(result.exit == 0 and result.count("ITER") == 1, f"exit {result.exit}, ran {result.count('ITER')}")


def vu_ids_start_at_one(run: Runner) -> None:
    result = run("""
export const options = { scenarios: { a: { executor: 'per-vu-iterations', vus: 2, iterations: 2 } } };
export default function () { console.log(`ITER vu${__VU} iter${__ITER}.`); }""")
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
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=60, check=False,
            )
            return Result(done.returncode, done.stdout, time.monotonic() - start)

        for case in CASES:
            name = case.__name__
            try:
                case(run)
                error = ""
            except (AssertionError, subprocess.TimeoutExpired) as failure:
                # Some messages include the whole output. The first line is enough here.
                error = str(failure).partition("\n")[0]
            if name in gaps:
                status = "KNOWN GAP" if error else "FIXED"
                error = f"#{gaps[name]}: {error or 'passes now, so remove it from KNOWN_GAPS'}"
            else:
                status = "FAIL" if error else "PASS"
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
