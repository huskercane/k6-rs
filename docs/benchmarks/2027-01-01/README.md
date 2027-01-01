# k6-rs engineering review and reproduction guide

1 January 2027 · macOS arm64 · huskercane/k6-rs b5186ed49725e2ae84b3926a84483f1533a50778 · Rust 1.99.1 · k6 v2.4.0 (Homebrew) · Hyper

## Recommendation

Keep the coroutine engine. Aim first for trustworthy HTTP API and soak tests on constrained machines. Measure successful traffic delivered per core and per GiB subject to a load schedule. The first two blockers are connection lifetime and metric correctness. High tag cardinality can erase the memory advantage even at one VU. Require agreement on delivered work and threshold decisions before measuring speedups.

## Reproduce

The [probe runner](../../../profiling/baseline/run.py) packages the original workloads for repeat use. From the repository root with Rust, Python 3.9+, Node.js 20+ and k6 on PATH, use a clean checkout without .env files. The workloads use loopback ports 18877 and 18878. Remove proxy overrides and custom k6 settings. The runner records logs, summaries, exit codes and fixture observations under a unique target/baseline directory. On macOS it also captures /usr/bin/time -l statistics. A completed comparison can include failed thresholds.

```sh
cargo build --locked --release --workspace
export K6_NO_USAGE_REPORT=true
python3 profiling/baseline/run.py sequential noReuse fixed fixedNoReuse --repeat 3
python3 profiling/baseline/run.py zero percentile scope counter identity abort time default
python3 profiling/baseline/run.py wire tag1 tag16 tag64
python3 profiling/baseline/run.py rate density bench --repeat 3
```

For the original source revision, copy profiling/baseline into a separate checkout at [b5186ed](https://github.com/huskercane/k6-rs/commit/b5186ed49725e2ae84b3926a84483f1533a50778). The measurements below used the same scripts before formatting and packaging. Engine order alternated for throughput, while the original fixed and paced probes ran upstream first. Timing varies by host.

Run the suite and each check independently. CI pins k6 v2.0.0. This review compared with [v2.4.0](https://github.com/grafana/k6/releases/tag/v2.4.0) and did not repeat the pinned comparison.

```sh
cargo test --release --locked --workspace --no-fail-fast
target/release/k6-conformance run --k6rs-bin target/release/k6-rs --report-json target/conformance.json
python3 crates/k6-conformance/tests/rest_api.py --bin target/release/k6-rs
python3 crates/k6-conformance/tests/rest_api.py --bin k6
```

## CLI observations

| Probe | k6 v2.4.0 | k6-rs |
|---|---|---|
| Tagged orders counter, west count below 1 | Exit 99 | Exit 0, tag missing |
| Counter.add(0), count equals zero | Exit 0 | Exit 99, count 1 |
| Trend of 99 zeros and 100 ms, p95 below 1 ms | Exit 0, p95 0 | Exit 99, p95 100.031 ms |
| execution.test.abort() | Exit 108 | Three errored iterations, exit 0 |
| Three users in checkout | Named scenario, IDs 1–3, unique iteration indices | Empty name, IDs 0–2, all indices 0 |
| No workload options, 100 ms sleep | One iteration | 99 iterations in about ten seconds |
| Cold GET duration minus sending, waiting and receiving | Approximately zero | 0.27 ms, including connection setup |

The [upstream metric definition](https://grafana.com/docs/k6/latest/using-k6/metrics/reference/) excludes connection setup from request duration. The combined counter probe happens to pass because a zero counted as one cancels out two lost halves. Keep separate tests.

## Measurements

- The workspace suite recorded 566 passing tests, three ignored and one localIP bind error for 127.0.0.2 on this Mac. REST checks passed against Rust. The upstream check stopped at an additional execution_result attribute.
- The [conformance report](conformance.json) contains 7 passes and 7 failures. All 117 findings were classified as numeric drift. The comparator skips Rate and Gauge values. In passing case 08 one Rust request returned status 0.
- The [fixture results](fixtures.csv) show the two-scenario reproduction with 300 ms between start times. All three Rust runs lost request two. Disabling reuse delivered both each time. The 16-VU test had 28 reported failures in 2,400 attempts with reuse and zero without. The server saw 2,395 with reuse. The CSV subtracts one connection for the report fetch. The fixture excludes that fetch from hits. Failure does not imply a request never reached the server.
- The rate probe provides an independent server count. At 500 iterations/s for five seconds, 32 VUs and 20 ms server delay, Rust delivered 2,500 requests each time yet reported 8, 4 and 11 failures. Upstream delivered 2,501, 2,501 and 2,500, with zero failures. Neither dropped iterations. Server arrival timestamps in milliseconds are in the runner’s .run.json files. The gap quantile is interarrival spacing, not scheduling lateness.
- wire.js combines three PROPFIND operations and three GETs that redirect once. Server logs show Rust sent GET for PROPFIND and reported six requests for nine hits. It used one workload connection across iterations despite noVUConnectionReuse. Upstream used three and reported nine.
- tag1, tag16, tag64 hold traffic at 64 GETs, one VU. Peak Rust RSS was 19.2, 78.6 and 269.3 MiB. Upstream was 35.7, 35.8 and 35.8. One run per cell includes summary and export. This demonstrates cardinality sensitivity, not a time-based leak.
- The density probe covers ten 100 ms sleeps per VU, 512 VUs. Both completed all 5,120 iterations in all three trials. Median peak RSS was 98.9 MiB upstream and 189.3 MiB Rust. This measures initialization plus a short workload.
- The [throughput CSV](throughput.csv) contains raw attempts divided by process wall time. Multiply req_per_wall_s by (1 - failed_rate) before computing the median across three four-second runs. The target was the repo profiling_server on the same machine, tiny HTTP/1.1 GET, explicit -e URL, no streamed output. Timings include startup and summary. The first attempt using shell env alone was discarded. CPU is process user plus system from macOS time, excluding the fixture.

| VUs | k6 successful/s | Rust successful/s | k6 peak MiB | Rust peak MiB | k6 CPU µs/success | Rust CPU µs/success | Rust failures across trials |
|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | 18,286 | 17,976 | 62.5 | 19.6 | 59.69 | 25.40 | 0 |
| 32 | 84,642 | 87,161 | 198.9 | 38.1 | 57.31 | 56.66 | 231 |
| 128 | 79,426 | 89,705 | 204.2 | 72.3 | 61.10 | 54.89 | 63 |

All upstream HTTP speed trials had zero failures. These measurements are exploratory. Different tag sets, connection sharing, startup and generator errors prevent a fair speed claim.

## Implementation order and acceptance tests

Follow [transport](https://github.com/huskercane/k6-rs/issues/20), [metrics](https://github.com/huskercane/k6-rs/issues/21), [cardinality](https://github.com/huskercane/k6-rs/issues/22), [HTTP semantics](https://github.com/huskercane/k6-rs/issues/23), [output delivery](https://github.com/huskercane/k6-rs/issues/24) and [conformance](https://github.com/huskercane/k6-rs/issues/25).

1. Extend crates/k6-conformance/src/diff/mod.rs to compare rate numerators and denominators, gauge semantics, threshold outcomes, and server observations. Keep noisy latency differences in a separate report. Test that an intentionally missing request fails the suite.
2. Give the transport a lifetime at least as long as its connections. Start with VU-owned pools on the owning runtime and a shared immutable TLS configuration. Compare against an explicit shared transport with long-lived drivers. Test sequential and overlapping scenarios, idle closes, graceful stop and noVUConnectionReuse. Never automatically replay ambiguous writes. Require 100 sequential reproductions and 100,000 controlled requests without unexpected failures, duplicates or missing requests.
3. Preserve methods, count redirects per hop, split connection phases from duration and preserve elapsed time on errors. Reject unsupported behavior during validation. Align defaults, scenario identity, tags, abort and counter types. Require exact verdicts on deterministic probes.
4. Aggregate the base series and declared selectors. Keep full tags in streamed events. Bound other series by bytes and count. Include zero observations and test quantile error. Measure snapshot peak separately. Compare 1, 16, 64 and 1,000 tag values with and without selectors. Require near-flat aggregate memory for unselected tags and visible limits for selected tags.
5. Profile initialization and hot paths separately. Prepare modules once per run, instantiate isolated contexts, share immutable data, reduce metric contention and measure event-loop lag. Run 30-minute, two-hour and eight-hour tests with steady load, slowdown and recovery. Record process RSS, CPU, sockets, actual VUs, scheduling delay, arrivals, completions, errors and sink loss. Treat a generator failure as an invalid result.
6. Ship a compatibility checker, one functioning live exporter, a stable result format and a baseline comparison command. Publish exact scripts and versioned compatibility results before broadening the API.
