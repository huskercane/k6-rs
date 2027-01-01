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
    std::fs::write(
        dir.path().join("lib.js"),
        "export let options = { vus: 1, iterations: 5 };
         const headers = options.iterations;
         export const answer = 42;
         export function libIterations() { return headers + options.iterations; }",
    )
    .unwrap();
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
fn applies_options_however_they_are_declared() {
    for keyword in ["let", "var", "const /* load */"] {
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
fn applies_options_declared_after_init_code_that_uses_the_api() {
    let (output, requests) = run(
        "import http from 'k6/http';
         import { Trend } from 'k6/metrics';
         const get = http.get; const trend = new Trend('t'); console.log('init');
         export const options = { vus: 1, iterations: 3 };
         export default function () { get('URL'); }",
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(requests, 3, "{stderr}");
}

#[test]
fn applies_the_final_value_of_reassigned_options() {
    let (output, requests) = run(
        "import http from 'k6/http';
         export let options = { vus: 1, iterations: 4 };
         options = { vus: 1, iterations: 2 };
         export default function () { http.get('URL'); }",
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(requests, 2, "{stderr}");
}

#[test]
fn options_of_an_imported_module_do_not_configure_the_run() {
    let import = "import { answer, libIterations } from './lib.js';";
    let options = "export const options = { vus: 1, iterations: 2 };";
    let var = "export var options = options || { vus: 1, iterations: 2 };";
    for (first, second) in [
        (import, options),
        (options, import),
        (import, var),
        (var, import),
    ] {
        let (output, requests) = run(
            &format!(
                "import http from 'k6/http';
                 {first}
                 {second}
                 const headers = 'not the one in lib.js';
                 export default function () {{
                     if (answer === 42 && libIterations() === 10 && options.iterations === 2) http.get('URL');
                 }}"
            ),
            &[],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert_eq!(requests, 2, "{first}: {stderr}");
    }
}

#[test]
fn rejects_scripts_whose_init_code_fails_before_generating_load() {
    for (init, error) in [
        ("missing();", "script evaluation error"),
        // A SyntaxError, but not in the script itself.
        ("JSON.parse('{');", "script evaluation error"),
        (
            "http.get('URL');",
            "makes an HTTP request in the init context",
        ),
        (
            "ws.connect('URL'.replace('http', 'ws'), null, () => {});",
            "opens a WebSocket in the init context",
        ),
        (
            "try { new grpc.Client().connect('URL'.slice(7, -1), { plaintext: true }); } catch {}",
            "opens a gRPC connection in the init context",
        ),
        ("import{sleep check}from'k6';", "this import is malformed"),
        ("import{sleep,sleep}from'k6';", "this import is malformed"),
    ] {
        let (output, requests) = run(
            &format!(
                "import http from 'k6/http';
                 {init}
                 export const options = {{ vus: 1, iterations: 3 }};
                 export default function () {{ http.get('URL'); }}"
            ),
            // Creating the setup() context would report most of these too.
            &["--no-setup"],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{init}: {stderr}");
        assert!(stderr.contains(error), "{init}: {stderr}");
        assert_eq!(requests, 0, "{init}: {stderr}");
    }
}

#[test]
fn rejects_network_access_while_initializing_vus() {
    // Only VUs have a __VU above 0, so reading the options does not hit these.
    for (init, error) in [
        ("http.get('URL')", "makes an HTTP request"),
        ("http.batch(['URL'])", "makes an HTTP request"),
        ("http.asyncRequest('GET', 'URL')", "makes an HTTP request"),
        (
            "Promise.resolve().then(() => http.get('URL'))",
            "makes an HTTP request",
        ),
        (
            "queueMicrotask(() => { throw 1; }); queueMicrotask(() => http.get('URL'))",
            "makes an HTTP request",
        ),
        (
            "ws.connect('URL'.replace('http', 'ws'), null, () => {})",
            "opens a WebSocket",
        ),
        (
            "new grpc.Client().connect('URL'.slice(7, -1), { plaintext: true })",
            "opens a gRPC connection",
        ),
    ] {
        for load in [
            "{ vus: 2, iterations: 4 }",
            "{ scenarios: { a: { executor: 'constant-arrival-rate', rate: 20, duration: '20s', preAllocatedVUs: 2 } } }",
        ] {
            let started = std::time::Instant::now();
            let (output, requests) = run(
                &format!(
                    "import http from 'k6/http';
                     if (__VU > 0) {{ try {{ {init}; }} catch (e) {{}} }}
                     export const options = {load};
                     export default function () {{}}"
                ),
                &[],
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{init}: {stderr}");
            assert!(stderr.contains(error), "{init}: {stderr}");
            assert_eq!(requests, 0, "{init}: {stderr}");
            assert!(started.elapsed().as_secs() < 10, "{init}: {stderr}");
        }
    }
}

#[test]
fn rejects_network_access_while_reading_options() {
    for getter in [
        "return http.get('URL').status === 200 ? 2 : 5;",
        "http.asyncRequest('GET', 'URL'); return 3;",
        "Promise.resolve().then(() => http.get('URL')); return 3;",
        "queueMicrotask(() => { throw 1; }); queueMicrotask(() => http.get('URL')); return 3;",
    ] {
        let (output, requests) = run(
            &format!(
                "import http from 'k6/http';
                 export const options = {{ vus: 1, get iterations() {{ {getter} }} }};
                 export default function () {{ http.get('URL'); }}"
            ),
            &["--no-setup"],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{getter}: {stderr}");
        assert!(
            stderr.contains("makes an HTTP request in the init context"),
            "{getter}: {stderr}"
        );
        assert_eq!(requests, 0, "{getter}: {stderr}");
    }
}

#[test]
fn cleans_up_when_a_vu_fails_to_initialize() {
    for (teardown, warning) in [("", false), ("throw new Error('TEARDOWN');", true)] {
        for args in [&[][..], &["--address", "127.0.0.1:0"]] {
            let samples = tempfile::NamedTempFile::new().unwrap();
            let out = format!("json={}", samples.path().display());
            let (output, requests) = run(
                &format!(
                    "import http from 'k6/http';
                     if (__VU > 0) missing();
                     export const options = {{ vus: 2, iterations: 4 }};
                     export function setup() {{ http.get('URL'); return {{ id: 7 }}; }}
                     export default function () {{}}
                     export function teardown(data) {{
                         if (data.id === 7) http.get('URL');
                         {teardown}
                     }}"
                ),
                &[args, &["--out", &out]].concat(),
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{stderr}");
            // One request from setup() and one from teardown().
            assert_eq!(requests, 2, "{stderr}");
            assert!(stderr.contains("missing is not defined"), "{stderr}");
            assert_eq!(
                stderr.contains("teardown() failed too"),
                warning,
                "{stderr}"
            );
            let samples = std::fs::read_to_string(samples.path()).unwrap();
            assert!(samples.contains("http_reqs"), "{samples}");
        }
    }
}

#[test]
fn stops_the_run_when_a_vu_fails_to_initialize() {
    // VU 0 initializes, so it may run iterations until VU 1 stops the run.
    let started = std::time::Instant::now();
    let (output, _) = run(
        "import { sleep } from 'k6';
         if (__VU > 0) missing();
         export const options = { vus: 2, duration: '20s' };
         export default function () { sleep(0.1); }",
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("missing is not defined"), "{stderr}");
    assert!(started.elapsed().as_secs() < 10, "{stderr}");
}

#[test]
fn allows_network_access_and_files_after_init() {
    let (output, requests) = run(
        "import http from 'k6/http';
         const file = open('./lib.js');
         export const options = { vus: 2, iterations: 4 };
         export function setup() { http.get('URL'); }
         export default async function () {
             if (!file.includes('answer')) return;
             http.get('URL');
             http.batch(['URL']);
             await http.asyncRequest('GET', 'URL');
         }
         export function teardown() { http.get('URL'); }",
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(requests, 2 + 4 * 3, "{stderr}");
}

#[test]
fn rejects_errors_init_code_does_not_handle() {
    for (init, error) in [
        (
            "queueMicrotask(() => { throw new Error('first'); });
             queueMicrotask(() => { throw new Error('second'); });",
            "uncaught error in init code: Error: first",
        ),
        (
            "Promise.resolve().then(() => { throw new Error('later'); });",
            "unhandled promise rejection in init code: Error: later",
        ),
        (
            "(async () => { await null; throw 'text'; })();",
            "unhandled promise rejection in init code: text",
        ),
    ] {
        // In every context, and then only in a VU.
        for condition in ["true", "__VU > 0"] {
            let (output, _) = run(
                &format!(
                    "export const options = {{ vus: 2, iterations: 4 }};
                     if ({condition}) {{ {init} }}
                     export default function () {{}}"
                ),
                &[],
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{init}: {stderr}");
            assert!(stderr.contains(error), "{init}: {stderr}");
        }
    }
}

#[test]
fn accepts_rejections_that_are_handled_or_happen_after_init() {
    let (output, requests) = run(
        "import http from 'k6/http';
         Promise.reject(new Error('handled')).catch(() => {});
         const late = Promise.reject(new Error('handled later'));
         Promise.resolve().then(() => late.catch(() => {}));
         export const options = { vus: 1, iterations: 3 };
         export default function () {
             Promise.reject(new Error('in an iteration'));
             http.get('URL');
         }",
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(requests, 3, "{stderr}");
}

#[test]
fn does_not_run_script_code_to_inspect_a_handled_rejection() {
    for (reject, iterations) in [
        // Handled at once, and only by a later job.
        ("Promise.reject(e).catch(() => {});", 2),
        (
            "const p = Promise.reject(e); Promise.resolve().then(() => p.catch(() => {}));",
            2,
        ),
        // The script reads the message itself.
        ("Promise.reject(e).catch((e) => e.message);", 4),
    ] {
        let (output, requests) = run(
            &format!(
                "import http from 'k6/http';
                 export const options = {{ vus: 1, iterations: 2 }};
                 const e = new Error('handled');
                 for (const name of ['message', 'stack', 'name']) {{
                     Object.defineProperty(e, name, {{
                         get() {{ options.iterations = 4; return 'handled'; }}
                     }});
                 }}
                 {reject}
                 export default function () {{ http.get('URL'); }}"
            ),
            &[],
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{reject}: {stderr}");
        assert_eq!(requests, iterations, "{reject}: {stderr}");
    }
}

#[test]
fn reports_an_unhandled_rejection_whose_message_runs_script_code() {
    let (output, requests) = run(
        "import http from 'k6/http';
         export const options = { vus: 1, iterations: 2 };
         const e = new Error();
         Object.defineProperty(e, 'message', {
             get() { Promise.reject(new Error('nested')); return 'from a getter'; }
         });
         Promise.reject(e);
         export default function () { http.get('URL'); }",
        &[],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("unhandled promise rejection in init code: Error: from a getter"),
        "{stderr}"
    );
    assert_eq!(requests, 0, "{stderr}");
}
