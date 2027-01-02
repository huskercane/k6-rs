# k6-rs – Rust load testing for k6 JavaScript scripts

k6-rs is an independent load testing tool written in Rust. It runs a subset of [Grafana k6](https://github.com/grafana/k6) JavaScript scripts with QuickJS. It targets long-running soak tests by limiting virtual users (VUs), concurrent HTTP requests and buffered response data.

**Early access.** [Compatibility is partial](#compatibility-status). Check your script and threshold results against Grafana k6 before using k6-rs to gate a deployment. This README tracks the source tree. The [v0.5.0 binaries](https://github.com/huskercane/k6-rs/releases/tag/v0.5.0) predate the [HTTP pooling changes](https://github.com/huskercane/k6-rs/pull/27).

[Documentation](https://huskercane.github.io/k6-rs/) · [Installation](#installation) · [Benchmarks](#what-we-measured) · [CLI reference](#cli-reference) · [Discussions](https://github.com/huskercane/k6-rs/discussions)

## Quick Start

Install with [Homebrew](https://github.com/huskercane/homebrew-tap) or [download a binary](#pre-built-binaries) for Linux, macOS or Windows.

```bash
brew install huskercane/tap/k6-rs
```

Save this [offline example](examples/quickstart.js) as `quickstart.js` in an empty directory. Two VUs share six iterations, each checking a cart total without contacting a server. Use a trusted directory because k6-rs can [run commands from local `.env` files](#secret-provider-integration-cmd-prefix).

```js
import { check, sleep } from 'k6';

export const options = { vus: 2, iterations: 6 };

export default function () {
  const cart = JSON.parse('{"items":[12,8],"total":20}');
  check(cart, {
    'cart total matches': (c) => c.items[0] + c.items[1] === c.total,
  });
  sleep(0.1);
}
```

```bash
k6-rs run quickstart.js
```

Expect **6 completed iterations and 6 passing checks**. To compare with Grafana k6, run `k6 run --no-usage-report quickstart.js`. For an existing script, start with a small workload against a service you have permission to test.

## k6-rs vs Grafana k6

| When you try an existing k6 script | What to check in k6-rs |
| --- | --- |
| Workload | Set `iterations` or `duration` explicitly. With neither set, k6-rs can run for ten seconds where k6 runs one iteration. |
| Script inputs | Pass variables with `-e NAME=value`. k6-rs uses QuickJS and supports a [subset of k6 modules](#modules). |
| Results | Compare checks, request counts and exit codes. Percentiles of more than a few distinct values are [approximate](#percentiles), so a threshold right at the limit can differ. |
| Long runs | Track generator memory alongside delivered requests. Memory use depends on the workload and can [grow with distinct tag values](https://github.com/huskercane/k6-rs/issues/22). |

[Read the comparison](https://huskercane.github.io/k6-rs/comparison/) · [Plan a soak test](https://huskercane.github.io/k6-rs/soak-testing/) · [Read the project blog](https://huskercane.github.io/k6-rs/blog/)

## Share feedback

- [Tell us how your first run went](https://github.com/huskercane/k6-rs/issues/new?template=feedback.yml), including what worked.
- [Report a difference from k6](https://github.com/huskercane/k6-rs/issues/new?template=compatibility.yml) with a small script, versions and the results you expected.
- [Request a feature](https://github.com/huskercane/k6-rs/issues/new?template=feature.yml) or [ask a question in Discussions](https://github.com/huskercane/k6-rs/discussions).

Remove private endpoints, credentials and sensitive data from scripts and output before posting.

## Installation

### Pre-built Binaries

Download the archive for your platform from [Releases](https://github.com/huskercane/k6-rs/releases/latest). Extract `k6-rs` or `k6-rs.exe` to a folder on your `PATH`.

| Platform | Asset |
|----------|-------|
| Linux x86_64 | `k6-rs-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux ARM64 | `k6-rs-<version>-aarch64-unknown-linux-gnu.tar.gz` |
| macOS x86_64 | `k6-rs-<version>-x86_64-apple-darwin.tar.gz` |
| macOS ARM64 (Apple Silicon) | `k6-rs-<version>-aarch64-apple-darwin.tar.gz` |
| Windows x86_64 | `k6-rs-<version>-x86_64-pc-windows-msvc.zip` |

For example, on Linux x86_64, download v0.5.0 and run the binary from the current directory.

```bash
VERSION=v0.5.0
ARCHIVE="k6-rs-${VERSION}-x86_64-unknown-linux-gnu.tar.gz"
curl -fLO "https://github.com/huskercane/k6-rs/releases/download/${VERSION}/${ARCHIVE}"
tar xzf "$ARCHIVE"
./k6-rs --help
```

### Install with Cargo

To install the CLI from the default branch, use [Rust](https://rustup.rs/) and a C compiler.

```bash
cargo install --locked --git https://github.com/huskercane/k6-rs --bin k6-rs k6-rs
```

### Build from Source

With rustup, the checkout selects Rust 1.99.1 from `rust-toolchain.toml`. The `--locked` flag uses the dependency versions in `Cargo.lock`.

```bash
git clone https://github.com/huskercane/k6-rs.git
cd k6-rs
cargo build --release --locked
./target/release/k6-rs run examples/quickstart.js
```

### Docker

From the repository root, build the image locally and mount the examples read-only.

```bash
docker build -t k6-rs .
docker run --rm --network none -v "$PWD/examples:/scripts:ro" k6-rs run /scripts/quickstart.js
```

## What we measured

We want engineers to know **how much traffic actually reached their service, what the load generator cost, and whether to trust the verdict**. Our first [public baseline](docs/benchmarks/2027-01-01/README.md) compares k6-rs with Grafana k6 v2.4.0 and includes the scripts, results and next steps.

On macOS arm64, at 128 virtual users (VUs) making tiny loopback GETs, median peak memory was **72 MiB for k6-rs and 204 MiB for k6**. Across three four-second runs, k6-rs also recorded **63 failed requests** while k6 recorded zero. In a separate 512-VU sleep test the memory advantage reversed. These short tests leave sustained performance and the [eight-hour soak](https://github.com/huskercane/k6-rs/issues/9) open.

Since that baseline, Hyper has moved to per-VU connection pools. The [issue #20 regression tests](TEST_PARITY.md#hyper-connection-reuse) passed 100 staggered scenario runs and 100,000 loopback GETs without missing or duplicate arrivals.

[Reproduce the comparison](docs/benchmarks/2027-01-01/README.md#reproduce) · [Browse the probes](profiling/baseline/) · [Track compatibility](https://github.com/huskercane/k6-rs/issues/16)

## Why k6-rs?

[k6](https://github.com/grafana/k6) provides the scripting model that k6-rs aims to support. Long soak tests need explicit resource limits, especially when the target slows down and requests remain in flight longer.

Three limits help control resource use.

1. **VU pool.** Each VU owns an isolated QuickJS runtime and a coroutine. Many VUs share Tokio loop threads. Arrival-rate executors drop iterations when no VU is available, tracking them as `dropped_iterations`. Each QuickJS heap can grow to 64 MiB without reserving that amount at startup.

2. **Response buffers.** The default HTTP client retains at most 10 MiB per response, or discards body data when `discardResponseBodies` is enabled. It drains the response to completion before returning the connection to the pool.

3. **In-flight requests.** A Tokio semaphore limits concurrent HTTP requests to twice each scenario's VU pool size.

These limits do not guarantee a fixed process memory footprint or prevent every out-of-memory condition. Script data, response buffers, queued output samples, and the configured number of VUs all affect memory use. Metrics use memory per metric and per threshold, not per tag value.

## Implementation Highlights

- **JavaScript:** QuickJS via rquickjs, with an isolated runtime per VU.
- **Execution:** coroutines multiplexed across Tokio loop threads.
- **HTTP:** Hyper + rustls by default. Set `K6RS_HTTP_CLIENT=reqwest` to use the fallback client.
- **Script analysis:** static lint warns about potentially unbounded globals (`Set`, `Map`, growing arrays).
- **DuckDB analysis:** `--out duckdb=file.duckdb` writes CSV and a SQL loader for offline analysis.

## Compatibility Status

k6 compatibility is partial. Implementing an API name or accepting a configuration field does not establish full upstream behavioral parity. The [conformance harness](crates/k6-conformance) compares selected workloads against upstream k6; [TEST_PARITY.md](TEST_PARITY.md) tracks coverage and gaps.

- **Executors:** six executors are supported (listed below). The compatibility reference pinned in CI is k6 **v2.0.0**, which removed `externally-controlled`. Like that release, `k6-rs run` rejects this executor during configuration validation, before `setup()`, with exit code 104.
- **Execution control:** the opt-in REST server implements the `/v1/status`, metrics, groups, setup, and teardown endpoints retained by k6 v2.0.0, including initial `--paused` execution and REST stop. Live VU updates and pauses after execution starts are rejected, matching v2.0.0. See [REST control API](#rest-control-api-k6-v200) for usage and limitations.
- **Console logging:** `console.log()`, `console.warn()`, and `console.error()` work in VU initialization, iteration functions (including named scenarios), and lifecycle hooks. Logs go to stdout; warnings and errors go to stderr. `--console-output` redirects all three levels from these contexts to one file. Formatting currently converts arguments with JavaScript `String()` and joins them with spaces; full upstream console formatting and additional console methods are not implemented.
- **Console resource limits:** the CLI shares one writer thread and a queue of 1,024 messages. VUs never wait for file or terminal I/O. Messages are limited to 16 KiB of UTF-8 text; overflow drops new messages. A warning at shutdown reports dropped/truncated messages and write failures. Shutdown allows up to two seconds to drain pending console output, then reports a timeout if the destination is still blocked.
- **Shared data:** `SharedArray`, `SharedQueue`, and `SharedCounter` have Rust implementations in `k6-core`, but are not exposed to scripts through JavaScript bindings.
- **Memory monitoring:** heap-growth analysis code exists, but is not wired into the current CLI execution path.

Additional unsupported CLI options are listed under [Not Yet Supported](#not-yet-supported).

### Percentiles

Grafana k6 keeps every sample. k6-rs counts samples in buckets, so memory does not grow with the length of a run. Percentiles then interpolate as in k6, but on samples rounded toward zero by less than 0.1%. Zero, whole numbers up to 2,048, `min`, `max`, `avg` and `count` are not rounded. Samples may be negative, below a microsecond or arbitrarily large.

Rounding never moves a positive sample past a whole-number limit up to 2,048, only onto it: 200.1 may count as 200. Thresholds like `p(95)<200` and `p(95)>=200` are therefore more exact than `p(95)<=200`. They can differ from k6 only if the percentile falls between two samples on either side of 200.

### REST control API (k6 v2.0.0)

The server implements these endpoints retained in the [pinned upstream release](https://github.com/grafana/k6/blob/v2.0.0/api/v1/routes.go):

| Endpoint | Upstream capability |
|----------|---------------------|
| `GET /v1/status` | Execution state, active/initialized VUs, pause state, threshold failure status |
| `PATCH /v1/status` | Stop execution; resume execution initially started with `--paused` |
| `GET /v1/metrics`, `GET /v1/metrics/{id}` | Current metric aggregates |
| `GET /v1/groups`, `GET /v1/groups/{id}` | Groups and check results |
| `GET /v1/setup` | Read setup data |
| `PUT /v1/setup` | Replace or clear setup data |
| `POST /v1/setup` | Invoke `setup()` and return its data |
| `POST /v1/teardown` | Invoke `teardown()` |

Like upstream v2.0.0, the server is disabled by default. Enable it on loopback with `--address 127.0.0.1:6565` (or `K6_ADDRESS`); an empty address disables it. `--paused` / `-p` (or `K6_PAUSED=true`) waits before automatic setup and execution. Status responses use the upstream JSON API envelope. Missing metric/group IDs return 404; unsupported methods return 405.

For example, save the ramp script below as `ramp.js`, then run:

```bash
cargo run --release -p k6-rs -- run --address 127.0.0.1:6565 --paused ramp.js
```

In another terminal:

```bash
# Inspect the initially paused test, including its reserved VU capacity.
curl -s http://127.0.0.1:6565/v1/status
# Start setup and execution.
curl -s -X PATCH http://127.0.0.1:6565/v1/status \
  -H 'Content-Type: application/json' \
  -d '{"data":{"type":"status","id":"default","attributes":{"paused":false}}}'
# Inspect observed metrics and groups while the test is running.
curl -s http://127.0.0.1:6565/v1/metrics
curl -s http://127.0.0.1:6565/v1/groups
# Abort the test, interrupting in-flight iterations; teardown still runs.
curl -s -X PATCH http://127.0.0.1:6565/v1/status \
  -H 'Content-Type: application/json' \
  -d '{"data":{"type":"status","id":"default","attributes":{"stopped":true}}}'
```

REST stop returns HTTP 200 and the CLI exits with code 103. Stopping before the initial resume skips setup and teardown. Once execution has started, stopping during setup still runs teardown. Normal completion and the first Ctrl+C shut down as they do without the API.

Live VU scaling and pausing/resuming an already-running standard executor return HTTP 500, as in upstream v2.0.0. A combined resume/scaling request resumes first and then returns the scaling error. `PUT /v1/setup` accepts raw JSON; an empty body clears setup data, while `null` stores explicit JSON null. Lifecycle mutations are serialized; `setupTimeout` and `teardownTimeout` default to 60 seconds. The server closes at the end of the run.

Compatibility limitations: VUs are initialized lazily by this runtime, so `vus-max` reports reserved pool capacity; independent scenarios run concurrently, with `startTime` measured from a shared clock after setup. The execution window includes delayed-start gaps and counts overlapping time once. `vus` aggregates the reserved pools of running scenarios (including ramping/arrival-rate pools), while `vus_max` reports total configured capacity; these are not exact live-VU allocation measurements. Percentiles are [approximate](#percentiles). JavaScript exception messages and some malformed-JSON diagnostic text differ from Go. Go runtime diagnostics (`/debug/pprof`, `/debug/vars`, and the process `/metrics` endpoint) are not provided. Lifecycle cancellation interrupts JavaScript and every blocking k6 API, including WebSocket and gRPC.


REST validation uses `python3 crates/k6-conformance/tests/rest_api.py --bin <binary>` against both the pinned upstream binary and k6-rs. It covers wire formats, initial resume, lifecycle hooks/timeouts, threshold taint, concurrent commands, ramp-to-zero/reactivation status, and interruption of sleeping and CPU-bound iterations.

For a repeatable Linux performance comparison, start `target/release/profiling_server`, then run `python3 profiling/rest_bench.py --baseline /path/to/saved-baseline --output /tmp/rest-perf`. This interleaves the baseline, REST-disabled, and REST-enabled binaries; the last variant polls status at 10 Hz. It records request rate, p95 latency, CPU time, and peak RSS, and rejects runs with failed HTTP requests.

Measured on the development host with Rust 1.99.1, five 3-second release runs per variant at 1 VU (medians; all HTTP requests successful):

| Variant | Requests/s | HTTP p95 (ms) | CPU seconds/run | Peak RSS (MiB) |
|---------|------------|---------------|-----------------|----------------|
| Before runtime changes | 14,615 | 0.058 | 2.36 | 18.62 |
| REST disabled | 14,888 | 0.054 | 2.36 | 19.72 |
| REST enabled, status polled at 10 Hz | 14,767 | 0.054 | 2.39 | 19.95 |

Three-run 10/100-VU comparisons showed similar throughput and CPU use, but both baseline and candidate had a small failed-request rate. A separate 100-VU probe reproduced 52 `send_request failed` responses in each binary, throughout execution. Those runs are not an all-success performance guarantee; the HTTP-path issue remains unresolved. REST adds approximately 1–1.3 MiB of fixed resident memory in the clean comparison.

## Features

### Executors
Six k6 executor types are supported: `constant-vus`, `constant-arrival-rate`, `ramping-vus`, `ramping-arrival-rate`, `per-vu-iterations`, and `shared-iterations`. The `externally-controlled` executor is not supported.

For a scheduled load profile starting at 10 VUs, rising to 100, and returning to 10, save this as `ramp.js`:

```javascript
import { sleep } from 'k6';

export const options = {
  scenarios: {
    load: {
      executor: 'ramping-vus',
      startVUs: 10,
      stages: [
        { duration: '5s', target: 10 },
        { duration: '10s', target: 100 },
        { duration: '10s', target: 10 },
      ],
    },
  },
};

export default function () {
  // Replace with the requests or other work you want to test.
  sleep(0.1);
}
```

Run it with `cargo run --release -p k6-rs -- run ramp.js`. The stages control VUs automatically during a single run; this example does not provide external runtime control. There is no v2.0.0-compatible REST scaling example because that capability was removed upstream.

### Protocols
- **HTTP** -- any valid method except CONNECT, `batch()`, `asyncRequest()`, `expectedStatuses()`, CookieJar, cookies param, timeout, `.json()` with dotpath
- **WebSocket** (`k6/ws`) -- `connect()`, Socket with `send`/`close`/`ping`/`on`, interval/timeout timers
- **gRPC** (`k6/net/grpc`) -- `Client` with `connect`/`invoke`/`close`, status codes

HTTP metrics count each redirect hop as its own request, with its own method, status, URL, bytes and timings. `http_req_duration` is sending + waiting + receiving, without connection setup. Invalid methods fail without sending anything. The fallback reqwest client cannot time connection setup separately and reports it as waiting.

### Modules
Module implementations include `k6/http`, `k6/ws`, `k6/net/grpc`, `k6/metrics`, `k6/crypto`, `k6/encoding`, `k6/execution`, `k6/html`, `k6/webcrypto`, `k6/experimental/csv`, `k6/experimental/fs`, `k6/experimental/streams`, and `k6/secrets`. Coverage varies by module; this list is not a claim of complete API parity.

### Output Plugins
Use `--out json=file.json` for a stream of samples. Check the diagnostics sidecar for dropped samples. CSV output records snapshots at scenario completion. The DuckDB option writes a CSV and a SQL loader.

Use `--out influxdb=http://user:password@host:8086/database` to send each sample to an InfluxDB 1.x `/write` endpoint during the test. The database must exist. Batches go out every second, or sooner when they fill up. Connection errors, timeouts and HTTP 408, 429 and 5xx are retried three times. After the test, k6-rs spends up to 30 seconds delivering what is left. Up to 1,048,576 samples can wait in memory; change this with `--out-buffer-size`.

If an output loses data, k6-rs prints how much and why, and exits with code 1. Failed thresholds, hook timeouts, and stopped or interrupted runs keep their own codes. The JSON output is an exception: samples it drops because its queue is full are reported as a warning and in the diagnostics sidecar, and do not change the exit code.

CSV and DuckDB outputs keep at most 1,000 tagged series. Samples past that limit are added up per metric in a series tagged `k6rs_overflow:true`, with a warning at the end. The limit does not affect thresholds, the summary, or the json and influxdb outputs.

Prometheus is not supported. `--out prometheus=...` and `--out experimental-prometheus-rw=...` are rejected before the test starts.

### Networking Options

The default Hyper client assigns one source address per VU round-robin from `localIPs` when configured.

Each VU keeps up to `batchPerHost` idle connections per route (default 6) and `batch` total (default 20). A `null` value uses the default. With `batchPerHost: 0`, the pool retains up to two idle connections per route. With `batch: 0`, it keeps a finite limit of 20 per VU. Both preserve keep-alive.

The same two script options limit each `http.batch()` call, whatever the VU count: at most `batch` requests in flight in total and `batchPerHost` per host. A host is the hostname and port as written in the URL. Requests start in order, and as in k6 a request waiting for its host occupies one of the `batch` slots, so a busy host delays others only once its waiting requests fill `batch`. Waiting counts toward neither the request timeout nor its timings. `batchPerHost: 0` removes the per-host limit. `batch: 0` runs requests one at a time, where k6 v2.4.0 hangs. The limits also apply in `setup()`, `teardown()` and `handleSummary()`.

Idle connections expire after 30 seconds. `noVUConnectionReuse` closes idle connections after each iteration. `noConnectionReuse` disables reuse even within an iteration. The optional reqwest backend still uses a shared pool and does not implement `noVUConnectionReuse`.

Both clients verify TLS certificates by default. Hyper warns when `insecureSkipTLSVerify` disables verification for a run. The optional reqwest backend requires verification and rejects that option at startup.

Hyper pools connections by the original hostname even when several hosts map to one IP. On redirects, Hyper retains `Authorization` and `Cookie` headers for the original hostname and its subdomains, even when the port or scheme changes. Only send credentials if you trust those destinations, including any HTTP downgrade. Other hosts lose these headers for the rest of the redirect chain. If a reused connection fails before response headers arrive, Hyper can try a fresh connection once for an idempotent request or a request that Hyper confirms was never dispatched. A dispatched POST is never automatically retried after a transport error.

Other settings include `tlsVersion`, `maxRedirects`, `userAgent`, `hosts`, `blacklistIPs`, `blockHostnames`, `httpDebug` and `localIPs`. Set `HTTP_PROXY` or `HTTPS_PROXY` to use a proxy.

### Other
- `setup()` / `teardown()` lifecycle with data sharing
- `handleSummary(data)` for custom summary output. As in k6, each metric with thresholds has their outcomes: `data.metrics.http_reqs.thresholds["count>5"].ok`. That includes metrics without samples. `--summary-export` writes the same data
- Custom metrics: `Trend`, `Counter`, `Rate`, `Gauge`
- Thresholds on metrics and on tagged submetrics, such as `orders{region:west}`. Custom metrics do not carry the `scenario` and `group` tags yet ([#16](https://github.com/huskercane/k6-rs/issues/16))
- `check()` and `group()`
- `fail()`, `randomSeed()`
- Relative imports via source inlining, with limitations on aliases and module scope
- Exported functions, `const`, `let` and `var`, each starting on its own line (or after an import); other export forms are rejected before the run starts
- Extension system via `k6/x/` (loads from `extensions/` directory)
- Ctrl+C graceful shutdown: the first press interrupts `setup()`, or stops the VUs and lets `teardown()` finish. The second exits at once
- `setupTimeout` and `teardownTimeout` (60 seconds by default). As in k6, they include the script's init code but apply only if the script defines the hook. If init code alone exceeds the limit, k6-rs exits 100 or 101, where k6 v2.4.0 exits 255
- Threshold validation before the run. An unknown metric, a malformed expression or selector, or a method that the metric type does not support exits with code 104, as in k6. `--no-thresholds` skips it
- k6 exit codes for a setup timeout (100), a teardown timeout (101) and an interrupted run (105). They take precedence over failed thresholds (99)

## Example: Long-Duration Soak Test

This example runs two arrival-rate scenarios for **7 hours and 20 minutes**, reaching a combined target of 150 iterations per second. Replace both `api.example.com` URLs with endpoints you have permission to test. Start with shorter stages and lower rates to check capacity before running the full test.

Supply test credentials through `--env USERNAME=... --env TOKEN=...` or a local `.env` file. This script uses one test identity. Distributing identities through `SharedArray` requires JavaScript bindings that are not yet implemented.

```js
// soak_test.js
import http from 'k6/http';
import { check, sleep } from 'k6';
import { Trend, Rate } from 'k6/metrics';

const user = { username: __ENV.USERNAME, token: __ENV.TOKEN };

// Custom metrics per endpoint
const loginDuration = new Trend('login_duration');
const loginFailRate = new Rate('login_failures');
const dashboardDuration = new Trend('dashboard_duration');
const dashboardFailRate = new Rate('dashboard_failures');

export const options = {
  discardResponseBodies: true,  // critical for long soak tests

  scenarios: {
    login_flow: {
      executor: 'ramping-arrival-rate',
      startRate: 10,
      timeUnit: '1s',
      preAllocatedVUs: 50,
      maxVUs: 2000,
      stages: [
        { duration: '10m', target: 50 },   // ramp up
        { duration: '7h',  target: 50 },   // sustained load
        { duration: '10m', target: 0 },    // ramp down
      ],
      exec: 'loginScenario',
    },
    dashboard_activity: {
      executor: 'ramping-arrival-rate',
      startRate: 5,
      timeUnit: '1s',
      preAllocatedVUs: 100,
      maxVUs: 3000,
      stages: [
        { duration: '10m', target: 100 },
        { duration: '7h',  target: 100 },
        { duration: '10m', target: 0 },
      ],
      exec: 'dashboardScenario',
    },
  },

  thresholds: {
    'login_duration': ['p(95)<2000'],
    'login_failures': ['rate<0.01'],
    'dashboard_duration': ['p(95)<3000'],
    'dashboard_failures': ['rate<0.01'],
  },
};

export function loginScenario() {
  const res = http.post('https://api.example.com/auth/login', JSON.stringify({
    username: user.username,
    token: user.token,
  }), {
    headers: { 'Content-Type': 'application/json' },
    timeout: '30s',
  });

  loginDuration.add(res.timings.duration);
  loginFailRate.add(res.status !== 200);

  check(res, {
    'login succeeded': (r) => r.status === 200,
  });

  sleep(1);
}

export function dashboardScenario() {
  const res = http.get('https://api.example.com/dashboard/summary', {
    headers: {
      'Authorization': `Bearer ${user.token}`,
    },
    timeout: '60s',
  });

  dashboardDuration.add(res.timings.duration);
  dashboardFailRate.add(res.status !== 200);

  check(res, {
    'dashboard loaded': (r) => r.status === 200,
  });

  sleep(1);
}
```

To capture the final summary, run the script with `--summary-export`. Size disk space separately if streaming individual samples.

```bash
k6-rs run soak_test.js --summary-export summary.json
```

Each arrival-rate scenario has a bounded VU pool. When that pool is exhausted, new iterations are dropped and counted in `dropped_iterations`. Measure memory usage with your actual script and response sizes before choosing VU limits for a long run; this example is not a benchmark or a guarantee of memory usage.

If the script accidentally has unbounded globals (like a growing `Set` or `Array`), k6-rs warns you at startup:

```
WARNING: Potential memory leak detected at line 4:
  const cache = new Set()
  → This Set grows unboundedly across iterations.
  Fix: Move inside default function, or use a bounded LRU cache.
```

## CLI Reference

k6-rs aims to support the `k6 run` workflow, but is not yet a fully compatible drop-in replacement. See [Compatibility Status](#compatibility-status) and the unsupported options below before migrating a script.

```bash
k6-rs run [OPTIONS] <SCRIPT>
```

### Execution
| Flag | Short | Description |
|------|-------|-------------|
| `--vus` | `-u` | Number of virtual users |
| `--duration` | `-d` | Test duration (e.g., "30s", "5m") |
| `--iterations` | `-i` | Total iteration limit (shared-iterations) |
| `--stage` | `-s` | Ramping stage as `duration:target` (repeatable) |
| `--config` | | JSON config file (same format as script options) |

### Output
| Flag | Short | Description |
|------|-------|-------------|
| `--out` | `-o` | Output (repeatable): `json=`, `csv=`, `duckdb=` or `influxdb=` |
| `--influxdb` | | Shorthand for `--out influxdb=URL` |
| `--out-buffer-size` | | Samples each json or influxdb output may queue (default 1,048,576) |
| `--summary-export` | | Export end-of-test summary as JSON |

### HTTP & Networking
| Flag | Short | Description |
|------|-------|-------------|
| `--insecure-skip-tls-verify` | | Skip TLS certificate verification (Hyper only) |
| `--no-connection-reuse` | | Disable keep-alive connections |
| `--no-vu-connection-reuse` | | Close idle Hyper connections between iterations |
| `--max-redirects` | | Follow at most N redirects |
| `--user-agent` | | User agent string |
| `--http-debug` | | Log HTTP requests/responses ("" or "full") |
| `--rps` | | Accepted, but the request limit is not enforced |
| `--throw` | `-w` | Incomplete runtime support for HTTP exceptions |
| `--discard-response-bodies` | | Don't save HTTP response bodies |
| `--blacklist-ip` | | Block IP ranges, CIDR (repeatable) |
| `--block-hostnames` | | Block hostnames, wildcards (repeatable) |
| `--local-ips` | | Source IP pool (comma-separated) |
| `--dns` | | DNS config: `ttl=5m,select=random,policy=preferIPv4` |

### Lifecycle & Runtime
| Flag | Short | Description |
|------|-------|-------------|
| `--no-setup` | | Skip `setup()` |
| `--no-teardown` | | Skip `teardown()` |
| `--no-thresholds` | | Skip threshold evaluation |
| `--no-summary` | | Skip end-of-test summary |
| `--console-output` | | Redirect VU and lifecycle console messages to a file (subject to the console resource limits above) |
| `--env` | `-e` | Set env variable as `VAR=value` (repeatable) |
| `--tag` | | Add tag to all samples as `name=value` (repeatable) |

### Environment Variables and `.env` File

**This is a k6-rs extension not available in k6.**

k6-rs reads `.env` files from the working directory and the script directory. Only run scripts from trusted directories because `cmd:` values execute shell commands. Variables set via `--env` / `-e` flags take priority over `.env` values.

```bash
# These are equivalent:
k6-rs run script.js -e HOST=localhost -e PORT=8080

# Or use a .env file in the same directory as script.js:
# .env
HOST=localhost
PORT=8080
```

When a `.env` file is found, k6-rs prints what it loaded:
```
  reading 2 environment variable(s) from .env file
```

#### Secret Provider Integration (`cmd:` prefix)

Values starting with `cmd:` are executed as shell commands, letting you pull secrets from any provider without storing them in plaintext. The command's stdout (trimmed) becomes the value.

```env
# .env — no secrets in this file
DB_HOST=localhost
DB_PASS="cmd:security find-generic-password -s myapp -a dbuser -w"
API_KEY="cmd:op read op://vault/api/credential"
TOKEN="cmd:vault kv get -field=token secret/app"
```

This works with secret managers that support **non-interactive** (sessionless or pre-authenticated) CLI access:

| Provider | Example | How it works without a password |
|----------|---------|-------------------------------|
| macOS Keychain | `cmd:security find-generic-password -s myapp -w` | Unlocked at login |
| Linux (GNOME Keyring) | `cmd:secret-tool lookup service myapp key password` | Unlocked at login |
| 1Password CLI | `cmd:op read op://vault/item/field` | Session from `op signin` or biometric unlock |
| HashiCorp Vault | `cmd:vault kv get -field=password secret/db` | Token cached by `vault login` |
| AWS SSM | `cmd:aws ssm get-parameter --name /app/secret --with-decryption --query Parameter.Value --output text` | IAM role or `aws configure` |
| Azure Key Vault | `cmd:az keyvault secret show --name mykey --vault-name myvault --query value -o tsv` | Session from `az login` |

**Important:** `cmd:` only works with providers that can return secrets without prompting. If a provider needs a password or interactive login, the command will fail — k6-rs runs commands with stdin closed, so there is no way to type a password. Ensure your provider session is active before running the test:

```bash
# Pre-authenticate, then run your test
op signin              # 1Password
vault login            # HashiCorp Vault
az login               # Azure
aws sso login          # AWS

k6-rs run script.js
```

A 30-second timeout prevents the test from hanging if a command unexpectedly blocks.

Output masks commands to avoid leaking secrets:
```
  reading 3 environment variable(s) from .env file
  resolving 2 environment variable(s) via shell commands
    DB_PASS ← cmd:***
    API_KEY ← cmd:***
```

### Not Yet Supported

These k6 flags are not implemented. If you need any of these, open an issue.

| Flag | Reason |
|------|--------|
| `--linger` / `-l` | Requires API server keep-alive |
| `--system-tags` | System tag filtering not implemented |
| `--summary-trend-stats` | Custom trend stat selection not implemented |
| `--summary-time-unit` | Custom time unit display not implemented |
| `--execution-segment` | Distributed execution not supported |
| `--execution-segment-sequence` | Distributed execution not supported |
| `--compatibility-mode` | Not applicable (QuickJS, not goja) |
| `--type` / `-t` | Archive format not supported |
| `--include-system-env-vars` | Pass values explicitly with `-e` or .env |
| `--batch` | Set `batch` in the script options instead |
| `--batch-per-host` | Set `batchPerHost` in the script options instead |
| `--min-iteration-duration` | Minimum iteration pacing not implemented |
| `--traces-output` | OpenTelemetry tracing not supported |
| `--no-usage-report` | No telemetry to disable |

## Architecture

```
crates/
  k6-core/         # Shared config, scheduling models, metrics, thresholds, outputs, data primitives
  k6-js/           # QuickJS bindings, coroutine VUs, executor pools, k6 module implementations
  k6-cli/          # Binary: CLI argument parsing, wiring, progress display
  k6-conformance/  # Black-box comparisons against upstream k6
```

The workspace includes unit tests, JS/runtime integration tests, and upstream conformance scenarios. Run `cargo test --workspace` for the Rust test suite. See [TEST_PARITY.md](TEST_PARITY.md) for conformance commands and coverage notes.

### Dependency checks

CI checks the locked workspace on every pull request, on pushes to `main`, and weekly for newly published advisories. To run the same checks locally, install [cargo-deny](https://github.com/EmbarkStudios/cargo-deny) and run these commands from the repository root.

```sh
cargo install cargo-deny --locked
cargo deny --workspace --all-features --locked check
```

[The policy](deny.toml) checks RustSec advisories, yanked crates, licenses, dependency requirements and sources. Only crates.io is approved for external dependencies. Wildcard requirements fail the check. Duplicate versions produce warnings. Use `cargo tree --workspace --all-features --locked --duplicates` to investigate them.

### Profiling (CPU flame graphs)

> **The `http_bridge` Criterion bench no longer exists** — it benchmarked the
> sync execution path and was deleted with it (#6, commit `8acaa1f`). Stale
> `http_bridge-*` executables may still sit in `target/release/deps`; every
> one of them predates the coroutine runtime, so profiling them measures dead
> code. Delete them (`rm target/release/deps/http_bridge-*`) rather than let
> a "pick the newest executable" workflow silently profile one.

Profile the CLI itself. Build with frame pointers so `perf` can unwind
userspace stacks — do NOT use `--call-graph dwarf`: perf's DWARF mode
snapshots at most 64 KB of stack per sample, and the coroutine VU stacks
carry ~252 KB fat frames, so DWARF unwinding stops at the first frame and the
flame graph loses all userspace attribution (leaf libc/kernel frames only).
Frame-pointer walking has no such limit, and corosensei preserves the
frame-pointer chain across coroutine switches. `CFLAGS` covers the QuickJS C
objects. Changing `RUSTFLAGS` invalidates the build cache, so this rebuilds
everything (and the next plain `cargo build` rebuilds again).

```bash
RUSTFLAGS="-C force-frame-pointers=yes" CFLAGS="-fno-omit-frame-pointer" \
  cargo build --release
```

For apples-to-apples profiles across runs, use the canonical workload in
`profiling/bench.js` — the CLI twin of the deleted bench: plain `http.get` of
a tiny JSON body from a zero-latency local server, so the profile isolates
fixed per-iteration overhead rather than target-server or network cost. Keep
the script stable; vary VU count with `--vus` instead of editing it.

```js
// profiling/bench.js
import http from 'k6/http';

export const options = {
  vus: 1,
  duration: '60s',
};

const BASE = __ENV.K6_TEST_URL || 'http://127.0.0.1:8877';

export default function () {
  http.get(`${BASE}/`);
}
```

Start the zero-latency target server (port 8877 by default; pass a port as
the first argument and pass `-e K6_TEST_URL=http://127.0.0.1:PORT` to the runner):

```bash
cargo run --release -p k6-conformance --bin profiling_server &
```

Run the script under `perf` and render the flame graph:

```bash
perf record -F 997 -g --call-graph fp -o /tmp/k6rs.perf -- \
  target/release/k6-rs run profiling/bench.js

perf record -F 997 -g --call-graph fp -o /tmp/k6rs-1000vu.perf -- \
  target/release/k6-rs run --vus 1000 --duration 60s profiling/bench.js

~/.cargo/bin/flamegraph \
  --perfdata /tmp/k6rs.perf \
  --title 'k6-rs run: profiling/bench.js' \
  -o flamegraph.svg
```

Expect one `[unknown]` frame at the base of each thread's stack (the libc
thread trampoline — system libc is built without frame pointers). Frames
above it resolve normally. If instead the graph is almost all kernel frames
with only leaf libc symbols in userspace, the binary was built without
`force-frame-pointers` — rebuild with the flags above. Thread names in the
graph are truncated to 15 chars by perf.

## License

[AGPL-3.0-only](LICENSE)
