//! Measures what the schedulers in `k6_js::pool` cost and how punctual they are.
//!
//! ```text
//! cargo run --release -p k6-js --example scheduler_bench -- <case> <vus> [seconds]
//! ```
//!
//! | case         | load                                                          |
//! |--------------|---------------------------------------------------------------|
//! | `hold`       | ramping-vus holding 1 active VU, the other VUs stay parked    |
//! | `idle-ramp`  | ramping-vus activating 10 VUs/s, most VUs stay parked         |
//! | `fast-ramp`  | ramping-vus activating every VU within the measured time      |
//! | `zero-rate`  | arrival rate 0, so nothing is ever due                        |
//! | `steady`     | 100 arrivals/s                                                |
//! | `steady-1k`  | 1,000 arrivals/s                                              |
//! | `changing`   | arrival rate ramping 0 -> 500/s -> 0                          |
//!
//! Only public APIs are used, so this file can be copied into an older checkout to
//! compare two versions. Run each case in its own process on an idle machine.
//!
//! Arrival lateness is measured where the request reaches the HTTP client, so it
//! includes waking the VU. The run does not expose when its clock started. The
//! most punctual arrival is taken as the origin, so lateness is relative to it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use k6_core::backpressure::Backpressure;
use k6_core::config::Stage;
use k6_core::executor::arrival::ArrivalCurve;
use k6_core::executor::vu_ramp::VuRampSchedule;
use k6_core::metrics::BuiltinMetrics;
use k6_core::traits::{HttpClient, HttpRequest, HttpResponse, ResponseBody, RunSummary, Timings};
use k6_js::pool::{run_arrival_rate, run_ramping_vus};
use tokio_util::sync::CancellationToken;

/// Time for every VU to be built before measuring.
const WARMUP: Duration = Duration::from_secs(5);

/// Answers at once and records when each request arrived.
#[derive(Default)]
struct Recorder(Mutex<Vec<Instant>>);

impl HttpClient for Recorder {
    async fn send(&self, _: HttpRequest) -> anyhow::Result<HttpResponse> {
        self.0.lock().unwrap().push(Instant::now());
        Ok(HttpResponse {
            method: "GET".into(),
            redirects: Vec::new(),
            completed_at: SystemTime::now(),
            status: 200,
            headers: Vec::new(),
            body: ResponseBody::Buffered(Vec::new()),
            timings: Timings::default(),
            url: "http://x/".into(),
            data_sent: 0,
            data_received: 0,
        })
    }
}

/// CPU time and context switches of this process so far. On an idle machine, a
/// switch is a thread that had nothing left to do, so this counts wakeups.
/// `None` where this is not implemented.
#[cfg(unix)]
fn usage() -> Option<(Duration, i64)> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: `usage` is valid for writes, and all-zero is a valid `rusage`.
    let usage = unsafe {
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()), 0);
        usage.assume_init()
    };
    let time = |t: libc::timeval| {
        Duration::from_secs(t.tv_sec as u64) + Duration::from_micros(t.tv_usec as u64)
    };
    #[cfg(not(target_os = "macos"))]
    let switches = usage.ru_nvcsw as i64;
    #[cfg(target_os = "macos")]
    let switches = macos_switches();
    Some((time(usage.ru_utime) + time(usage.ru_stime), switches))
}

#[cfg(not(unix))]
fn usage() -> Option<(Duration, i64)> {
    None
}

/// `getrusage` always reports zero context switches on macOS.
#[cfg(target_os = "macos")]
fn macos_switches() -> i64 {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = size_of::<libc::proc_taskinfo>() as i32;
    // SAFETY: `info` is valid for writes of `size` bytes, and all-zero is a valid
    // `proc_taskinfo`.
    unsafe {
        let pid = libc::getpid();
        let info_ptr = info.as_mut_ptr().cast();
        let written = libc::proc_pidinfo(pid, libc::PROC_PIDTASKINFO, 0, info_ptr, size);
        assert_eq!(written, size);
        info.assume_init().pti_csw as i64
    }
}

fn stage(duration: Duration, target: u32) -> Stage {
    Stage { duration, target }
}

/// When the `n`th arrival is due, found by bisection on the arrival integral.
fn due(curve: &ArrivalCurve, n: usize) -> f64 {
    let (mut lo, mut hi) = (0.0, curve.total_duration().as_secs_f64());
    for _ in 0..60 {
        let mid = (lo + hi) / 2.0;
        if curve.expected_arrivals(Duration::from_secs_f64(mid)) < n as f64 {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    hi
}

fn report_lateness(curve: &ArrivalCurve, mut at: Vec<Instant>) {
    at.sort();
    let Some(first) = at.first().copied() else {
        return;
    };
    let offsets: Vec<f64> = at
        .iter()
        .enumerate()
        .map(|(i, t)| (*t - first).as_secs_f64() - due(curve, i + 1))
        .collect();
    let origin = offsets.iter().copied().fold(f64::INFINITY, f64::min);
    let mut late: Vec<f64> = offsets.iter().map(|o| (o - origin) * 1000.0).collect();
    late.sort_by(f64::total_cmp);
    let quantile = |q: f64| late[((late.len() - 1) as f64 * q) as usize];
    println!(
        "  lateness: p50 {:.3} ms, p99 {:.3} ms, max {:.3} ms ({} arrivals)",
        quantile(0.5),
        quantile(0.99),
        quantile(1.0),
        late.len()
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let usage_error = "usage: scheduler_bench <case> <vus> [seconds]";
    let case = args.first().expect(usage_error).clone();
    let vus: usize = args.get(1).expect(usage_error).parse().expect("vus");
    let seconds = args.get(2).map_or(10, |s| s.parse().expect("seconds"));
    let window = Duration::from_secs(seconds);
    let long = Duration::from_secs(3600);

    let ramp = match case.as_str() {
        "hold" => Some(VuRampSchedule::new(1, &[stage(long, 1)])),
        "idle-ramp" => Some(VuRampSchedule::new(0, &[stage(long, 36_000)])),
        "fast-ramp" => Some(VuRampSchedule::new(
            0,
            &[
                stage(WARMUP, 0),
                stage(window, vus as u32),
                stage(long, vus as u32),
            ],
        )),
        _ => None,
    };
    let second = Duration::from_secs(1);
    let curve = match case.as_str() {
        "zero-rate" => Some(ArrivalCurve::constant(0, second, long)),
        "steady" => Some(ArrivalCurve::constant(100, second, long)),
        "steady-1k" => Some(ArrivalCurve::constant(1000, second, long)),
        "changing" => {
            let half = (WARMUP + window) / 2;
            let stages = [stage(half, 500), stage(half, 0), stage(long, 0)];
            // Zero. Older versions take an `f64` here.
            Some(ArrivalCurve::new(Default::default(), &stages, second))
        }
        _ => None,
    };
    assert!(ramp.is_some() || curve.is_some(), "unknown case {case}");

    let client = Arc::new(Recorder::default());
    let cancel = CancellationToken::new();
    let run = {
        let (client, cancel, curve) = (client.clone(), cancel.clone(), curve.clone());
        let (bp, metrics) = (Backpressure::new(1024), BuiltinMetrics::new());
        let grace = Duration::from_secs(30);
        std::thread::spawn(move || -> RunSummary {
            if let Some(curve) = curve {
                let script = "export default function () { http.get('http://x/'); }";
                run_arrival_rate(
                    script.to_string(),
                    vus,
                    curve,
                    client,
                    bp,
                    metrics,
                    cancel,
                    grace,
                )
            } else {
                let script = "export default function () { sleep(0.5); }";
                run_ramping_vus(
                    script.to_string(),
                    vus,
                    ramp.expect("checked above"),
                    client,
                    bp,
                    metrics,
                    cancel,
                    grace,
                )
            }
        })
    };

    std::thread::sleep(WARMUP);
    let before = usage();
    let started = Instant::now();
    std::thread::sleep(window);
    let after = usage();
    let elapsed = started.elapsed().as_secs_f64();

    let cancelled = Instant::now();
    cancel.cancel();
    let summary = run.join().expect("run");
    let cancel_latency = cancelled.elapsed();

    println!("{case}, {vus} VUs, {seconds} s");
    match before.zip(after) {
        Some(((cpu_before, switches_before), (cpu, switches))) => println!(
            "  cpu: {:.2}% of one core, context switches: {:.0}/s",
            (cpu - cpu_before).as_secs_f64() / elapsed * 100.0,
            (switches - switches_before) as f64 / elapsed
        ),
        None => println!("  cpu, context switches: not measured on this platform"),
    }
    println!(
        "  stop after cancel: {:.1} ms",
        cancel_latency.as_secs_f64() * 1000.0
    );
    println!("  {summary:?}");
    if let Some(curve) = curve {
        report_lateness(&curve, std::mem::take(&mut client.0.lock().unwrap()));
    }
}
