//! `http.batch` concurrency through the real binary, measured on the server as
//! requests in flight. The server holds every response until the expected peak is
//! reached, so a lower peak cannot pass by chance of timing.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

/// Upper bound for reaching the peak. Only a failing test waits this long.
const PEAK_TIMEOUT: Duration = Duration::from_secs(5);
/// Extra hold at the peak, giving a request above the limit time to show up.
const OVERSHOOT_WINDOW: Duration = Duration::from_millis(200);

#[derive(Default)]
struct State {
    active: usize,
    active_by_host: HashMap<String, usize>,
    peak: usize,
    peak_by_host: HashMap<String, usize>,
    arrivals: Vec<String>,
}

struct Expect {
    options: &'static str,
    body: &'static str,
    /// Peak at which the server starts to respond. None never responds.
    release_at: Option<usize>,
}

struct Observed {
    peak: usize,
    host_a: usize,
    host_b: usize,
    /// Request paths in order of arrival.
    arrivals: Vec<String>,
    stdout: String,
}

async fn handle(
    socket: TcpStream,
    state: Arc<Mutex<State>>,
    release_at: Option<usize>,
    gate: watch::Sender<bool>,
) {
    let mut socket = BufReader::new(socket);
    let (mut path, mut host) = (String::new(), String::new());
    let mut line = String::new();
    loop {
        line.clear();
        if socket.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
        if path.is_empty() {
            path = line.split_whitespace().nth(1).unwrap().to_owned();
        } else if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("host")
        {
            host = value.trim().to_owned();
        }
    }
    let peaked = {
        let mut s = state.lock().unwrap();
        s.arrivals.push(path.clone());
        s.active += 1;
        s.peak = s.peak.max(s.active);
        let on_host = s.active_by_host.entry(host.clone()).or_default();
        *on_host += 1;
        let on_host = *on_host;
        let host_peak = s.peak_by_host.entry(host.clone()).or_default();
        *host_peak = on_host.max(*host_peak);
        release_at.is_some_and(|n| s.active >= n)
    };
    if peaked {
        sleep(OVERSHOOT_WINDOW).await;
        gate.send_replace(true);
    }
    let mut opened = gate.subscribe();
    if release_at.is_some() {
        // On timeout respond anyway, so the test reports the peak it did reach.
        let _ = timeout(PEAK_TIMEOUT, opened.wait_for(|open| *open)).await;
        gate.send_replace(true);
    } else {
        // Wait for the client to hang up.
        let _ = socket.read(&mut [0]).await;
    }
    {
        let mut s = state.lock().unwrap();
        s.active -= 1;
        *s.active_by_host.get_mut(&host).unwrap() -= 1;
    }
    let response = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{path}",
        path.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
}

/// Run `expect.body` as the default function.
async fn observe(expect: Expect) -> Observed {
    observe_with("hyper", expect).await
}

async fn observe_with(client: &str, expect: Expect) -> Observed {
    let code = format!("export default function() {{ {} }}", expect.body);
    let args = &["--no-summary"];
    observe_script(client, expect.options, &code, args, expect.release_at).await
}

/// Run a script with URL prefixes `a` and `b` for two hosts on one server.
async fn observe_script(
    client: &str,
    options: &str,
    code: &str,
    args: &[&str],
    release_at: Option<usize>,
) -> Observed {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("test.js");
    std::fs::write(
        &script,
        format!(
            "import http from 'k6/http';
import {{ sleep }} from 'k6';
const a = 'http://a.test:{port}/', b = 'http://b.test:{port}/';
export const options = {{ hosts: {{'a.test': '127.0.0.1', 'b.test': '127.0.0.1'}}, {options} }};
{code}"
        ),
    )
    .unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_k6-rs"));
    cmd.env("K6RS_HTTP_CLIENT", client)
        .env("NO_PROXY", "*")
        .arg("run")
        .args(args)
        .arg(&script)
        .kill_on_drop(true);
    let state = Arc::new(Mutex::new(State::default()));
    let gate = watch::Sender::new(false);
    let mut sockets = JoinSet::new();
    let mut output = std::pin::pin!(cmd.output());
    let result = timeout(Duration::from_secs(30), async {
        loop {
            tokio::select! {
                result = &mut output => break result.unwrap(),
                accepted = listener.accept() => {
                    let socket = accepted.unwrap().0;
                    sockets.spawn(handle(socket, state.clone(), release_at, gate.clone()));
                }
            }
        }
    })
    .await
    .expect("CLI did not finish");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    sockets.join_all().await;
    let state = std::mem::take(&mut *state.lock().unwrap());
    let host = |name: &str| {
        let peak = state.peak_by_host.get(&format!("{name}.test:{port}"));
        peak.copied().unwrap_or(0)
    };
    Observed {
        peak: state.peak,
        host_a: host("a"),
        host_b: host("b"),
        arrivals: state.arrivals,
        stdout: String::from_utf8(result.stdout).unwrap(),
    }
}

#[tokio::test]
async fn one_vu_runs_six_requests_at_once_by_default() {
    let seen = observe(Expect {
        options: "vus: 1, iterations: 1",
        body: "const r = http.batch([0, 1, 2, 3, 4, 5].map(i => a + i));
               http.get(a + 'done' + r.map(x => x.body).join(''));",
        release_at: Some(6),
    })
    .await;
    assert_eq!(seen.peak, 6);
    // The bodies echo each path, so this also proves responses keep input order.
    assert_eq!(seen.arrivals.last().unwrap(), "/done/0/1/2/3/4/5");
}

#[tokio::test]
async fn every_vu_gets_its_own_batch_limit() {
    let seen = observe(Expect {
        options: "scenarios: { s: { executor: 'per-vu-iterations', vus: 3, iterations: 1 } }",
        body: "http.batch(Array(8).fill(a));",
        release_at: Some(18),
    })
    .await;
    assert_eq!(seen.peak, 18);
    assert_eq!(seen.arrivals.len(), 24);
}

#[tokio::test]
async fn outstanding_async_requests_do_not_throttle_a_batch() {
    // Two async requests use up the run-wide budget of a single VU.
    let seen = observe(Expect {
        options: "vus: 1, iterations: 1",
        body: "http.asyncRequest('GET', b); http.asyncRequest('GET', b);
               http.batch(Array(6).fill(a));",
        release_at: Some(8),
    })
    .await;
    assert_eq!((seen.peak, seen.host_a, seen.host_b), (8, 6, 2));
}

#[tokio::test]
async fn batch_per_host_limits_one_host() {
    let seen = observe(Expect {
        options: "vus: 1, iterations: 1, batchPerHost: 3",
        body: "http.batch(Array(8).fill(a));",
        release_at: Some(3),
    })
    .await;
    assert_eq!(seen.peak, 3);
    assert_eq!(seen.arrivals.len(), 8);
}

/// Reqwest accepts URLs that `hyper::Uri` rejects, such as a path with a space.
/// They still count toward their host's limit.
#[tokio::test]
async fn batch_per_host_covers_urls_that_only_reqwest_accepts() {
    let seen = observe_with(
        "reqwest",
        Expect {
            options: "vus: 1, iterations: 1, batch: 2, batchPerHost: 1",
            body: "http.batch([a + 'a', a + 'b c']);",
            release_at: Some(1),
        },
    )
    .await;
    assert_eq!(seen.peak, 1);
    assert_eq!(seen.arrivals, ["/a", "/b%20c"]);
}

#[tokio::test]
async fn batch_limits_the_total_across_hosts() {
    let seen = observe(Expect {
        options: "vus: 1, iterations: 1, batch: 5",
        body: "http.batch([a, b, a, b, a, b, a, b, a, b]);",
        release_at: Some(5),
    })
    .await;
    assert_eq!(seen.peak, 5);
    assert_eq!(seen.arrivals.len(), 10);
}

#[tokio::test]
async fn a_saturated_host_does_not_block_another() {
    // Nothing is released until b arrives behind four requests for a.
    let seen = observe(Expect {
        options: "vus: 1, iterations: 1, batchPerHost: 1",
        body: "http.batch([a, a, a, a, b]);",
        release_at: Some(2),
    })
    .await;
    assert_eq!((seen.peak, seen.host_a, seen.host_b), (2, 1, 1));
    assert_eq!(seen.arrivals.len(), 5);
}

#[tokio::test]
async fn zero_limits_finish_the_batch() {
    for (options, peak) in [
        // No per-host limit, as in k6.
        ("batchPerHost: 0", 8),
        // k6 hangs here. Run one request at a time instead.
        ("batch: 0", 1),
        ("batch: 0, batchPerHost: 0", 1),
    ] {
        let options: &'static str = format!("vus: 1, iterations: 1, {options}").leak();
        let seen = observe(Expect {
            options,
            body: "http.batch(Array(8).fill(a));",
            release_at: Some(peak),
        })
        .await;
        assert_eq!(seen.peak, peak, "{options}");
        assert_eq!(seen.arrivals.len(), 8, "{options}");
    }
}

#[tokio::test]
async fn hard_stop_drops_running_and_waiting_batch_requests() {
    let seen = observe(Expect {
        options: "scenarios: { s: { executor: 'constant-vus', vus: 1, duration: '500ms', gracefulStop: '100ms' } },
                  batch: 3, batchPerHost: 2",
        body: "http.batch(Array(8).fill(a));",
        release_at: None,
    })
    .await;
    // The two sent requests are dropped and the other six never start.
    assert_eq!(seen.arrivals.len(), 2);
}

/// Hooks run outside the VU pool, on their own HTTP binding. With the REST server
/// enabled, setup and teardown take yet another path.
#[tokio::test]
async fn hooks_send_requests_and_follow_the_batch_limits() {
    const REST: &[&str] = &["--no-summary", "--address", "127.0.0.1:0"];
    for (hook, args) in [
        ("setup", &["--no-summary"][..]),
        ("teardown", &["--no-summary"]),
        ("handleSummary", &[]),
        ("setup", REST),
        ("teardown", REST),
    ] {
        for (options, urls, peak) in [
            ("batchPerHost: 3", "a + i", 3),
            ("batch: 5", "(i % 2 ? a : b) + i", 5),
        ] {
            let case = format!("{hook} {args:?} {options}");
            let seen = observe_script(
                "hyper",
                &format!("vus: 1, iterations: 1, {options}"),
                &format!(
                    "export default function() {{}}
                     export function {hook}() {{
                         sleep(0.01);
                         const r = http.batch([0, 1, 2, 3, 4, 5, 6, 7].map(i => {urls}));
                         http.get(a + 'done' + r.map(x => x.body).join(''));
                         return {{}};
                     }}"
                ),
                args,
                Some(peak),
            )
            .await;
            assert_eq!(seen.peak, peak, "{case}");
            assert_eq!(seen.arrivals.len(), 9, "{case}");
            let last = seen.arrivals.last().unwrap();
            assert_eq!(last, "/done/0/1/2/3/4/5/6/7", "{case}");
        }
    }
}

/// As in k6, requests made while reporting are not part of the measured run.
#[tokio::test]
async fn async_handle_summary_prints_its_result_without_adding_samples() {
    let dir = tempfile::tempdir().unwrap();
    let samples = dir.path().join("samples.json");
    let seen = observe_script(
        "hyper",
        "vus: 1, iterations: 1",
        "export function setup() { http.get(a + 'setup'); }
         export default function() { http.get(a + 'vu'); }
         export function teardown() { http.get(a + 'teardown'); }
         export async function handleSummary(data) {
             const r = await http.asyncRequest('GET', a + 'summary');
             const count = data.metrics.http_reqs.values.count;
             return { stdout: `status=${r.status} count=${count}` };
         }",
        &["--out", &format!("json={}", samples.display())],
        Some(1),
    )
    .await;
    assert_eq!(seen.arrivals, ["/setup", "/vu", "/teardown", "/summary"]);
    assert!(
        seen.stdout.contains("status=200 count=3"),
        "{}",
        seen.stdout
    );
    let samples = std::fs::read_to_string(samples).unwrap();
    let requests = samples
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|line| line["type"] == "Point" && line["metric"] == "http_reqs")
        .count();
    assert_eq!(requests, 3);
}
