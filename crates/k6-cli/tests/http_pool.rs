//! Exercise the CLI's real coroutine runtimes. Record complete requests by
//! connection independently of the client's success/failure metrics.
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

async fn serve(socket: TcpStream, after_upload: Arc<Notify>) -> Vec<String> {
    let mut socket = BufReader::new(socket);
    let mut arrivals = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        if socket.read_line(&mut line).await.unwrap() == 0 {
            return arrivals;
        }
        let path = line.split_whitespace().nth(1).unwrap().to_owned();
        let mut id = None;
        loop {
            line.clear();
            assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("x-id")
            {
                id = Some(value.trim().to_owned());
            }
        }
        if let Some(port) = path.strip_prefix("/redirect/") {
            let port = port.parse::<u16>().unwrap();
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/\r\nContent-Length: 0\r\n\r\n"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            arrivals.push(path);
            continue;
        }
        if path == "/write" {
            // The server accepted the entire POST but lost its response.
            let mut body = [0; 5];
            socket.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"write");
            arrivals.push(path);
            return arrivals;
        }
        arrivals.push(id.unwrap_or_else(|| path.clone()));
        if path == "/lost-always" || (path == "/lost-on-reuse" && arrivals.len() > 1) {
            return arrivals;
        }
        if path == "/after" {
            after_upload.notify_one();
        }
        if path.starts_with("/batch/") {
            sleep(Duration::from_millis(1)).await;
        }
        if path == "/hang" {
            // Never respond. The VU's shutdown must close the socket.
            let mut byte = [0];
            assert_eq!(socket.read(&mut byte).await.unwrap(), 0);
            return arrivals;
        }
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        if path == "/upload" {
            // Keep the socket open without reading the rest of the upload.
            timeout(Duration::from_secs(4), after_upload.notified())
                .await
                .expect("next GET blocked behind an incomplete upload");
            return arrivals;
        }
        if path == "/idle" {
            sleep(Duration::from_millis(10)).await;
            return arrivals;
        }
    }
}

async fn run(source: &str, requests: usize, errors: usize) -> Vec<Vec<String>> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("test.js");
    let summary = dir.path().join("summary.json");
    let addr = listener.local_addr().unwrap();
    std::fs::write(
        &script,
        format!("import http from 'k6/http';\nimport {{sleep}} from 'k6';\nconst base = 'http://{addr}';\n{source}"),
    )
    .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_k6-rs"));
    cmd.env("K6RS_HTTP_CLIENT", "hyper")
        .env("NO_PROXY", "*")
        .args(["run", "--no-summary", "--summary-export"])
        .arg(&summary)
        .arg(&script)
        .kill_on_drop(true);
    let mut sockets = JoinSet::new();
    let after_upload = Arc::new(Notify::new());
    let mut output = std::pin::pin!(cmd.output());
    let result = timeout(Duration::from_secs(60), async {
        loop {
            tokio::select! {
                result = &mut output => break result.unwrap(),
                accepted = listener.accept() => {
                    sockets.spawn(serve(accepted.unwrap().0, after_upload.clone()));
                }
            }
        }
    })
    .await
    .expect("CLI failed to shut down");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut connections = sockets.join_all().await;
    connections.sort();
    let report: Value = serde_json::from_slice(&std::fs::read(summary).unwrap()).unwrap();
    let metrics = &report["metrics"];
    assert_eq!(metrics["http_reqs"]["values"]["count"], requests as f64);
    assert_eq!(
        metrics["http_req_failed"]["values"]["rate"],
        errors as f64 / requests as f64
    );
    connections
}

async fn sequential() {
    let connections = run(
        r#"
export const options = { scenarios: {
    first: { executor: 'per-vu-iterations', vus: 1, iterations: 1 },
    second: { executor: 'per-vu-iterations', vus: 1, iterations: 1, startTime: '300ms' }
} };
export default function() { http.get(base + '/get'); }
"#,
        2,
        0,
    )
    .await;
    assert_eq!(connections, [["/get"], ["/get"]]);
}

#[tokio::test]
async fn later_scenario_cannot_borrow_a_finished_runtime_connection() {
    sequential().await;
}

#[tokio::test]
async fn overlapping_scenarios_and_staggered_vus_keep_their_own_connections() {
    let connections = run(r#"
export const options = { scenarios: {
    long: { executor: 'per-vu-iterations', vus: 2, iterations: 1, exec: 'long' },
    short: { executor: 'per-vu-iterations', vus: 1, iterations: 1, startTime: '100ms', exec: 'short' }
} };
export function long() {
    const url = base + '/long/' + __VU;
    http.get(url);
    sleep(0.25 + __VU * 0.1);
    http.get(url);
}
export function short() { http.get(base + '/short'); }
"#, 5, 0).await;
    assert_eq!(connections.len(), 3);
    assert_eq!(connections[2], ["/short"]);
    assert_ne!(connections[0], connections[1]);
    for pair in &connections[..2] {
        assert_eq!(pair.len(), 2);
        assert_eq!(pair[0], pair[1]);
    }
}

#[tokio::test]
async fn connection_reuse_respects_iteration_and_request_boundaries() {
    for (option, count) in [
        ("", 1),
        ("noVUConnectionReuse: true,", 2),
        ("noConnectionReuse: true,", 4),
    ] {
        let connections = run(
            &format!(
                r#"
export const options = {{ {option} iterations: 2, vus: 1 }};
export default function() {{ http.get(base + '/a'); http.get(base + '/b'); }}
"#
            ),
            4,
            0,
        )
        .await;
        assert_eq!(connections.len(), count, "{option}");
        assert_eq!(connections.iter().map(Vec::len).sum::<usize>(), 4);
        if count == 2 {
            assert_eq!(connections, [["/a", "/b"], ["/a", "/b"]]);
        }
    }
}

#[tokio::test]
async fn five_rotating_hosts_reuse_their_connections_with_default_limits() {
    let connections = run(
        r#"
const names = ['a.test', 'b.test', 'c.test', 'd.test', 'e.test'];
const hosts = Object.fromEntries(names.map(name => [name, '127.0.0.1']));
export const options = { hosts, iterations: 20, vus: 1 };
export default function() {
    for (const name of names) http.get(base.replace('127.0.0.1', name) + '/' + name);
}
"#,
        100,
        0,
    )
    .await;
    assert_eq!(connections.len(), 5);
    for requests in connections {
        assert_eq!(requests.len(), 20);
        assert!(requests.iter().all(|path| path == &requests[0]));
    }
}

#[tokio::test]
async fn repeated_six_request_batches_keep_at_most_six_sockets_per_vu() {
    let connections = run(
        r#"
export const options = { scenarios: {
    batch: { executor: 'per-vu-iterations', vus: 10, iterations: 20 }
} };
export default function() {
    http.batch(Array(6).fill(base + '/batch/' + __VU));
}
"#,
        1200,
        0,
    )
    .await;
    let mut by_vu = std::collections::HashMap::new();
    for requests in connections {
        assert!(requests.iter().all(|path| path == &requests[0]));
        let entry = by_vu.entry(requests[0].clone()).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += requests.len();
    }
    assert_eq!(by_vu.len(), 10);
    for (sockets, requests) in by_vu.values() {
        assert!(*sockets <= 6, "opened {sockets} sockets");
        assert_eq!(*requests, 120);
    }
}

#[tokio::test]
async fn idle_pool_honors_script_limits() {
    for (option, expected) in [
        ("batch: 1", 6),
        ("batch: 0", 2),
        ("batchPerHost: 0", 2),
        ("batch: null, batchPerHost: null", 2),
    ] {
        let connections = run(
            &format!(
                r#"
export const options = {{ {option}, iterations: 3, vus: 1, hosts: {{'other.test': '127.0.0.1'}} }};
export default function() {{
    http.get(base);
    http.get(base.replace('127.0.0.1', 'other.test'));
}}
"#
            ),
            6,
            0,
        )
        .await;
        assert_eq!(connections.len(), expected, "{option}");
    }
}

#[tokio::test]
async fn redirected_cookie_options_and_headers_obey_the_same_hostname_boundary() {
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = target.local_addr().unwrap().port();
    let source = r#"
export const options = { iterations: 1, hosts: {'other.test': '127.0.0.1'} };
export default function() {
    for (const origin of [base, base.replace('127.0.0.1', 'other.test')]) {
        const url = origin + '/redirect/PORT';
        http.get(url, {headers: {Authorization: 'test', Cookie: 'id=header'}});
        http.get(url, {headers: {Authorization: 'test'}, cookies: {id: 'option'}});
    }
}
"#
    .replace("PORT", &port.to_string());
    let observe = async {
        for expected in [Some("id=header"), Some("id=option"), None, None] {
            let (socket, _) = target.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            let mut auth = None;
            let mut cookie = None;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("authorization") {
                        auth = Some(value.trim().to_owned());
                    } else if name.eq_ignore_ascii_case("cookie") {
                        cookie = Some(value.trim().to_owned());
                    }
                }
            }
            assert_eq!(auth.as_deref(), expected.map(|_| "test"));
            assert_eq!(cookie.as_deref(), expected);
            reader
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        }
    };
    // Four calls, each with a redirect hop.
    let (_, ()) = tokio::join!(run(&source, 8, 0), async {
        timeout(Duration::from_secs(10), observe).await.unwrap();
    });
}

#[tokio::test]
async fn early_response_to_a_blocked_upload_does_not_stall_the_next_get() {
    let connections = run(
        r#"
export const options = { iterations: 1, vus: 1 };
export default function() {
    http.post(base + '/upload', 'x'.repeat(8 * 1024 * 1024));
    http.get(base + '/after');
}
"#,
        2,
        0,
    )
    .await;
    assert_eq!(connections, [["/after"], ["/upload"]]);
}

#[tokio::test]
async fn retries_a_failed_reused_get_once_on_a_fresh_socket() {
    let connections = run(
        r#"
export const options = { iterations: 1, vus: 1 };
export default function() {
    http.get(base + '/ready');
    http.get(base + '/lost-on-reuse');
    http.get(base + '/lost-always');
}
"#,
        3,
        1,
    )
    .await;
    assert_eq!(
        connections,
        [
            vec!["/lost-always"],
            vec!["/lost-on-reuse", "/lost-always"],
            vec!["/ready", "/lost-on-reuse"],
        ]
    );
}

#[tokio::test]
async fn shutdown_closes_a_pooled_connection_with_an_inflight_request() {
    let connections = timeout(
        Duration::from_secs(5),
        run(
            r#"
export const options = { scenarios: {
    load: { executor: 'constant-vus', vus: 1, duration: '500ms', gracefulStop: '100ms' }
} };
export default function() {
    http.get(base + '/ready');
    http.get(base + '/hang');
}
"#,
            1,
            0,
        ),
    )
    .await
    .expect("shutdown must precede the HTTP timeout");
    // Only the completed request produces a sample. Both reached the server.
    assert_eq!(connections, [["/ready", "/hang"]]);
}

#[tokio::test]
async fn replaces_idle_closed_connection_without_replaying_an_ambiguous_post() {
    let connections = run(
        r#"
export const options = { iterations: 1, vus: 1 };
export default function() {
    http.get(base + '/idle');
    sleep(0.15);
    http.get(base + '/ready');
    http.post(base + '/write', 'write');
    http.get(base + '/after');
}
"#,
        4,
        1,
    )
    .await;
    assert_eq!(
        connections,
        [vec!["/after"], vec!["/idle"], vec!["/ready", "/write"]]
    );
}

#[tokio::test]
#[ignore = "issue #20 acceptance run, use --release"]
async fn pool_acceptance() {
    for _ in 0..100 {
        sequential().await;
    }
    let connections = run(
        r#"
export const options = { scenarios: {
    load: { executor: 'per-vu-iterations', vus: 16, iterations: 6250 }
} };
export default function() {
    http.get(base + '/get', { headers: { 'X-Id': __VU + '-' + __ITER } });
}
"#,
        100_000,
        0,
    )
    .await;
    assert_eq!(connections.len(), 16);
    assert!(connections.iter().all(|c| c.len() == 6250));
    let ids: HashSet<_> = connections.iter().flatten().collect();
    assert_eq!(ids.len(), 100_000);
}
