# Upstream k6 Test Parity

This repository is a Rust implementation of the sibling Go project at
`../k6`. The goal is to eventually mirror the upstream test suite for every
subsystem k6-rs actually implements. We get there **conformance-scenario
first** (black-box behavioral diff against a real upstream `k6` binary) and
back-fill Rust unit tests for edge cases the harness can't observe.

Historical inventory from July 2026. For the January 2027 comparison with k6 v2.4.0, see the [measured results and reproducible probes](docs/benchmarks/2027-01-01/README.md). CI still pins v2.0.0.

## Hyper connection reuse

For [#20](https://github.com/huskercane/k6-rs/issues/20), the second scenario checked out a closed sender after the first scenario's Tokio runtime had stopped its driver. Each coroutine VU now owns its Hyper pool. A sender still busy after one driver turn is discarded. On a reused connection, a transport failure before response headers can trigger one fresh attempt for an idempotent method or a request known to be unsent. This can produce two server arrivals for one logical GET if the server loses the first response.

Run `cargo test --release --locked -p k6-rs --test http_pool -- --include-ignored` to include the longer acceptance test. The CLI tests compare summary metrics with requests recorded separately by a loopback server. These results are from macOS arm64 after the fix.

| Workload | Client | Server |
| --- | --- | --- |
| Two one-VU scenarios 300 ms apart, 100 runs | 200 requests, zero errors | Two GETs on separate connections in every run |
| 16 VUs × 6,250 iterations | 100,000 requests, zero errors | 100,000 unique IDs over 16 connections |
| Early response while the 8 MiB upload is still blocked | Both requests succeeded | Next GET arrived on a fresh connection |
| Reused GET loses its response | One fresh attempt, then success or a reported failure | At most two arrivals per logical GET |
| Response lost after the POST body arrived | One failure in four requests | One complete POST, no replay |
| Shutdown with a pending second GET | One completed request | Two arrivals, then socket closed |

The suite also covers staggered VU completion, overlapping scenarios, idle peer closes and both reuse options. The `profiling/baseline/wire.js` probe used three workload connections with `noVUConnectionReuse` in both Hyper and k6 v2.4.0. That comparison predates the [method and redirect fixes](https://github.com/huskercane/k6-rs/issues/23).

### Redirect cookies

The Hyper client handles a raw `Cookie` header and `params.cookies` consistently. It retains both, along with `Authorization`, on redirects to the initial hostname or its subdomains, including across ports. Once stripped on a redirect elsewhere, credentials stay removed.

In a local HTTP/1.1 test with two ports, Grafana k6 v2.4.0 retained `Authorization` and `params.cookies` on a port change but dropped the raw `Cookie` header. It also reapplied `params.cookies` on an unrelated host. The CLI test deliberately checks that k6-rs strips both forms on that hop.

### Reproducing the pool limits

Build with `cargo build --release --locked -p k6-rs`, then run `node profiling/baseline/pool.cjs` with Grafana k6 on PATH. Optionally pass paths to the binaries to compare as positional arguments. The probe uses a loopback HTTP/1.1 server, 20 iterations per VU, a 1 ms response delay and 2 ms between scheduled VU starts. Without staggering, two k6 comparison runs hit connection resets at 50 VUs. The table shows accepted sockets from one complete staggered comparison on macOS arm64.

| Workload | GETs | cc86aad | Revised pool | k6 v2.4.0 |
| --- | ---: | ---: | ---: | ---: |
| 1 VU cycling through five hostnames | 100 | 100 | 5 | 5 |
| 10 VUs batching six GETs per iteration | 1,200 | 783 | 60 | 60 |
| 50 VUs batching six GETs per iteration | 6,000 | 4,072 | 300 | 300 |

All three runs delivered every expected GET. The probe also measures concurrency with a separate 20 ms response delay. Over ten batches of six GETs from one VU, both k6-rs and k6 reached six requests in flight (median 21.5 ms and 21 ms per batch). Before [#28](https://github.com/huskercane/k6-rs/issues/28), k6-rs reached two (64 ms). Timings and connection counts can vary with scheduling.

## Current Counts

| Suite | Count | Command |
| --- | ---: | --- |
| Upstream Go test files | 277 | `find ../k6 -name '*_test.go'` |
| Upstream Go `Test*` functions | 1281 | `rg '^func Test' ../k6 -g '*_test.go'` |
| Upstream Go benchmarks | 31 | `rg '^func Benchmark' ../k6 -g '*_test.go'` |
| Rust test annotations | 679 | `rg '#\[(tokio::)?test\]' crates -g '*.rs'` |
| Rust conformance scenarios | 14 | `find crates/k6-conformance/scripts -mindepth 1 -maxdepth 1 -type d` |

Rust test annotations by crate:

| Crate | Tests |
| --- | ---: |
| `k6-js` | 315 |
| `k6-core` | 197 |
| `k6-conformance` | 54 |
| `k6-cli` | 113 |

## Scope: what we do NOT mirror

Matching all 1281 upstream functions is the wrong target — roughly 290 of them
test subsystems k6-rs deliberately does not own. These are struck up front so
the parity backlog reflects real, reachable work. Re-evaluate only if the
underlying decision changes (e.g. cloud support is added).

| Struck area | ~Funcs | Why it is out of scope |
| --- | ---: | --- |
| `internal/js/tc39`, `tc55`, `compiler` (+ sourcemap/babel/bundler subset of `internal/js` root) | ~124 | **The engine is rquickjs (QuickJS).** ECMAScript spec conformance is QuickJS's responsibility and is validated by its own test262 runs. These upstream tests exercise goja + the babel-based compiler; re-porting them re-tests QuickJS. Keep only a thin smoke set proving k6-rs's own module resolution + init-context. |
| `cloudapi`, `internal/cloudapi`, `output/cloud` | 85 | No cloud subsystem in k6-rs. |
| `internal/js/modules/k6/websockets` | 51 | k6-rs implements the older `k6/ws` (26 upstream funcs), not the newer experimental `websockets` API. Mirror `k6/ws`; strike `websockets`. |
| `internal/cmd` cloud / login / launcher / archive tests | ~27 | No such subcommands (only a `login` stub). |

Deferred (mirror once the feature lands, not before):

| Deferred area | ~Funcs | Blocked on |
| --- | ---: | --- |
| `internal/js/modules/k6/data` (SharedArray) | 11 | SharedArray not yet implemented in k6-rs. |

Applicable, reachable universe ≈ **~990 functions**. The correctness-critical
core (executors, metrics/thresholds, HTTP) is only ~180 of those.

## Status Definitions

| Status | Meaning |
| --- | --- |
| Covered | Rust has focused tests / conformance scenarios for the same behavior class. |
| Partial | Rust covers important behavior, but not the upstream breadth. |
| Missing | Upstream has tests and this repo has no obvious equivalent. |
| Not applicable | Struck above — not implemented or intentionally delegated (e.g. to QuickJS). |

## Parity Matrix

Priority reflects blast radius for a load tester: "if this is wrong, every
result is silently wrong" outranks module breadth.

| Upstream area | Applicable funcs | Rust coverage | Status | Priority |
| --- | ---: | --- | --- | --- |
| Executors + scheduling | 74 (`lib/executor` 53, `internal/execution` 21) | 33 executor unit tests + conformance `08`–`13` (all 6 non-external executors); attempted-vs-dropped accounting | Covered (behavioral) | **T1 — in progress** |
| Metrics, thresholds, tags, summaries | 68 (`metrics` 54, `internal/metrics` 14) | `k6-core/src/metrics.rs`, `thresholds.rs`, `summary.rs`, conformance `02`–`06`; `===` threshold operator, URL-like tag-value selector parsing, `dropped_iterations` emission | Partial (broadening) | **T1** |
| HTTP JS module | 35 (`js/modules/k6/http`) | `k6-js/src/api/http.rs`, e2e HTTP tests, conformance `01`; response callbacks + `expectedStatuses`, form-urlencoded/multipart bodies, `http.file` | Partial (broadening) | **T1** |
| Output backends (non-cloud) | ~100 (`internal/output` 96 minus cloud, `output` 48) | `k6-core/src/output/*`, `k6-cli/tests/outputs.rs`, conformance `07`; live InfluxDB delivery against a local receiver (retries, rejection, outage, drops, shutdown deadline), RFC-4180 quoting (csv/duckdb). Prometheus remote write is rejected as unsupported | Partial (broadening) | T2 |
| Networking options + resolvers | 53 (`lib/netext` 34, `lib/types` 19) | `k6-core/src/config.rs`, HTTP client tests; DNS select/policy/ttl validation, extended duration units (`ns/us/µs/ms/s/m/h/d`) | Partial (broadening) | T2 |
| CLI run + config consolidation | ~141 (`internal/cmd` minus struck) | `k6-cli/src/main.rs`, `env.rs`, analysis tests; file→script→CLI precedence with scenario-metadata preservation, `--dns` flag validation | Partial (broadening) | T2 |
| WebSocket (`k6/ws`) | 26 | `k6-js/src/api/ws.rs` | Partial | T3 |
| gRPC | 21 | `k6-js/src/api/grpc.rs` | Partial | T3 |
| Execution JS module | 14 | `k6-js/src/api/execution.rs`; zero-based `__ITER`, VU/scenario iteration-info override globals | Partial (broadening) | T3 |
| crypto / webcrypto / encoding | 17 | `k6-js/src/api/{crypto,webcrypto,encoding}.rs` | Partial | T3 |
| Event loop + task queue | 13 (`internal/js/eventloop` 11, `taskqueue` 2) | runtime/event-loop tests in `k6-js` | Partial | T3 |
| API routes | 11 (`api/v1`, `internal/api`) | Core control tests and `tests/rest_api.py` cover the retained v2.0.0 status, metrics, groups, setup/teardown APIs, initial resume, immediate stop, concurrent commands, and lifecycle timeouts. Removed executor rejected before setup (104); scaling rejected (500). See README for runtime/diagnostic limitations. | Partial (behavioral) | T4 |
| Loader, archive, fsext | 16 (`internal/loader` 10, `lib/fsext` 6) | import/`open()` tests in `k6-js` | Partial | T4 |
| HTML JS module | 9 | `k6-js/src/api/html.rs` | Partial | T4 |
| UI, event, usage, secretsource | ~14 | `k6-cli` analysis + `k6-js` secrets tests | Partial | T4 |
| JS runtime / TC39 / compiler / bundler | — | delegated to QuickJS | Not applicable | — |
| Cloud API + cloud output | — | not implemented | Not applicable | — |

## Existing Conformance Scenarios

`crates/k6-conformance` is the primary parity mechanism. Current scripts:

- `01_http_get`
- `02_threshold_p99`
- `03_checks_named`
- `04_groups_nested`
- `05_full_tag_submetric`
- `06_threshold_abort`
- `07_json_sink_stream`
- `08_exec_shared_iterations` — exact total-iteration count parity
- `09_exec_per_vu_iterations` — exact `vus * iterations` product parity
- `10_exec_constant_arrival_rate` — target-rate count parity (150/150)
- `11_exec_constant_vus` — VU gauge held, rate-limited count band
- `12_exec_ramping_vus` — staged VU ramp shape + count
- `13_exec_ramping_arrival_rate` — staged arrival-rate integral (the OOM soak executor)
- `14_concurrent_scenarios` — overlapping scenarios and `startTime`

CI runs all of them against k6 v2.0.0, the version k6-rs implements, and v2.4.0. What can fail a run:

- **Traffic.** The test server counts the requests by method and path. The count must match `[requests]` in `expectations.toml`, and the client must report the same methods and statuses. Requests without a successful response fail the run.
- **Verdicts.** The exit code and the outcome of every threshold.
- **Metrics.** Counters, sample counts, rates as numerator and denominator, and gauges. Of `vus` only the peak is compared, because k6 samples it once per second and k6-rs on every change.

Durations and throughput depend on the machine. They are listed under `timing` in the `--report-json` file and never fail a run.

Run the harness with:

```bash
cargo run -p k6-conformance -- run --upstream-bin ../k6/k6 --k6rs-bin target/debug/k6-rs
```

Use `--filter <substr>` to run a subset. `K6_BIN` / `K6RS_BIN` if the binaries
live elsewhere. Build the upstream oracle first: `cd ../k6 && go build -o k6 .`.

Two more checks use the same binaries:

```bash
# The gate must report a k6-rs that loses requests, crashes or hangs
python3 crates/k6-conformance/tests/negative_control.py --harness target/debug/k6-conformance
# Workload defaults, execution identity, abort and unsupported options
python3 crates/k6-conformance/tests/cli_regressions.py --bin target/debug/k6-rs
```

`KNOWN_GAPS` in `cli_regressions.py` lists the cases that k6-rs does not pass yet, with their issues and the exit code, iteration count and output that k6-rs shows instead. Any other failure of these cases is a new regression. Crashes and timeouts always fail. A fix must remove its entry, or the script fails.

### Benchmarks

```bash
cargo build --release --locked -p k6-rs
cargo run --release --locked -p k6-conformance -- bench --report-json bench.json
```

This times both binaries on the same 50,000 requests, in alternating pairs. Runs with lost or failed requests stay in the report but are excluded from the medians, and a workload without a valid pair is an error. Publish numbers only from a dedicated, otherwise idle host. The server runs on the same machine as the client.

## Bugs Found By The Harness

- **Ramping-executor iteration under-dispatch (fixed 2026-07-09).** Scaffolding
  `12`/`13` surfaced a stable ~8% (ramping-arrival-rate) / ~12% (ramping-vus)
  iteration deficit vs upstream. Root causes: `ramping_arrival_rate.rs` slept
  `1/instantaneous-rate` between single dispatches, under-integrating the ramp;
  `ramping_vus.rs` truncated (`as u32`) the interpolated VU count, holding one
  VU short across each ramp. Fixed by integrating the arrival curve
  (catch-up-to-integral) and rounding the VU count; k6-rs now matches upstream
  within <1% / ~2%. This mattered because the 8-hour OOM soak workload runs on
  ramping-arrival-rate — it was applying ~8% less load than the equivalent
  upstream config. Regression-locked by `expected_arrivals_integrates_the_ramp`
  and `ramp_matches_integral_count` unit tests.

## Parity Fixes Surfaced While Adding Tests

Writing the Tier-1/Tier-2 tests exposed several behaviors that diverged from
upstream; each was fixed and regression-locked (2026-07-09):

- **dropped_iterations never emitted.** The metric had no production caller —
  shared/per-vu executors only tracked a summary field. Now emitted per scenario
  (`main.rs`), and counted as `total − attempted` (an errored-but-started
  iteration is not misfiled as dropped).
- **Object HTTP bodies defaulted to JSON.** Upstream sends an object body as
  `x-www-form-urlencoded`, or `multipart/form-data` when it contains an
  `http.file()`. Both encodings are now implemented; JSON requires an explicit
  `JSON.stringify()`, matching upstream.
- **Response callbacks.** `setResponseCallback` / per-request `responseCallback`
  / `expectedStatuses` with argument validation; `responseCallback: null`
  disables `http_req_failed` emission (upstream semantic).
- **Requests on the wire.** `k6-cli/tests/http_accounting.rs` compares a server's
  request log with the JSON samples for both clients: methods keep their
  spelling, and every redirect hop is its own request.
- **InfluxDB line-protocol escaping** (measurement, tag keys and tag values)
  and **RFC-4180 CSV quoting** (csv + duckdb) for payloads containing
  commas, spaces, `=`, or quotes.
- **DNS config validation** (`select`/`policy` enums, `ttl` duration-or-`inf`)
  and an **extended duration parser** (`ns/us/µs/ms/s/m/h/d`, fractional
  components, negative rejected).
- **`__ITER` is zero-based** to JS, matching upstream; execution-info VU/scenario
  iteration globals honor scheduler-supplied overrides.

## Known Issues

- **Sub-ms timing-band fragility in `02`–`07`.** On fast/quiet machines these
  micro-scripts fail their trend/rate bands: upstream runs sub-ms per iteration
  and k6-rs's QuickJS-vs-Go per-iteration overhead makes the *ratio* swing
  3–4× even though absolute times are all sub-millisecond (the effect
  `01_http_get` documents and neutralizes by ignoring trends/rates). Findings
  are purely `[drift]` on trend/rate metrics — counts, checks, thresholds,
  group structure, and exit codes all still match. The durable fix (tracked,
  not yet done) is to restructure these to longer-duration or
  real-latency scripts where per-iteration overhead amortizes, per the
  `01_http_get` rationale — **not** to widen the bands.

## Recommended Next Steps

Ordered by the priority column above.

1. **Finish T1.** Executors are behaviorally covered (`08`–`13`); port the
   21 `internal/execution` scheduling edge cases as unit tests, then close out
   metrics/thresholds and the remaining HTTP module breadth (async request true
   concurrency is gated on the async-runtime epic — see `ASYNC_RUNTIME_PLAN.md`).
2. **T2 outputs are now unit-locked** (escaping/naming per backend). Next: a
   live-backend conformance path (or a golden-file diff) for influx line output, since the harness only covers the JSON sink (`07`) today.
3. **T2 netext depth.** DNS/duration parsing is covered; still open — resolver
   select/rotate behavior, blocklist/CIDR matching, and dialer parity
   (`lib/netext`), the 8h-soak risk surface.
4. **T2 cmd/config.** Consolidation precedence is locked; extend to the
   `cmd_run_test.go` end-to-end surface once executors/config settle.
5. **Method per area:** anything observable in output (counts, metric values,
   threshold aborts, formats) → conformance scenario; internal error strings /
   boundary rejections → ported Rust unit test.
6. Keep this file honest: re-run the count commands after large upstream syncs
   and after adding tests, and update the snapshot date.

REST conformance (Python standard library only). `expected_status()` holds what depends on the k6 version:

```bash
cargo build --locked -p k6-rs
python3 crates/k6-conformance/tests/rest_api.py --bin /path/to/k6-v2.0.0
python3 crates/k6-conformance/tests/rest_api.py --bin target/debug/k6-rs
```

These checks drive real loopback servers and validate responses, lifecycle ordering,
concurrent commands, and stop exit codes independently of the metric-stream harness.

### Concurrent scenarios and startTime (#16)

`14_concurrent_scenarios` compares two overlapping per-VU scenarios against
upstream k6 v2.0.0. It checks delayed starts against the common post-setup clock,
iteration/request counts, checks, and counter rates. Byte-stream sample counts
are excluded explicitly: upstream emits per-VU samples plus setup, while k6-rs
emits per-request samples. This fixture does not establish byte-stream parity.

`crates/k6-cli/tests/scenarios.rs` also covers slow setup, aggregate VU gauges,
idle start-time gaps in the rate denominator, lifecycle ordering, and a threshold
abort cancelling both overlapping executors and a pending delayed scenario.
Scenario pools remain bounded independently. Gauge values describe reserved
pool capacity; dynamic ramping/arrival allocation and execution-context metadata
remain separate compatibility work.

Validation: `cargo test --workspace` passes (567 passed, 3 ignored), and the new
upstream conformance case passes. Workspace formatting and strict Clippy checks
report pre-existing findings in unchanged code; changed Rust code is formatted,
and package-local Clippy reports no new warnings in the scheduling changes.

Release spot check (three paired runs, local profiling HTTP server, 20 VUs per
scenario, 2s duration, one GET plus 5ms sleep per iteration; medians):

| Workload | Version | Wall seconds | Requests/s | CPU seconds | Peak RSS KiB | HTTP failure rate |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Single scenario | Baseline | 2.02 | 3204 | 0.80 | 28512 | 0% |
| Single scenario | Concurrent scheduler | 2.02 | 3184 | 0.86 | 28900 | 0% |
| Two scenarios | Baseline (serial) | 4.03 | 3203 | 1.68 | 32548 | 0.14% |
| Two scenarios | Concurrent scheduler | 2.03 | 6379 | 1.70 | 33800 | 0% |

Overlap intentionally doubles simultaneous load and keeps both bounded pools
resident. Process overhead beyond the execution window was approximately 20ms.
These short runs are noisy, not a throughput guarantee or a soak result. An
unpaced probe produced HTTP failures in both versions (median up to 0.4%); its
throughput is not a clean scheduler comparison. The baseline's remaining paced
multi-scenario failures are recorded rather than treated as successful requests.
