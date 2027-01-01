//! Compare what a server received with what the run reported about it.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::Command;

/// Number of requests by (method, status).
type Requests = BTreeMap<(String, String), u64>;

/// How long the server takes to answer `/slow`.
const SLOW: Duration = Duration::from_millis(400);

/// Answer `/redirect` with a 302 to `/final`, `/redirect-slow` with one to
/// `/slow`, and everything else with a 200.
async fn start_server() -> (String, Arc<Mutex<Requests>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let log = Arc::new(Mutex::new(Requests::new()));
    let server_log = log.clone();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let log = server_log.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(socket);
                let mut line = String::new();
                while lines.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let mut words = line.split_whitespace();
                    let method = words.next().unwrap().to_owned();
                    let path = words.next().unwrap().to_owned();
                    while line != "\r\n" {
                        line.clear();
                        lines.read_line(&mut line).await.unwrap();
                    }
                    line.clear();
                    let (status, response) = if path.starts_with("/redirect") {
                        (
                            "302",
                            if path == "/redirect" {
                                "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\n\r\n"
                            } else {
                                "HTTP/1.1 302 Found\r\nLocation: /slow\r\nContent-Length: 0\r\n\r\n"
                            },
                        )
                    } else {
                        ("200", "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    };
                    if path == "/slow" {
                        tokio::time::sleep(SLOW).await;
                    }
                    *log.lock()
                        .unwrap()
                        .entry((method, status.to_owned()))
                        .or_default() += 1;
                    lines.write_all(response.as_bytes()).await.unwrap();
                }
            });
        }
    });
    (url, log)
}

#[tokio::test]
async fn samples_match_the_server_request_log() {
    for client in ["hyper", "reqwest"] {
        let (url, log) = start_server().await;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("test.js");
        let stream = dir.path().join("samples.json");
        std::fs::write(
            &script,
            format!(
                r#"
                import http from 'k6/http';
                export const options = {{
                    vus: 1,
                    iterations: 3,
                    thresholds: {{
                        // Nine on the wire, and three rejected ones, as upstream counts them.
                        http_reqs: ['count==12'],
                        'http_reqs{{method:PROPFIND}}': ['count==3'],
                        'http_reqs{{status:302}}': ['count==3'],
                        // Each hop is judged by its own status.
                        http_req_failed: ['rate==0'],
                    }},
                }};
                export default function () {{
                    http.request('PROPFIND', '{url}/');
                    const r = http.get('{url}/redirect');
                    if (r.status !== 200 || !r.url.endsWith('/final')) throw new Error(r.url);
                    const bad = http.request('NOT VALID', '{url}/', null, {{ responseCallback: null, tags: {{ bad: 'yes' }} }});
                    if (bad.status !== 0 || !bad.error.includes('invalid method')) throw new Error(bad.error);
                }}
                "#
            )
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_k6-rs"))
            .env("K6RS_HTTP_CLIENT", client)
            .env("NO_PROXY", "*")
            .arg("run")
            .arg("--out")
            .arg(format!("json={}", stream.display()))
            .arg(&script)
            .output()
            .await
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{client}: {stderr}");
        assert!(!stderr.contains("errored"), "{client}: {stderr}");

        let mut reported = Requests::new();
        let mut durations = BTreeMap::<String, Vec<f64>>::new();
        for line in std::fs::read_to_string(&stream).unwrap().lines() {
            let event: Value = serde_json::from_str(line).unwrap();
            let tags = &event["data"]["tags"];
            if event["type"] != "Point" || tags["bad"] == "yes" {
                continue;
            }
            let metric = event["metric"].as_str().unwrap();
            if metric == "http_reqs" {
                let tag = |name: &str| tags[name].as_str().unwrap().to_owned();
                *reported.entry((tag("method"), tag("status"))).or_default() += 1;
            } else if metric.starts_with("http_req_") {
                durations
                    .entry(metric.to_owned())
                    .or_default()
                    .push(event["data"]["value"].as_f64().unwrap());
            }
        }
        let received = log.lock().unwrap().clone();
        assert_eq!(received.values().sum::<u64>(), 9);
        assert_eq!(reported, received, "{client}");

        // One VU emits its samples in request order.
        for i in 0..9 {
            let phase = |name: &str| durations[&format!("http_req_{name}")][i];
            let sum = phase("sending") + phase("waiting") + phase("receiving");
            assert!((phase("duration") - sum).abs() < 1e-9, "{client}: {i}");
        }
    }
}

/// Every sample of an exchange carries the time that exchange completed, even
/// though the samples are only recorded once the whole chain is done.
#[tokio::test]
async fn redirect_hops_keep_their_own_timestamps() {
    for client in ["hyper", "reqwest"] {
        let (url, _) = start_server().await;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("test.js");
        let stream = dir.path().join("samples.json");
        std::fs::write(
            &script,
            format!(
                "import http from 'k6/http';
                export const options = {{ vus: 1, iterations: 1 }};
                export default function () {{ http.get('{url}/redirect-slow'); }}"
            ),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_k6-rs"))
            .env("K6RS_HTTP_CLIENT", client)
            .env("NO_PROXY", "*")
            .arg("run")
            .arg("--out")
            .arg(format!("json={}", stream.display()))
            .arg(&script)
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{client}");

        let mut times = BTreeMap::<String, Vec<time::OffsetDateTime>>::new();
        for line in std::fs::read_to_string(&stream).unwrap().lines() {
            let event: Value = serde_json::from_str(line).unwrap();
            let metric = event["metric"].as_str().unwrap();
            if event["type"] == "Point"
                && (metric.starts_with("http_req") || metric.starts_with("data_"))
            {
                let time = time::OffsetDateTime::parse(
                    event["data"]["time"].as_str().unwrap(),
                    &time::format_description::well_known::Rfc3339,
                )
                .unwrap();
                times.entry(metric.to_owned()).or_default().push(time);
            }
        }
        assert_eq!(times.len(), 11, "{client}: {times:?}");
        // One instant per exchange, whatever the metric.
        let hops = &times["http_reqs"];
        assert!(times.values().all(|t| t == hops), "{client}: {times:?}");
        assert!(hops[1] - hops[0] >= SLOW, "{client}: {hops:?}");
    }
}
