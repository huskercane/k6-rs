//! Outputs deliver what the run measured, or the run fails.
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Output;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

/// Bodies of the POST requests so far, with their arrival times.
type Log = Arc<Mutex<Vec<(Instant, String)>>>;

/// Answers every request with `status`.
async fn start_server(status: &'static str) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let log = Log::default();
    let server_log = log.clone();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let log = server_log.clone();
            tokio::spawn(async move {
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let is_post = line.starts_with("POST");
                    let mut length = 0;
                    while line != "\r\n" {
                        line.clear();
                        reader.read_line(&mut line).await.unwrap();
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    line.clear();
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).await.unwrap();
                    if is_post {
                        let body = String::from_utf8(body).unwrap();
                        log.lock().unwrap().push((Instant::now(), body));
                    }
                    let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
                    reader.write_all(response.as_bytes()).await.unwrap();
                }
            });
        }
    });
    (address, log)
}

async fn run(dir: &Path, source: &str, args: &[String]) -> (Output, String) {
    let script = dir.join("test.js");
    std::fs::write(&script, source).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_k6-rs"))
        .env("NO_PROXY", "*")
        .arg("run")
        .args(args)
        .arg(&script)
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output, stderr)
}

#[tokio::test]
async fn unsupported_outputs_are_rejected_before_any_script_code_runs() {
    for name in ["prometheus", "experimental-prometheus-rw"] {
        let dir = tempfile::tempdir().unwrap();
        let (output, stderr) = run(
            dir.path(),
            "throw new Error('init ran'); export default function () {}",
            &[format!("--out={name}=http://127.0.0.1:9/api/v1/write")],
        )
        .await;
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("is not supported"), "{stderr}");
        assert!(stderr.contains("influxdb="), "{stderr}");
        assert!(!stderr.contains("init ran"), "{stderr}");
    }
}

/// Samples by (metric, method, status, value) and their timestamps.
type Samples = BTreeMap<(String, String, String, String), Vec<i128>>;

/// Values are in ms. serde_json may parse the last digit differently.
fn format_value(value: f64) -> String {
    format!("{value:.6}")
}

fn parse_lines(log: &Log) -> Samples {
    let mut samples = Samples::new();
    for (_, body) in log.lock().unwrap().iter() {
        for line in body.lines() {
            let mut parts = line.split(' ');
            let mut series = parts.next().unwrap().split(',');
            let name = series.next().unwrap().to_owned();
            let tags: BTreeMap<_, _> = series.map(|tag| tag.split_once('=').unwrap()).collect();
            let tag = |key| tags.get(key).copied().unwrap_or_default().to_owned();
            let value = parts.next().unwrap().strip_prefix("value=").unwrap();
            let value = format_value(value.parse().unwrap());
            let time = parts.next().unwrap().parse().unwrap();
            assert_eq!(parts.next(), None, "{line}");
            samples
                .entry((name, tag("method"), tag("status"), value))
                .or_default()
                .push(time);
        }
    }
    samples
}

#[tokio::test]
async fn influxdb_receives_every_sample_while_a_single_scenario_runs() {
    let (target, _) = start_server("200 OK").await;
    let (influx, log) = start_server("204 No Content").await;
    let dir = tempfile::tempdir().unwrap();
    let stream = dir.path().join("samples.json");
    let (output, stderr) = run(
        dir.path(),
        &format!(
            r#"
            import http from 'k6/http';
            import {{ sleep }} from 'k6';
            export const options = {{ vus: 2, duration: '3s' }};
            export default function () {{ http.get('http://{target}/'); sleep(0.1); }}
            "#
        ),
        &[
            format!("--influxdb=http://{influx}/k6"),
            format!("--out=json={}", stream.display()),
        ],
    )
    .await;
    let finished = Instant::now();
    assert!(output.status.success(), "{stderr}");

    let first = log.lock().unwrap().first().unwrap().0;
    let lead = finished - first;
    assert!(lead > Duration::from_secs(1), "delivered only at the end");

    // Both outputs got the same samples, up to the nanoseconds that keep
    // simultaneous InfluxDB points apart.
    let mut expected = Samples::new();
    for line in std::fs::read_to_string(&stream).unwrap().lines() {
        let event: Value = serde_json::from_str(line).unwrap();
        if event["type"] != "Point" {
            continue;
        }
        let data = &event["data"];
        let tag = |key: &str| data["tags"][key].as_str().unwrap_or_default().to_owned();
        let time = time::OffsetDateTime::parse(
            data["time"].as_str().unwrap(),
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        expected
            .entry((
                event["metric"].as_str().unwrap().to_owned(),
                tag("method"),
                tag("status"),
                format_value(data["value"].as_f64().unwrap()),
            ))
            .or_default()
            .push(time.unix_timestamp_nanos());
    }
    let mut actual = parse_lines(&log);
    assert!(
        actual
            .keys()
            .any(|key| key.0 == "http_reqs" && key.1 == "GET" && key.2 == "200")
    );
    let keys = |samples: &Samples| samples.keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&actual), keys(&expected));
    for (key, expected) in &mut expected {
        let actual = actual.get_mut(key).unwrap();
        actual.sort();
        expected.sort();
        assert_eq!(actual.len(), expected.len(), "{key:?}");
        for (actual, expected) in actual.iter().zip(expected) {
            assert!(
                (actual - *expected).abs() < 1_000_000,
                "{key:?}: {}",
                actual - *expected
            );
        }
    }
}

#[tokio::test]
async fn lost_samples_fail_the_run_unless_a_threshold_already_did() {
    let (influx, _) = start_server("404 Not Found").await;
    for (threshold, code) in [("count==1", 1), ("count==2", 99)] {
        let dir = tempfile::tempdir().unwrap();
        let (output, stderr) = run(
            dir.path(),
            &format!(
                "export const options = {{ iterations: 1, thresholds: {{ iterations: ['{threshold}'] }} }};
                export default function () {{}}"
            ),
            &[format!("--out=influxdb=http://me:secret@{influx}/k6")],
        )
        .await;
        assert_eq!(output.status.code(), Some(code), "{stderr}");
        assert!(stderr.contains("404 Not Found"), "{stderr}");
        assert!(stderr.contains("undelivered"), "{stderr}");
        assert!(!stderr.contains("secret"), "{stderr}");
        // The report is still shown.
        assert!(stderr.contains("iteration_duration"), "{stderr}");
    }
}

#[tokio::test]
async fn samples_from_a_failing_setup_are_delivered() {
    let (target, _) = start_server("200 OK").await;
    let (influx, log) = start_server("204 No Content").await;
    let dir = tempfile::tempdir().unwrap();
    let (output, stderr) = run(
        dir.path(),
        &format!(
            "import http from 'k6/http';
            export function setup() {{ http.get('http://{target}/'); throw new Error('no'); }}
            export default function () {{}}"
        ),
        &[format!("--out=influxdb=http://{influx}/k6")],
    )
    .await;
    assert!(!output.status.success(), "{stderr}");
    assert!(parse_lines(&log).keys().any(|key| key.0 == "http_reqs"));
}

/// Thresholds are exact whatever the number of tag values, and whichever outputs
/// run. Only the optional series in snapshot outputs are limited, visibly.
#[tokio::test]
async fn high_tag_cardinality_does_not_affect_thresholds() {
    let (target, _) = start_server("200 OK").await;
    let source = format!(
        r#"
        import http from 'k6/http';
        export const options = {{
            iterations: 300,
            thresholds: {{
                http_reqs: ['count==300'],
                'http_reqs{{id:299}}': ['count==1'],
                // Without samples this would be 0.
                'http_req_duration{{id:299}}': ['max>0'],
                'http_reqs{{method:GET}}': ['count==300'],
            }},
        }};
        export default function () {{
            http.get('http://{target}/', {{ tags: {{ id: String(__ITER) }} }});
        }}
        "#
    );
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("out.csv");
    let json = dir.path().join("out.json");
    for out in [
        vec![],
        vec![format!("--out=json={}", json.display())],
        vec![format!("--out=csv={}", csv.display())],
    ] {
        let (output, stderr) = run(dir.path(), &source, &out).await;
        assert!(output.status.success(), "{out:?}: {stderr}");
        let limited = out.iter().any(|arg| arg.contains("csv"));
        assert_eq!(stderr.contains("k6rs_overflow"), limited, "{stderr}");
    }

    let csv = std::fs::read_to_string(csv).unwrap();
    let rows: Vec<_> = csv
        .lines()
        .filter(|line| line.starts_with("http_reqs,"))
        .collect();
    assert!(rows.len() < 300, "{}", rows.len());
    assert!(rows.iter().any(|row| row.contains("k6rs_overflow=true")));
    // Columns: name, timestamp, type, "count,rate", tags. The total has no tags.
    let count = |row: &str| -> u64 {
        row.split('"')
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    let (total, series): (Vec<&str>, Vec<&str>) = rows.iter().partition(|row| !row.contains('='));
    assert_eq!(total.iter().map(|row| count(row)).sum::<u64>(), 300);
    assert_eq!(series.iter().map(|row| count(row)).sum::<u64>(), 300);
}
