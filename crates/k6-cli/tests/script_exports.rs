//! The load a script configures must be the load that runs, however its imports and
//! exports are laid out. Counts requests on the server, through the real binary.
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Run `script`, with `URL` replaced by the server's address, and return the number
/// of requests received.
fn run(script: &str, args: &[&str]) -> (Output, usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let mut socket = BufReader::new(socket.unwrap());
            let counter = counter.clone();
            std::thread::spawn(move || {
                let mut line = String::new();
                while socket.read_line(&mut line).unwrap_or(0) > 0 {
                    if line == "\r\n" {
                        counter.fetch_add(1, Ordering::SeqCst);
                        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                        if socket.get_mut().write_all(response).is_err() {
                            return;
                        }
                    }
                    line.clear();
                }
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.js");
    std::fs::write(&path, script.replace("URL", &url)).unwrap();
    std::fs::write(dir.path().join("lib.js"), "export const answer = 42;\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_k6-rs"))
        .args(["run", "--no-summary"])
        .args(args)
        .arg(&path)
        .output()
        .unwrap();
    (output, requests.load(Ordering::SeqCst))
}

#[test]
fn applies_options_that_share_a_line_with_an_import() {
    for script in [
        // The report in #42.
        "import http from 'k6/http'; export const options = { vus: 1, iterations: 3 };
         export default function () { http.get('URL'); }",
        "import http from 'k6/http'; import { sleep } from 'k6'; export const options = { vus: 1, iterations: 3 };
         export default function () { http.get('URL'); }",
        "import{sleep}from\"k6\";import http from\"k6/http\";export const options={vus:1,iterations:3};
         export default function(){http.get(\"URL\")}",
        "import {
           sleep,
         } from 'k6'; export const options = { vus: 1, iterations: 3 };
         import http from 'k6/http'; export default function () { http.get('URL'); }",
        "import { answer } from './lib.js'; export const options = { vus: 1, iterations: 3 };
         import http from 'k6/http';
         export default function () { if (answer === 42) http.get('URL'); }",
    ] {
        let (output, requests) = run(script, &[]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{script}\n{stderr}");
        assert_eq!(requests, 3, "{script}\n{stderr}");
    }
}

#[test]
fn applies_options_exported_with_let_or_var() {
    for keyword in ["let", "var"] {
        let (output, requests) = run(
            &format!(
                "import http from 'k6/http';
                 export {keyword} options = {{ vus: 1, iterations: 3 }};
                 export default function () {{ if (options.vus === 1) http.get('URL'); }}"
            ),
            &[],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(requests, 3, "{keyword}: {stderr}");
    }
}

#[test]
fn rejects_exports_it_cannot_apply_before_generating_load() {
    for script in [
        "import http from 'k6/http';export const options={vus:1,iterations:3};export default function(){http.get('URL')}",
        "import http from 'k6/http';
         const a = 1; export const options = { vus: 1, iterations: 3 };
         export default function () { http.get('URL'); }",
        "import http from 'k6/http';
         const options = { vus: 1, iterations: 3 };
         export { options };
         export default function () { http.get('URL'); }",
    ] {
        // Without --no-setup, creating the setup() context also reports the error.
        for args in [&[][..], &["--no-setup"]] {
            let (output, requests) = run(script, args);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{script}\n{stderr}");
            assert!(stderr.contains("script syntax error at "), "{stderr}");
            assert!(stderr.contains("start on its own line"), "{stderr}");
            assert_eq!(requests, 0, "{script}\n{stderr}");
        }
    }
}

#[test]
fn syntax_error_thrown_by_running_code_is_not_a_script_syntax_error() {
    // `http` does not exist while options are extracted, so init code may throw there.
    let (output, requests) = run(
        "import http from 'k6/http';
         export const options = { vus: 1, iterations: 3 };
         if (typeof http === 'undefined') JSON.parse('{');
         export default function () { http.get('URL'); }",
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(requests, 3, "{stderr}");
}
