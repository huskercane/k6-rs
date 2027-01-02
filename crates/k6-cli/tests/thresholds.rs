//! Threshold verdicts on custom and built-in metrics must be those of k6. The expected
//! exit codes were measured with k6 v2.4.0. Each case covers one cause, because two
//! wrong results can cancel out: a zero counted as 1 and two halves counted as 0.
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::Command;

const PASS: i32 = 0;
const FAIL: i32 = 99;

fn server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            std::thread::spawn(move || {
                let mut socket = BufReader::new(socket.unwrap());
                let mut line = String::new();
                while socket.read_line(&mut line).unwrap_or(0) > 0 {
                    if line == "\r\n" {
                        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                        let _ = socket.get_mut().write_all(response);
                    }
                    line.clear();
                }
            });
        }
    });
    address
}

/// Run one iteration of `body` for each case and compare the exit codes.
fn verify(cases: &[(i32, &str, &str)]) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.js");
    let address = server();
    for (expected, thresholds, body) in cases {
        let script = format!(
            "import http from 'k6/http'; import {{ sleep }} from 'k6';
             import {{ Counter, Trend, Rate, Gauge }} from 'k6/metrics';
             const c = new Counter('orders'); const t = new Trend('lat', true);
             const r = new Rate('ok'); const g = new Gauge('depth');
             export const options = {{ vus: 1, iterations: 1, thresholds: {{ {thresholds} }} }};
             export default function () {{ {body} }}"
        );
        std::fs::write(&path, script.replace("SERVER", &address)).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_k6-rs"))
            .arg("run")
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(*expected),
            "{thresholds} after {body}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn selectors_see_only_the_samples_with_their_tags() {
    let two = "c.add(1, { region: 'west' }); c.add(2, { region: 'east' });";
    verify(&[
        (
            FAIL,
            "'orders{region:west}': ['count<1']",
            "c.add(1, { region: 'west' });",
        ),
        (
            PASS,
            "'orders{region:west}': ['count==1'], orders: ['count==3']",
            two,
        ),
        (PASS, "'orders{region:\"west\"}': ['count==1']", two),
        (
            PASS,
            "'orders{ \\'region\\' : \"west\" }': ['count==1']",
            two,
        ),
        (
            PASS,
            "'orders{a:1,b:2}': ['count==1'], 'orders{a:1}': ['count==3']",
            "c.add(1, { a: '1', b: '2' }); c.add(2, { a: '1' });",
        ),
        (
            PASS,
            "'ok{region:west}': ['rate==1'], ok: ['rate==0.5']",
            "r.add(true, { region: 'west' }); r.add(false, { region: 'east' });",
        ),
        (
            PASS,
            "'lat{region:west}': ['max==5'], lat: ['max==9']",
            "t.add(5, { region: 'west' }); t.add(9, { region: 'east' });",
        ),
        // Spaces inside quotes are part of the value, and make it a different one.
        (
            FAIL,
            "'ok{region:\" west \"}': ['rate>0.5']",
            "r.add(false, { region: ' west ' });",
        ),
        (
            PASS,
            "'orders{region:\" west \"}': ['count==1'], 'orders{region: west }': ['count==2']",
            "c.add(1, { region: ' west ' }); c.add(2, { region: 'west' });",
        ),
        // A gauge holds the latest value, including across tag sets.
        (
            PASS,
            "'depth{a:1}': ['value==7'], depth: ['value==2']",
            "g.add(9, { a: 1, b: 1 }); g.add(7, { a: 1, b: 2 }); g.add(2, { a: 2 });",
        ),
    ]);
}

#[test]
fn tag_values_may_contain_selector_syntax() {
    verify(&[(
        PASS,
        "'orders{u:a}': ['count==1'], orders: ['count==2']",
        "c.add(1, { u: 'a,b:c' }); c.add(1, { u: 'a' });",
    )]);
}

#[test]
fn selectors_without_matching_samples_evaluate_as_empty() {
    verify(&[
        (
            PASS,
            "'orders{region:north}': ['count<1']",
            "c.add(1, { region: 'west' });",
        ),
        (
            FAIL,
            "'orders{region:north}': ['count>0']",
            "c.add(1, { region: 'west' });",
        ),
        (
            FAIL,
            "'lat{region:north}': ['avg>5']",
            "t.add(10, { region: 'west' });",
        ),
        // A rate without samples has no value to fail on.
        (
            PASS,
            "'ok{region:north}': ['rate>0.9']",
            "r.add(1, { region: 'west' });",
        ),
        (PASS, "ok: ['rate>0.9'], checks: ['rate>0.9']", ""),
        // abortOnFail does not fire before the first sample.
        (
            PASS,
            "'orders{region:north}': [{ threshold: 'count>0', abortOnFail: true }]",
            "sleep(2.5); c.add(1, { region: 'north' });",
        ),
    ]);
}

#[test]
fn tagged_requests_are_counted_once() {
    verify(&[(
        PASS,
        "http_reqs: ['count==2'], 'http_reqs{status:200}': ['count==2']",
        "http.get('http://SERVER/'); http.get('http://SERVER/');",
    )]);
}

#[test]
fn zero_samples_count_as_zero() {
    let mixed = "for (let i = 0; i < 99; i++) t.add(0); t.add(100);";
    verify(&[
        (PASS, "orders: ['count==0']", "c.add(0);"),
        (
            PASS,
            "lat: ['p(95)==0', 'med==0', 'avg==0', 'max==0']",
            "t.add(0); t.add(0);",
        ),
        (PASS, "lat: ['p(95)<1', 'med==0', 'max==100']", mixed),
    ]);
}

#[test]
fn fractional_values_are_kept() {
    verify(&[
        (PASS, "orders: ['count==0.5']", "c.add(0.5);"),
        (
            PASS,
            "orders: ['count>0.29', 'count<0.31']",
            "c.add(0.1); c.add(0.2);",
        ),
        (PASS, "lat: ['med==1.5']", "t.add(1); t.add(2);"),
        // Below one microsecond.
        (
            PASS,
            "lat: ['p(95)>0.0004', 'p(95)<0.0006']",
            "t.add(0.0005); t.add(0.0005);",
        ),
    ]);
}

#[test]
fn percentiles_cover_any_range() {
    verify(&[
        (PASS, "lat: ['p(95)>9000000000']", "t.add(1e10);"),
        (
            PASS,
            "lat: ['p(0)==-1.1', 'p(100)==1.1']",
            "t.add(-1.1); t.add(1.1);",
        ),
        (
            PASS,
            "lat: ['min==-5', 'p(50)<0']",
            "t.add(-5); t.add(-5); t.add(3);",
        ),
        (
            PASS,
            "lat: ['p(0)==1', 'p(100)==10', 'p(99.9)>9.9', 'p(99.9)<10']",
            "for (let i = 1; i <= 10; i++) t.add(i);",
        ),
    ]);
}

/// What the thresholds see must also be what the run reports.
#[test]
fn summary_and_stream_keep_every_sample() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
    std::fs::write(
        path("test.js"),
        "import { Counter, Trend, Rate, Gauge } from 'k6/metrics';
         const c = new Counter('orders'); const t = new Trend('lat');
         const r = new Rate('ok'); const g = new Gauge('depth');
         export const options = { vus: 1, iterations: 1, thresholds: { 'orders{region:west}': ['count>0'] } };
         export default function () {
             c.add(0); c.add(0.5, { region: 'west', n: 2 }); c.add(0.25);
             t.add(0); t.add(0.0005, { region: 'a,b:c' }); t.add(-3);
             r.add(0, { region: 'west' }); r.add(0.5);
             g.add(-2.5, { region: 'west' });
         }",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_k6-rs"))
        .args(["run", "--summary-export", &path("summary.json")])
        .args(["--out", &format!("json={}", path("stream.json"))])
        .arg(path("test.js"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let summary = std::fs::read(path("summary.json")).unwrap();
    let summary: serde_json::Value = serde_json::from_slice(&summary).unwrap();
    let value = |metric: &str, name: &str| {
        let metric = &summary["metrics"][metric];
        // k6 has no `values` level, and calls the value of a rate `value`.
        let values = metric.get("values").unwrap_or(metric);
        values[name].as_f64()
    };
    assert_eq!(value("orders", "count"), Some(0.75));
    assert_eq!(value("orders{region:west}", "count"), Some(0.5));
    assert_eq!(value("lat", "min"), Some(-3.0));
    assert_eq!(value("lat", "med"), Some(0.0));
    assert_eq!(value("lat", "max"), Some(0.0005));
    assert_eq!(value("ok", "passes"), Some(1.0));
    assert_eq!(value("ok", "fails"), Some(1.0));
    assert_eq!(value("depth", "value"), Some(-2.5));

    let stream = std::fs::read_to_string(path("stream.json")).unwrap();
    let samples = |metric: &str| -> Vec<(f64, String)> {
        stream
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| event["type"] == "Point" && event["metric"] == metric)
            .map(|event| {
                let tags = &event["data"]["tags"];
                let tag = |name: &str| tags[name].as_str().unwrap_or("-").to_owned();
                let tags = format!("{} {}", tag("region"), tag("n"));
                (event["data"]["value"].as_f64().unwrap(), tags)
            })
            .collect()
    };
    let expected = |samples: &[(f64, &str)]| -> Vec<(f64, String)> {
        samples.iter().map(|(v, t)| (*v, t.to_string())).collect()
    };
    assert_eq!(
        samples("orders"),
        expected(&[(0.0, "- -"), (0.5, "west 2"), (0.25, "- -")])
    );
    assert_eq!(
        samples("lat"),
        expected(&[(0.0, "- -"), (0.0005, "a,b:c -"), (-3.0, "- -")])
    );
    assert_eq!(samples("ok"), expected(&[(0.0, "west -"), (0.5, "- -")]));
    assert_eq!(samples("depth"), expected(&[(-2.5, "west -")]));
}

/// Run a script with one metric of each type and these thresholds.
fn run_with_thresholds(thresholds: &str, args: &[&str]) -> (Option<i32>, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.js");
    let script = format!(
        "import {{ Counter, Trend, Rate, Gauge }} from 'k6/metrics';
         const c = new Counter('orders'); const t = new Trend('lat');
         const r = new Rate('ok'); const g = new Gauge('depth');
         if (__VU > 0) {{ new Counter('late'); }}
         export const options = {{ vus: 1, iterations: 1, thresholds: {{ {thresholds} }} }};
         export function setup() {{ console.log('SETUP_RAN'); }}
         export default function () {{ console.log('VU_RAN'); c.add(1); }}"
    );
    std::fs::write(&path, script).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_k6-rs"))
        .arg("run")
        .args(args)
        .arg(&path)
        .output()
        .unwrap();
    let log = [output.stdout, output.stderr].concat();
    (
        output.status.code(),
        String::from_utf8_lossy(&log).into_owned(),
    )
}

#[test]
fn invalid_thresholds_stop_the_run_before_setup() {
    for thresholds in [
        "nosuch: ['count<1']",
        "'nosuch{a:1}': ['count<1']",
        "nosuch: []",
        // Exists only in VUs, so init does not know it.
        "late: ['count<1']",
        "orders: ['count<<1']",
        "orders: ['count']",
        "orders: ['']",
        "orders: ['count=1']",
        "orders: ['count<5', 'foo<5']",
        "orders: [{ threshold: 'count<<1', abortOnFail: true }]",
        "orders: [{ abortOnFail: true }]",
        "orders: [null]",
        "nosuch: null",
        // Overflow. As infinity, this limit would always pass.
        "orders: ['count<1e999']",
        "orders: ['count<0x1p9999']",
        "orders: ['count<1_']",
        "lat: ['p(1e999)<1']",
        "orders: ['p(95)<1']",
        "depth: ['min<1']",
        "ok: ['value<1']",
        "lat: ['count==3']",
        "lat: ['p(101)<1']",
        "http_reqs: ['avg<1']",
        "'orders{}': ['count<5']",
        "'orders{w:}': ['count<5']",
        "'orders{w:a,}': ['count<5']",
        "'orders{w:a': ['count<5']",
        "'orders {w:a}': ['count<5']",
        "'orders{w:a} ': ['count<5']",
    ] {
        let (code, log) = run_with_thresholds(thresholds, &[]);
        assert_eq!(code, Some(104), "{thresholds}: {log}");
        for unexpected in ["SETUP_RAN", "VU_RAN"] {
            assert!(!log.contains(unexpected), "{thresholds}: {log}");
        }
    }
}

#[test]
fn valid_thresholds_need_no_samples() {
    let (code, log) = run_with_thresholds(
        "orders: ['count < 5', 'rate>=0'], depth: ['value<5'], ok: ['rate>0.9'],
         lat: ['avg<5', 'min<5', 'max<5', 'med<5', 'p(0)<5', 'p(99.99)<5'],
         'orders{w:a:b}': ['count<5'], 'orders{w:\"\"}': ['count<5'],
         'orders{w:a,w:b}': ['count<5'],
         iterations: ['count<1_000', 'count<0x1p2', 'count<Infinity', 'count>1e-999'],
         'lat{w:a}': ['p(9_5)<5'], 'lat{w:b}': null,
         'orders{w:c}': [{ threshold: 'count<5', abortOnFail: null, delayAbortEval: null }],
         'orders{w:d}': [{ threshold: 'count<5', abortOnFail: true, delayAbortEval: 5 }],
         'orders{w: }': ['count<5'], 'orders{w:f}': ['count>=0x0.0p-9223372036854775807'],
         'orders{w:g}': [{ Threshold: 'count<5', delayAbortEval: '+1s' }],
         'orders{w:h}': [{ threshold: 'count<5', delayAbortEval: '1e3' }],
         'orders{w:e}': [{ threshold: 'count<5', abortOnFail: true, delayAbortEval: '-1s' }],
         http_reqs: ['count>=0'], http_req_failed: ['rate<1'], checks: ['rate>0.5'],
         'http_req_duration{status:200}': ['p(95)<5'], http_req_tls_handshaking: ['max<5'],
         data_sent: ['count>=0'], data_received: ['count>=0'], vus: ['value<5'],
         vus_max: ['value<5'], iteration_duration: ['avg<5000'],
         dropped_iterations: ['count<5'], group_duration: ['avg<5'],
         ws_sessions: ['count>=0'], ws_msgs_sent: ['count>=0'],
         ws_msgs_received: ['count>=0'], ws_ping: ['avg<5'], ws_connecting: ['avg<5'],
         ws_session_duration: ['avg<5'], grpc_req_duration: ['avg<5']",
        &[],
    );
    assert_eq!(code, Some(PASS), "{log}");
}

#[test]
fn no_thresholds_skips_validation() {
    for thresholds in [
        "nosuch: ['count<1']",
        "orders: ['count<<1']",
        "orders: ['count<1e999']",
        "orders: [{ abortOnFail: true }]",
        "orders: [null]",
    ] {
        let (code, log) = run_with_thresholds(thresholds, &["--no-thresholds"]);
        assert_eq!(code, Some(PASS), "{thresholds}: {log}");
        assert!(log.contains("VU_RAN"), "{log}");
    }
}

/// Wrong types are errors in the options themselves, so the flag does not matter.
#[test]
fn threshold_fields_of_the_wrong_type_are_always_rejected() {
    for thresholds in [
        "orders: [5]",
        "orders: 5",
        "orders: [{ threshold: 5 }]",
        // Ignoring this would let a run continue that should stop.
        "orders: [{ threshold: 'count<5', abortOnFail: 'true' }]",
        "orders: [{ threshold: 'count<5', abortOnFail: 1 }]",
        "orders: [{ threshold: 'count<5', abortonfail: 'true' }]",
        "orders: [{ threshold: 'count<5', delayAbortEval: '- 1s' }]",
        "orders: [{ threshold: 'count<5', delayAbortEval: 'x' }]",
        "orders: [{ threshold: 'count<5', delayAbortEval: true }]",
    ] {
        for args in [&[][..], &["--no-thresholds"]] {
            let (code, log) = run_with_thresholds(thresholds, args);
            assert_eq!(code, Some(104), "{thresholds} {args:?}: {log}");
            assert!(!log.contains("VU_RAN"), "{thresholds}: {log}");
        }
    }
}

/// The exit code only says that some threshold failed. The export and handleSummary()
/// say which one, as in the data that k6 passes to handleSummary().
#[test]
fn summaries_report_the_outcome_of_each_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("test.js");
    let export = dir.path().join("summary.json");
    std::fs::write(
        &script,
        "import { Counter } from 'k6/metrics';
         const c = new Counter('orders');
         export const options = { vus: 1, iterations: 1, thresholds: {
             orders: ['count==3', 'count<1'], 'orders{ region: \"west\" }': ['count==1'],
         } };
         export default function () { c.add(1, { region: 'west' }); c.add(2); }
         export function handleSummary(data) { return { stdout: JSON.stringify(data) }; }",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_k6-rs"))
        .arg("run")
        .arg("--summary-export")
        .arg(&export)
        .arg(&script)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(FAIL));
    for json in [std::fs::read(&export).unwrap(), output.stdout] {
        let summary: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let metrics = &summary["metrics"];
        assert_eq!(
            metrics["orders"]["thresholds"],
            serde_json::json!({ "count==3": { "ok": true }, "count<1": { "ok": false } })
        );
        assert_eq!(
            metrics["orders{region:west}"]["thresholds"],
            serde_json::json!({ "count==1": { "ok": true } })
        );
        assert!(metrics["iterations"].get("thresholds").is_none());
    }
}

/// A threshold can fail because nothing was measured. The summaries must show it too.
/// The expected data is that of k6 v2.4.0.
#[test]
fn summaries_include_thresholds_on_metrics_without_samples() {
    let run = |args: &[&str], report: &str| {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("test.js");
        let export = dir.path().join("summary.json");
        std::fs::write(
            &script,
            format!(
                "import {{ Counter, Trend, Rate, Gauge }} from 'k6/metrics';
                 const c = new Counter('orders'); const t = new Trend('lat');
                 const r = new Rate('ok'); const g = new Gauge('depth');
                 export const options = {{ vus: 1, iterations: 1, thresholds: {{
                     'orders{{ region: \"west\" }}': ['count>0'], http_reqs: ['count>0'],
                     'lat{{a:1}}': ['p(95)<5', 'avg>5'], ok: ['rate>0.9'], depth: ['value>1'],
                     'orders{{region:north}}': [],
                 }} }};
                 export default function () {{ c.add(1, {{ region: 'east' }}); }}
                 {report}"
            ),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_k6-rs"))
            .arg("run")
            .args(args)
            .arg("--summary-export")
            .arg(&export)
            .arg(&script)
            .output()
            .unwrap();
        (output, std::fs::read(&export).unwrap())
    };
    let handle_summary =
        "export function handleSummary(data) { return { stdout: JSON.stringify(data) }; }";

    let (output, export) = run(&[], handle_summary);
    assert_eq!(output.status.code(), Some(FAIL));
    for json in [export, output.stdout] {
        let summary: serde_json::Value = serde_json::from_slice(&json).unwrap();
        let metrics = &summary["metrics"];
        for (name, kind, value, thresholds) in [
            (
                "orders{region:west}",
                "counter",
                "count",
                serde_json::json!({ "count>0": { "ok": false } }),
            ),
            (
                "http_reqs",
                "counter",
                "count",
                serde_json::json!({ "count>0": { "ok": false } }),
            ),
            (
                "lat{a:1}",
                "trend",
                "p(95)",
                serde_json::json!({ "p(95)<5": { "ok": true }, "avg>5": { "ok": false } }),
            ),
            // Passes, although its rate is reported as 0.
            (
                "ok",
                "rate",
                "rate",
                serde_json::json!({ "rate>0.9": { "ok": true } }),
            ),
            (
                "depth",
                "gauge",
                "value",
                serde_json::json!({ "value>1": { "ok": false } }),
            ),
            // No conditions, but still selected. The parent of a submetric is listed too.
            (
                "orders{region:north}",
                "counter",
                "count",
                serde_json::Value::Null,
            ),
            ("lat", "trend", "max", serde_json::Value::Null),
        ] {
            assert_eq!(metrics[name]["type"], kind, "{name}: {metrics}");
            assert_eq!(metrics[name]["values"][value], 0.0, "{name}: {metrics}");
            assert_eq!(metrics[name]["thresholds"], thresholds, "{name}");
        }
        assert_eq!(metrics["orders"]["values"]["count"], 1.0);
        // Neither measured nor selected.
        assert!(metrics.get("http_req_duration").is_none(), "{metrics}");
    }

    let (output, _) = run(&[], "");
    let log = String::from_utf8_lossy(&output.stderr);
    let failed = |name: &str| {
        log.lines()
            .any(|line| line.trim_start().starts_with(name) && line.ends_with('✗'))
    };
    assert!(failed("orders{region:west}"), "{log}");
    assert!(failed("http_reqs"), "{log}");

    let (output, export) = run(&["--no-thresholds"], handle_summary);
    assert_eq!(output.status.code(), Some(PASS));
    let summary: serde_json::Value = serde_json::from_slice(&export).unwrap();
    assert!(summary["metrics"].get("http_reqs").is_none(), "{summary}");
}
