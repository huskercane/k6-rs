"""Run paired loopback probes from the repository root. Nonzero test exits are data."""

import argparse
import json
import os
import subprocess
import sys
import time
from contextlib import ExitStack, contextmanager
from pathlib import Path
from urllib.request import ProxyHandler, build_opener

ROOT = Path("profiling/baseline")
BINS = ["k6", "target/release/k6-rs"]
FIXTURE = {"sequential", "noReuse", "fixed", "fixedNoReuse", "wire", "rate",
           "tag1", "tag16", "tag64"}
SINGLE = {"zero", "scope", "counter", "percentile", "time"}
PROBES = sorted(FIXTURE | SINGLE | {"identity", "abort", "default", "density", "bench"})


@contextmanager
def server(command, ready):
    proc = subprocess.Popen(command, stdout=subprocess.PIPE, text=True)
    try:
        if not proc.stdout.readline().startswith(ready):
            raise RuntimeError(f"Fixture failed to start: {command}")
        yield
    finally:
        if proc.poll() is None:
            proc.terminate()
        proc.wait(timeout=5)


def run(name, prefix, exe, args, env):
    script = Path("profiling/bench.js") if name == "bench" else ROOT / f"{name}.js"
    cmd = [exe, "run", *args, "--summary-export", f"{prefix}.json", str(script)]
    if sys.platform == "darwin":
        cmd = ["/usr/bin/time", "-l", *cmd]
    with open(f"{prefix}.log", "w") as log:
        start = time.monotonic()
        result = subprocess.run(cmd, env=env, stdout=log, stderr=subprocess.STDOUT,
                                timeout=60, check=False)
        elapsed = time.monotonic() - start
    record = {"command": cmd, "exit": result.returncode, "wall_s": elapsed}
    if name in FIXTURE:
        local = build_opener(ProxyHandler({}))
        with local.open("http://127.0.0.1:18878/report", timeout=5) as response:
            record["server"] = json.load(response)
    Path(f"{prefix}.run.json").write_text(json.dumps(record, indent=2) + "\n")
    print(prefix, "exit", result.returncode, "hits", record.get("server", {}).get("hits"))
    if not Path(f"{prefix}.json").is_file():
        raise RuntimeError(f"Missing summary. See {prefix}.log")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("probes", nargs="+", choices=PROBES)
    parser.add_argument("--repeat", type=int, default=1)
    opts = parser.parse_args()
    if opts.repeat < 1 or len(set(opts.probes)) != len(opts.probes):
        parser.error("Use unique probe names and a positive repeat count")
    dest = Path("target/baseline") / str(time.time_ns())
    dest.mkdir(parents=True)
    env = dict(os.environ, K6_NO_USAGE_REPORT="true", K6RS_HTTP_CLIENT="hyper",
               NO_PROXY="127.0.0.1,localhost", no_proxy="127.0.0.1,localhost")
    with ExitStack() as stack:
        if FIXTURE.intersection(opts.probes):
            stack.enter_context(server(["node", str(ROOT / "fixture.cjs")], "ready"))
        if {"bench", "time"}.intersection(opts.probes):
            stack.enter_context(server(["target/release/profiling_server", "18877"],
                                       "profiling target on"))
        for name in opts.probes:
            for vus in ([1, 32, 128] if name == "bench" else [None]):
                args = ["-i", "1"] if name in SINGLE else []
                label = name
                if vus:
                    label = f"{name}-{vus}"
                    args = ["-e", "K6_TEST_URL=http://127.0.0.1:18877", "-u", str(vus),
                            "-d", "4s"]
                for trial in range(opts.repeat):
                    order = BINS[::-1] if trial % 2 else BINS
                    for exe in order:
                        prefix = dest / f"{label}-{trial}-{Path(exe).name}"
                        run(name, prefix, exe, args, env)


if __name__ == "__main__":
    main()
