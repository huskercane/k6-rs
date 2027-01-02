//! Runs the binary with a low limit on open files.
#![cfg(unix)]
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::timeout;

/// More than the soft limit below, and few enough for this process to accept under the
/// default limit of macOS, which is 256.
const VUS: usize = 120;

/// Runs `script` in a shell that first runs `limit`. Returns standard error.
async fn run(limit: &str, script: &str, args: &[&str]) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("script.js");
    std::fs::write(&path, script).unwrap();
    let run = Command::new("sh")
        .arg("-c")
        .arg(format!("{limit} && exec \"$@\""))
        .args(["sh", env!("CARGO_BIN_EXE_k6-rs"), "run"])
        .args(args)
        .arg(&path)
        .kill_on_drop(true)
        .output();
    let output = timeout(Duration::from_secs(60), run)
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.success(), text)
}

#[tokio::test]
async fn vus_can_hold_more_connections_than_the_soft_limit() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        // No response is sent until every VU has its connection open.
        let (open, _) = watch::channel(0);
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            open.send_modify(|n| *n += 1);
            let mut all_open = open.subscribe();
            tokio::spawn(async move {
                let mut request = [0; 1024];
                let _ = socket.read(&mut request).await;
                let _ = all_open.wait_for(|n| *n >= VUS).await;
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
                let _ = socket.read(&mut request).await;
            });
        }
    });
    let script = format!(
        "import http from 'k6/http';
         export const options = {{
             vus: {VUS}, iterations: {VUS}, thresholds: {{ http_req_failed: ['rate==0'] }},
         }};
         export default function () {{ http.get('{url}', {{ timeout: '20s' }}); }}"
    );
    let (passed, stderr) = run("ulimit -Sn 100", &script, &[]).await;
    server.abort();
    assert!(passed, "{stderr}");
    assert!(!stderr.contains("can open only"), "{stderr}");
}

#[tokio::test]
async fn warns_when_the_hard_limit_is_too_low() {
    let script = "export default function () {}";
    let warning = "can open only 200 files";
    let (passed, stderr) = run("ulimit -n 200", script, &["-u", "101", "-i", "101"]).await;
    assert!(passed && stderr.contains(warning), "{stderr}");
    let (passed, stderr) = run("ulimit -n 200", script, &["-u", "100", "-i", "100"]).await;
    assert!(passed && !stderr.contains(warning), "{stderr}");
}
