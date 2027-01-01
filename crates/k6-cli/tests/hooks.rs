//! setup() and teardown() must stop at their timeout and setup() on Ctrl+C, with the
//! exit codes of k6, whether or not the REST API is enabled.
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Well above the time to start and stop, and well below what the hooks take.
const PROMPT: Duration = Duration::from_secs(8);

struct Finished {
    code: Option<i32>,
    log: String,
    elapsed: Duration,
}

/// A server that accepts connections and never answers.
fn silent_server() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let _open: Vec<TcpStream> = listener.incoming().map_while(Result::ok).collect();
    });
    address
}

/// Run a script with these hooks. See [`run_script`].
fn run(
    options: &str,
    setup: &str,
    vu: &str,
    teardown: &str,
    rest: bool,
    interrupt: bool,
) -> Finished {
    let script = format!(
        "import http from 'k6/http'; import ws from 'k6/ws'; import {{ sleep }} from 'k6';
         import {{ setTimeout }} from 'k6/timers';
         export const options = {{ vus: 1, iterations: 1, {options} }};
         export function setup() {{ {setup} }}
         export default function () {{ console.log('VU_RAN'); {vu} }}
         export function teardown() {{ console.log('TEARDOWN_RAN'); {teardown} }}
         export function handleSummary() {{ console.log('SUMMARY_RAN'); return {{}}; }}"
    );
    run_script(&script, rest, interrupt)
}

/// If `interrupt` is set, send SIGINT once the script prints `READY`. `elapsed` then
/// starts at the signal.
fn run_script(script: &str, rest: bool, interrupt: bool) -> Finished {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.js");
    std::fs::write(&path, script.replace("SILENT", &silent_server())).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_k6-rs"));
    command.arg("run").arg(&path);
    if rest {
        command.args(["--address", "127.0.0.1:0"]);
    }
    // Console messages of these levels all go to stdout or stderr: merge them.
    let (reader, writer) = std::io::pipe().unwrap();
    command.stdout(writer.try_clone().unwrap()).stderr(writer);
    let mut started = Instant::now();
    let mut child = command.stdin(Stdio::null()).spawn().unwrap();
    drop(command); // Closes this process's copies of the writer.

    // Fail instead of hanging if nothing stops the hook.
    let pid = child.id().to_string();
    let (done, watchdog) = std::sync::mpsc::channel::<()>();
    let killer = {
        let pid = pid.clone();
        std::thread::spawn(move || {
            if watchdog.recv_timeout(Duration::from_secs(40)).is_err() {
                let _ = Command::new("kill").args(["-KILL", &pid]).status();
            }
        })
    };
    let mut log = String::new();
    for line in BufReader::new(reader).lines() {
        let line = line.unwrap();
        if interrupt && line.contains("READY") {
            assert!(
                Command::new("kill")
                    .args(["-INT", &pid])
                    .status()
                    .unwrap()
                    .success()
            );
            started = Instant::now();
        }
        log.push_str(&line);
        log.push('\n');
    }
    let code = child.wait().unwrap().code();
    let elapsed = started.elapsed();
    let _ = done.send(());
    killer.join().unwrap();
    Finished { code, log, elapsed }
}

/// Ways to keep a hook busy for longer than the test allows. The script must not be
/// able to catch the interruption and carry on.
const BUSY: [&str; 6] = [
    "sleep(30);",
    "http.get('http://SILENT/');",
    "http.batch(['http://SILENT/', 'http://SILENT/']);",
    "ws.connect('ws://SILENT/', null, () => {});",
    "setTimeout(() => {}, 30000);",
    "const end = Date.now() + 30000; while (Date.now() < end) {}",
];

fn busy(hook: &str) -> String {
    format!(
        "try {{ {hook} }} catch (e) {{ console.log('CAUGHT'); }} finally {{ console.log('CONTINUED'); }}"
    )
}

#[test]
fn setup_timeout_stops_the_run_before_any_vu() {
    for rest in [false, true] {
        for hook in BUSY {
            let run = run("setupTimeout: '500ms'", &busy(hook), "", "", rest, false);
            let log = &run.log;
            assert_eq!(run.code, Some(100), "{hook}: {log}");
            assert!(run.elapsed < PROMPT, "{hook}: {:?}", run.elapsed);
            assert!(log.contains("setup() execution timed out"), "{hook}: {log}");
            for unexpected in ["CAUGHT", "CONTINUED", "VU_RAN", "TEARDOWN_RAN"] {
                assert!(!log.contains(unexpected), "{hook}: {log}");
            }
            assert!(log.contains("SUMMARY_RAN"), "{hook}: {log}");
        }
    }
}

#[test]
fn teardown_timeout_takes_precedence_over_failed_thresholds() {
    for rest in [false, true] {
        for hook in ["sleep(30);", "while (true) {}"] {
            let options = "teardownTimeout: '500ms', thresholds: { iterations: ['count>5'] }";
            let run = run(options, "", "", &busy(hook), rest, false);
            let log = &run.log;
            assert_eq!(run.code, Some(101), "{hook}: {log}");
            assert!(run.elapsed < PROMPT, "{hook}: {:?}", run.elapsed);
            assert!(
                log.contains("teardown() execution timed out"),
                "{hook}: {log}"
            );
            assert!(!log.contains("CONTINUED"), "{hook}: {log}");
            assert!(
                log.contains("VU_RAN") && log.contains("SUMMARY_RAN"),
                "{hook}: {log}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn first_interrupt_stops_setup() {
    for rest in [false, true] {
        for hook in BUSY {
            let run = run(
                "",
                &format!("console.log('READY'); {}", busy(hook)),
                "",
                "",
                rest,
                true,
            );
            let log = &run.log;
            assert_eq!(run.code, Some(105), "{hook}: {log}");
            assert!(run.elapsed < PROMPT, "{hook}: {:?}", run.elapsed);
            for unexpected in ["CAUGHT", "CONTINUED", "VU_RAN", "TEARDOWN_RAN"] {
                assert!(!log.contains(unexpected), "{hook}: {log}");
            }
        }
    }
}

/// As in k6, an interrupted run still cleans up, and does not pass.
#[cfg(unix)]
#[test]
fn interrupt_lets_teardown_finish() {
    for rest in [false, true] {
        for (vu, teardown) in [
            ("console.log('READY'); sleep(1);", "sleep(0.5);"),
            ("", "console.log('READY'); sleep(1);"),
        ] {
            let teardown = format!("{teardown} console.log('CLEANED_UP');");
            let run = run("", "", vu, &teardown, rest, true);
            assert_eq!(run.code, Some(105), "{}", run.log);
            assert!(run.log.contains("CLEANED_UP"), "{}", run.log);
        }
    }
}

#[test]
fn hooks_within_their_timeouts_pass() {
    for rest in [false, true] {
        let run = run(
            "setupTimeout: '20s', teardownTimeout: '20s'",
            "sleep(0.2);",
            "",
            "sleep(0.2);",
            rest,
            false,
        );
        assert_eq!(run.code, Some(0), "{}", run.log);
        assert!(
            run.log.contains("VU_RAN") && run.log.contains("TEARDOWN_RAN"),
            "{}",
            run.log
        );
    }
}

/// As in k6, the limit covers init code too, but only for a hook that exists.
#[test]
fn timeouts_apply_only_to_hooks_the_script_defines() {
    let init = "const end = Date.now() + 150; while (Date.now() < end) {}
                export default function () { console.log('VU_RAN'); }";
    for rest in [false, true] {
        for (option, hook, code) in [
            ("setupTimeout", "", 0),
            ("teardownTimeout", "", 0),
            (
                "setupTimeout",
                "export function setup() { console.log('HOOK_RAN'); }",
                100,
            ),
            (
                "teardownTimeout",
                "export function teardown() { console.log('HOOK_RAN'); }",
                101,
            ),
        ] {
            let script = format!(
                "export const options = {{ vus: 1, iterations: 1, {option}: '50ms' }};
                 {init}
                 {hook}"
            );
            let run = run_script(&script, rest, false);
            assert_eq!(run.code, Some(code), "{option} {hook}: {}", run.log);
            assert!(!run.log.contains("HOOK_RAN"), "{}", run.log);
            assert_eq!(run.log.contains("VU_RAN"), code != 100, "{}", run.log);
        }
    }
}

/// Promise jobs belong to the hook, even if its function has returned or its own
/// promise has settled.
#[cfg(unix)]
#[test]
fn interrupt_in_a_promise_job_of_setup_skips_teardown() {
    let block = "console.log('READY'); sleep(30); console.log('CONTINUED');";
    for rest in [false, true] {
        for setup in [
            format!("Promise.resolve().then(() => {{ {block} }});"),
            format!("Promise.resolve().then(() => {{ {block} }}).catch(() => {{}});"),
            format!("(async () => {{ await null; {block} }})();"),
            "Promise.resolve().then(() => { console.log('READY'); while (true) {} });".into(),
            // The returned promise settles first.
            format!(
                "const done = Promise.resolve(1).then(() => 1);
                 done.then(() => {{ {block} }}); return done;"
            ),
        ] {
            let run = run("", &setup, "", "", rest, true);
            let log = &run.log;
            assert_eq!(run.code, Some(105), "{setup}: {log}");
            assert!(run.elapsed < PROMPT, "{setup}: {:?}", run.elapsed);
            for unexpected in ["CONTINUED", "VU_RAN", "TEARDOWN_RAN"] {
                assert!(!log.contains(unexpected), "{setup}: {log}");
            }
        }
    }
}
