//! Pool-of-loops spawn model (async-runtime graduation, #5 — slice 1).
//!
//! `N` loop threads (≈ cores), each a **current-thread** tokio runtime + a
//! `LocalSet` hosting **many** `!Send` coroutine VUs (one isolated
//! `AsyncRuntime`/`Context` per VU). This is the spawn model that replaces the old
//! one-`spawn_blocking`-per-VU design: the memory win is **thread stacks** — ~cores
//! of them, not one full stack per VU — which is what lets 7900 VUs fit the
//! fixed-memory budget. The per-VU heap (64 MB `Context` cap) is unchanged.
//!
//! This slice implements the `constant-vus` strategy only: every VU loops
//! iterations continuously until the duration expires (or cancellation), finishing
//! its current iteration at the clean `IterationBoundary` cancel point — k6's
//! graceful stop. The arrival-rate executors (with the single-writer idle-set
//! coordinator) land in the next slice; the force-unwind hard-deadline tier lands
//! in the cancellation slice.
//!
//! ## Lane separation (per the #5 design)
//! Each VU records its own metrics LOCALLY on its loop thread — `http_reqs`,
//! checks, `data_*`, and (added here) `iteration_duration` + the `iterations`
//! counter are all written coroutine-side into the shared `Send + Sync`
//! [`BuiltinMetrics`] registry. This module owns only the executor's own tally
//! (`iterations_completed`) for the [`RunSummary`], mirroring the sync executor's
//! independent atomic — it does NOT funnel per-iteration outcomes through a
//! coordinator.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::task::LocalSet;
use tokio_util::sync::CancellationToken;

use k6_core::backpressure::Backpressure;
use k6_core::executor::arrival::ArrivalCurve;
use k6_core::executor::vu_ramp::VuRampSchedule;
use k6_core::metrics::BuiltinMetrics;
use k6_core::traits::{HttpClient, RunSummary};

use crate::coroutine_vu::{IterationOutcome, VuSpec, build_coroutine_vu_spec};
use crate::vu_sched::{HardStop, IterationControl, Shared, spawn_vu_hard};
use crate::wait::wait_until;

/// Max wait for VUs to report their initial idle at arrival-rate startup before
/// the coordinator proceeds degraded. Idle reports are near-instant (a channel
/// send before any Context init), so this only ever fires when a VU has died
/// mid-construction — it converts a would-be deadlock into a logged degraded run.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// The coordinator waits at least this long between dispatches. Arrivals that are
/// closer together are dispatched as a group, which limits how often it wakes up
/// at high rates.
const MIN_DISPATCH_WAIT: Duration = Duration::from_micros(500);

/// Loop-thread count for `num_vus`: one per core, capped at the VU count (never
/// more threads than VUs), floored at 1 when there are VUs at all.
fn loop_thread_count(num_vus: usize) -> usize {
    if num_vus == 0 {
        return 0;
    }
    let cores = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    cores.min(num_vus).max(1)
}

/// Run `num_vus` `constant-vus` coroutine VUs of `script` until `duration` elapses
/// (or `cancel` fires), sharded across ≈`cores` loop threads. Blocks the calling
/// thread until every VU has stopped at an `IterationBoundary` (graceful stop);
/// call it from a blocking context (e.g. `spawn_blocking`) off the async executor.
pub fn run_constant_vus<C>(
    spec: impl Into<VuSpec>,
    num_vus: usize,
    duration: Duration,
    client: Arc<C>,
    bp: Backpressure,
    metrics: BuiltinMetrics,
    cancel: CancellationToken,
    graceful_stop: Duration,
) -> RunSummary
where
    C: HttpClient + 'static,
{
    run_constant_vus_on(
        loop_thread_count(num_vus),
        spec,
        num_vus,
        duration,
        client,
        bp,
        metrics,
        cancel,
        graceful_stop,
    )
}

/// [`run_constant_vus`] with an explicit loop-thread count. The public entry
/// derives `num_threads` from the core count; tests pin it to prove the invariant
/// property — *many `!Send` VUs sharing one loop thread* (`num_vus > num_threads`).
#[allow(clippy::too_many_arguments)]
fn run_constant_vus_on<C>(
    num_threads: usize,
    spec: impl Into<VuSpec>,
    num_vus: usize,
    duration: Duration,
    client: Arc<C>,
    bp: Backpressure,
    metrics: BuiltinMetrics,
    cancel: CancellationToken,
    graceful_stop: Duration,
) -> RunSummary
where
    C: HttpClient + 'static,
{
    let spec = spec.into();
    let start = Instant::now();
    let deadline = start + duration;
    let completed = Arc::new(AtomicU64::new(0));
    let errored = Arc::new(AtomicU64::new(0));
    let hard = HardStop::from_control(spec.control.clone());

    // constant-vus control: run continuously until the deadline (or cancel). No
    // drops (no arrival curve); a stuck VU is force_unwound by the watchdog.
    let make_control = {
        let completed = Arc::clone(&completed);
        let errored = Arc::clone(&errored);
        let interrupted = Arc::clone(&hard.interrupted);
        let cancel = cancel.clone();
        move |_index: usize, result: Rc<RefCell<Option<IterationOutcome>>>| {
            let (completed, errored, interrupted, cancel) = (
                Arc::clone(&completed),
                Arc::clone(&errored),
                Arc::clone(&interrupted),
                cancel.clone(),
            );
            move |n: u32| -> bool {
                if n >= 1 {
                    tally_outcome(&result, &completed, &errored, &interrupted);
                }
                !cancel.is_cancelled() && Instant::now() < deadline
            }
        }
    };

    // Watchdog arms the hard tier `graceful_stop` after graceful stop begins
    // (deadline reached or cancel), so a VU stuck mid-op past the deadline is
    // force_unwound and the join can't hang.
    let watchdog = spawn_hard_stop_watchdog_at(hard.token.clone(), cancel, deadline, graceful_stop);
    run_vus_on_loops(
        num_threads,
        num_vus,
        spec,
        client,
        bp,
        metrics,
        hard.clone(),
        make_control,
    );
    watchdog.finish();

    RunSummary {
        iterations_completed: completed.load(Ordering::Relaxed),
        iterations_dropped: 0, // constant-vus never drops (no arrival curve)
        iterations_errored: errored.load(Ordering::Relaxed),
        iterations_interrupted: hard.interrupted.load(Ordering::Relaxed),
        vus_degraded: hard.degraded.load(Ordering::Relaxed),
        duration: start.elapsed(),
    }
}

/// Read the just-finished iteration's outcome from the per-VU `result` cell and
/// increment the matching lane. Shared by the VU-count control ports (constant-vus,
/// per-vu-iterations, shared-iterations); the arrival path inlines the same logic.
fn tally_outcome(
    result: &Rc<RefCell<Option<IterationOutcome>>>,
    completed: &AtomicU64,
    errored: &AtomicU64,
    interrupted: &AtomicU64,
) {
    match result.borrow().as_ref() {
        Some(IterationOutcome::Completed { .. }) => {
            completed.fetch_add(1, Ordering::Relaxed);
        }
        Some(IterationOutcome::Errored { .. }) => {
            errored.fetch_add(1, Ordering::Relaxed);
        }
        // A hard-stop interrupt reached a boundary (CPU-interrupt broke the loop):
        // count it in the same lane as a force_unwind interrupt (drive_vu's counter
        // is the SAME Arc — see the control factories), NOT as errored.
        Some(IterationOutcome::Interrupted) => {
            interrupted.fetch_add(1, Ordering::Relaxed);
        }
        None => {}
    }
}

/// Shared spawn skeleton for the VU-count executors (constant-vus,
/// per-vu-iterations, shared-iterations): `num_vus` coroutine VUs sharded
/// round-robin across `num_threads` loop threads (static — VUs are `!Send`), each
/// driven by a per-VU control built by `make_control(result_cell)`. Blocks until
/// every VU stops. The executor-specific policy (deadline, iteration cap, shared
/// budget) lives entirely in the control the factory returns; this owns only the
/// spawn/runtime/join. The watchdog + summary stay with each caller.
fn run_vus_on_loops<C, F, K>(
    num_threads: usize,
    num_vus: usize,
    spec: VuSpec,
    client: Arc<C>,
    bp: Backpressure,
    metrics: BuiltinMetrics,
    hard: HardStop,
    make_control: F,
) where
    C: HttpClient + 'static,
    F: Fn(usize, Rc<RefCell<Option<IterationOutcome>>>) -> K + Clone + Send + 'static,
    K: IterationControl + 'static,
{
    let mut threads = Vec::with_capacity(num_threads);
    for t in 0..num_threads {
        // The GLOBAL VU ids this thread owns (round-robin). Passed to the control
        // factory so index-aware executors (ramping-vus) can threshold on identity;
        // the others ignore it.
        let my_ids: Vec<usize> = (0..num_vus).filter(|id| id % num_threads == t).collect();
        if my_ids.is_empty() {
            continue;
        }
        let spec = spec.clone();
        let client = Arc::clone(&client);
        let bp = bp.clone();
        let metrics = metrics.clone();
        let hard = hard.clone();
        let make_control = make_control.clone();

        threads.push(
            thread::Builder::new()
                .name(format!("k6-loop-{t}"))
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("build loop-thread runtime");
                    LocalSet::new().block_on(&rt, async move {
                        let mut handles = Vec::with_capacity(my_ids.len());
                        for id in my_ids {
                            let shared = Shared::new();
                            // Per-VU outcome cell: the coroutine writes the last
                            // iteration's outcome, the control reads it (same thread).
                            let result = Rc::new(RefCell::new(None));
                            // Per-VU BUILD isolation (#9): the coroutine-stack
                            // allocation can panic under memory pressure (OOM at
                            // 7900 VUs — the soak condition). Without this, one
                            // failed VU build would panic the whole loop thread and
                            // silently drop EVERY VU sharded onto it. Catch it, log
                            // LOUD, skip just that VU — degraded, not a silent hole.
                            let built =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    build_coroutine_vu_spec(
                                        spec.clone(),
                                        id,
                                        shared.clone(),
                                        Some(metrics.clone()),
                                        result.clone(),
                                        hard.token.clone(),
                                    )
                                }));
                            let coro = match built {
                                Ok(c) => c,
                                Err(_) => {
                                    hard.degraded.fetch_add(1, Ordering::Relaxed);
                                    eprintln!(
                                        "error: VU {id} failed to initialize (coroutine-stack \
                                         allocation panicked — likely OOM); skipping it. Run is \
                                         DEGRADED — iteration counts are undercounted."
                                    );
                                    continue;
                                }
                            };
                            let control = make_control(id, result);
                            handles.push(spawn_vu_hard(
                                coro,
                                shared,
                                Arc::clone(&client),
                                bp.clone(),
                                control,
                                hard.clone(),
                            ));
                        }
                        // VU panics are caught + logged inside spawn_vu_hard (so the
                        // parked coroutine drops cleanly, not during a panic); the
                        // task itself never panics, so this await just joins.
                        for h in handles {
                            let _ = h.await;
                        }
                    });
                })
                .expect("spawn loop thread"),
        );
    }
    for h in threads {
        if h.join().is_err() {
            eprintln!(
                "error: a k6 loop thread panicked; run is DEGRADED — a shard of VUs did not \
                 run, iteration counts are undercounted."
            );
        }
    }
}

/// Each VU runs exactly `iterations_per_vu` iterations (or until `max_duration` /
/// cancel). `dropped` = the per-VU iterations that never started (planned minus
/// those that ran). Reuses the VU-count spawn skeleton with a capped control.
#[allow(clippy::too_many_arguments)]
pub fn run_per_vu_iterations<C>(
    spec: impl Into<VuSpec>,
    num_vus: usize,
    iterations_per_vu: u32,
    max_duration: Duration,
    client: Arc<C>,
    bp: Backpressure,
    metrics: BuiltinMetrics,
    cancel: CancellationToken,
    graceful_stop: Duration,
) -> RunSummary
where
    C: HttpClient + 'static,
{
    let spec = spec.into();
    let num_threads = loop_thread_count(num_vus);
    if num_threads == 0 {
        return RunSummary::default();
    }
    let start = Instant::now();
    let deadline = start + max_duration;
    let completed = Arc::new(AtomicU64::new(0));
    let errored = Arc::new(AtomicU64::new(0));
    let hard = HardStop::from_control(spec.control.clone());

    let make_control = {
        let completed = Arc::clone(&completed);
        let errored = Arc::clone(&errored);
        let interrupted = Arc::clone(&hard.interrupted);
        let cancel = cancel.clone();
        move |_index: usize, result: Rc<RefCell<Option<IterationOutcome>>>| {
            let (completed, errored, interrupted, cancel) = (
                Arc::clone(&completed),
                Arc::clone(&errored),
                Arc::clone(&interrupted),
                cancel.clone(),
            );
            move |n: u32| -> bool {
                if n >= 1 {
                    tally_outcome(&result, &completed, &errored, &interrupted);
                }
                // `n` iterations already done ⇒ run the (n)th while under the cap.
                n < iterations_per_vu && !cancel.is_cancelled() && Instant::now() < deadline
            }
        }
    };

    let watchdog = spawn_hard_stop_watchdog_at(hard.token.clone(), cancel, deadline, graceful_stop);
    run_vus_on_loops(
        num_threads,
        num_vus,
        spec,
        client,
        bp,
        metrics,
        hard.clone(),
        make_control,
    );
    watchdog.finish();

    let c = completed.load(Ordering::Relaxed);
    let e = errored.load(Ordering::Relaxed);
    let i = hard.interrupted.load(Ordering::Relaxed);
    let planned = iterations_per_vu as u64 * num_vus as u64;
    RunSummary {
        iterations_completed: c,
        // Iterations that never started: planned minus those that ran (any outcome).
        iterations_dropped: planned.saturating_sub(c + e + i),
        iterations_errored: e,
        iterations_interrupted: i,
        vus_degraded: hard.degraded.load(Ordering::Relaxed),
        duration: start.elapsed(),
    }
}

/// A fixed `total_iterations` shared across all VUs: each VU CAS-claims one from a
/// shared budget until it's exhausted (or `max_duration` / cancel) — faster VUs do
/// more. `dropped` = the shared iterations that never started. Reuses the VU-count
/// spawn skeleton with a budget-claiming control.
#[allow(clippy::too_many_arguments)]
pub fn run_shared_iterations<C>(
    spec: impl Into<VuSpec>,
    num_vus: usize,
    total_iterations: u32,
    max_duration: Duration,
    client: Arc<C>,
    bp: Backpressure,
    metrics: BuiltinMetrics,
    cancel: CancellationToken,
    graceful_stop: Duration,
) -> RunSummary
where
    C: HttpClient + 'static,
{
    let spec = spec.into();
    let num_threads = loop_thread_count(num_vus);
    if num_threads == 0 {
        return RunSummary::default();
    }
    let start = Instant::now();
    let deadline = start + max_duration;
    let completed = Arc::new(AtomicU64::new(0));
    let errored = Arc::new(AtomicU64::new(0));
    // The shared iteration budget — CAS-claimed by every VU across all threads.
    let remaining = Arc::new(AtomicU32::new(total_iterations));
    let hard = HardStop::from_control(spec.control.clone());

    let make_control = {
        let completed = Arc::clone(&completed);
        let errored = Arc::clone(&errored);
        let interrupted = Arc::clone(&hard.interrupted);
        let remaining = Arc::clone(&remaining);
        let cancel = cancel.clone();
        move |_index: usize, result: Rc<RefCell<Option<IterationOutcome>>>| {
            let (completed, errored, interrupted, remaining, cancel) = (
                Arc::clone(&completed),
                Arc::clone(&errored),
                Arc::clone(&interrupted),
                Arc::clone(&remaining),
                cancel.clone(),
            );
            move |n: u32| -> bool {
                if n >= 1 {
                    tally_outcome(&result, &completed, &errored, &interrupted);
                }
                if cancel.is_cancelled() || Instant::now() >= deadline {
                    return false;
                }
                // Claim one iteration from the shared budget (CAS). Returning true
                // ⇒ this VU runs it, so claims == iterations that run.
                loop {
                    let cur = remaining.load(Ordering::Relaxed);
                    if cur == 0 {
                        return false; // budget exhausted
                    }
                    if remaining
                        .compare_exchange_weak(cur, cur - 1, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                    {
                        return true;
                    }
                }
            }
        }
    };

    let watchdog = spawn_hard_stop_watchdog_at(hard.token.clone(), cancel, deadline, graceful_stop);
    run_vus_on_loops(
        num_threads,
        num_vus,
        spec,
        client,
        bp,
        metrics,
        hard.clone(),
        make_control,
    );
    watchdog.finish();

    let c = completed.load(Ordering::Relaxed);
    let e = errored.load(Ordering::Relaxed);
    let i = hard.interrupted.load(Ordering::Relaxed);
    RunSummary {
        iterations_completed: c,
        // Unclaimed budget = iterations that never started.
        iterations_dropped: (total_iterations as u64).saturating_sub(c + e + i),
        iterations_errored: e,
        iterations_interrupted: i,
        vus_degraded: hard.degraded.load(Ordering::Relaxed),
        duration: start.elapsed(),
    }
}

/// Ramping-VUs control: a controller thread activates and deactivates this VU along
/// the `VuRampSchedule`. Active ⇒ run the next iteration; inactive ⇒ park until it
/// becomes active again or the run stops. So `max_vus` coroutines are all
/// pre-allocated (fixed memory) but only the desired count run at any moment —
/// deactivating the highest indices first.
struct RampingControl {
    observer: Option<Arc<k6_core::control::Control>>,
    active: bool,
    /// Whether this VU should be running. Each VU has its own channel, so a ramp
    /// step wakes only the VUs that it starts. With a shared one, every step would
    /// wake every parked VU.
    wanted: tokio::sync::watch::Receiver<bool>,
    stop: CancellationToken,
    result: Rc<RefCell<Option<IterationOutcome>>>,
    completed: Arc<AtomicU64>,
    errored: Arc<AtomicU64>,
    interrupted: Arc<AtomicU64>,
}

impl RampingControl {
    fn active(&mut self, active: bool) {
        if active != self.active {
            if let Some(observer) = &self.observer {
                if active {
                    observer.active_vus.fetch_add(1, Ordering::Relaxed);
                } else {
                    observer.active_vus.fetch_sub(1, Ordering::Relaxed);
                }
            }
            self.active = active;
        }
    }
}
impl Drop for RampingControl {
    fn drop(&mut self) {
        self.active(false);
    }
}

impl IterationControl for RampingControl {
    async fn next(&mut self, completed_iters: u32) -> bool {
        if completed_iters >= 1 {
            tally_outcome(
                &self.result,
                &self.completed,
                &self.errored,
                &self.interrupted,
            );
        }
        loop {
            if self.stop.is_cancelled() {
                return false;
            }
            // `borrow_and_update` marks this version seen, so the `changed()` below
            // waits for the NEXT ramp change (no missed change, no spurious wake).
            let active = *self.wanted.borrow_and_update();
            self.active(active);
            if active {
                return true;
            }
            // Inactive: park until activated OR the run stops. The controller only
            // drops its senders once it has stopped the run.
            tokio::select! {
                changed = self.wanted.changed() => if changed.is_err() { return false },
                _ = self.stop.cancelled() => return false,
            }
        }
    }
}

/// Start and stop VUs along `schedule` until it ends or `cancel` fires. Parks
/// between changes, and wakes only VUs that change state.
fn run_ramp_controller(
    schedule: &VuRampSchedule,
    start: Instant,
    wanted: &[tokio::sync::watch::Sender<bool>],
    cancel: &CancellationToken,
) {
    let total = schedule.total_duration();
    let mut active = 0;
    loop {
        let elapsed = start.elapsed();
        if cancel.is_cancelled() || elapsed >= total {
            return;
        }
        let want = (schedule.interpolate(elapsed) as usize).min(wanted.len());
        for vu in &wanted[active.min(want)..active.max(want)] {
            vu.send_replace(want > active);
        }
        active = want;
        // Waiting for a point on the run's clock: a late wakeup does not delay the
        // ones after it.
        wait_until(start + schedule.next_change(elapsed), cancel.cancelled());
    }
}

/// Ramp the number of ACTIVE VUs through `schedule` (up to `max_vus`, all
/// pre-allocated). Like constant-vus but the active count follows the ramp; never
/// drops (no arrival curve). A controller thread drives the desired count; a stuck
/// VU is force_unwound by the watchdog.
#[allow(clippy::too_many_arguments)]
pub fn run_ramping_vus<C>(
    spec: impl Into<VuSpec>,
    max_vus: usize,
    schedule: VuRampSchedule,
    client: Arc<C>,
    bp: Backpressure,
    metrics: BuiltinMetrics,
    cancel: CancellationToken,
    graceful_stop: Duration,
) -> RunSummary
where
    C: HttpClient + 'static,
{
    let spec = spec.into();
    let num_threads = loop_thread_count(max_vus);
    if num_threads == 0 {
        return RunSummary::default();
    }
    let start = Instant::now();
    let total_duration = schedule.total_duration();
    let deadline = start + total_duration;
    let completed = Arc::new(AtomicU64::new(0));
    let errored = Arc::new(AtomicU64::new(0));
    let (wanted_tx, wanted_rx): (Vec<_>, Vec<_>) = (0..max_vus)
        .map(|_| tokio::sync::watch::channel(false))
        .unzip();
    let wanted_rx = Arc::new(wanted_rx);
    // Graceful stop for the VUs, fired by the controller at schedule end / cancel.
    let stop = CancellationToken::new();
    let mut hard = HardStop::from_control(spec.control.clone());
    // RampingControl observes activation, including parking between stages.
    hard.control = None;

    // Controller: drive the VUs along the schedule until it ends (or cancel), then
    // fire `stop` so every VU graceful-stops at its next boundary. The guard also
    // stops them if the controller panics.
    let controller = {
        let stop = stop.clone().drop_guard();
        let cancel = cancel.clone();
        thread::Builder::new()
            .name("k6-ramp-controller".into())
            .spawn(move || {
                let _stop = stop;
                run_ramp_controller(&schedule, start, &wanted_tx, &cancel);
            })
            .expect("spawn ramp controller")
    };

    let make_control = {
        let observer = spec.control.clone();
        let completed = Arc::clone(&completed);
        let errored = Arc::clone(&errored);
        let interrupted = Arc::clone(&hard.interrupted);
        let stop = stop.clone();
        move |index: usize, result: Rc<RefCell<Option<IterationOutcome>>>| RampingControl {
            observer: observer.clone(),
            active: false,
            wanted: wanted_rx[index].clone(),
            stop: stop.clone(),
            result,
            completed: Arc::clone(&completed),
            errored: Arc::clone(&errored),
            interrupted: Arc::clone(&interrupted),
        }
    };

    let watchdog = spawn_hard_stop_watchdog_at(hard.token.clone(), cancel, deadline, graceful_stop);
    run_vus_on_loops(
        num_threads,
        max_vus,
        spec,
        client,
        bp,
        metrics,
        hard.clone(),
        make_control,
    );
    watchdog.finish();
    let _ = controller.join();

    RunSummary {
        iterations_completed: completed.load(Ordering::Relaxed),
        iterations_dropped: 0, // ramping-vus never drops
        iterations_errored: errored.load(Ordering::Relaxed),
        iterations_interrupted: hard.interrupted.load(Ordering::Relaxed),
        vus_degraded: hard.degraded.load(Ordering::Relaxed),
        duration: start.elapsed(),
    }
}

/// Fires the hard-cancellation `token` if the run does not finish in time. It has
/// its own thread, so it also works while a script blocks every loop thread.
struct Watchdog {
    handle: thread::JoinHandle<()>,
    done: CancellationToken,
}

impl Watchdog {
    /// The loop threads all joined ⇒ tell the watchdog to exit without firing.
    fn finish(self) {
        self.done.cancel();
        let _ = self.handle.join();
    }
}

/// A watchdog for a run that is stopping already: fires `token` after
/// `graceful_stop`, unless [`Watchdog::finish`] is called first.
fn spawn_hard_stop_watchdog(token: CancellationToken, graceful_stop: Duration) -> Watchdog {
    let deadline = Instant::now();
    spawn_hard_stop_watchdog_at(token, CancellationToken::new(), deadline, graceful_stop)
}

/// A watchdog for a run that stops at `deadline`, or earlier on `cancel`: fires
/// `token` a `graceful_stop` after that, unless [`Watchdog::finish`] is called first.
fn spawn_hard_stop_watchdog_at(
    token: CancellationToken,
    cancel: CancellationToken,
    deadline: Instant,
    graceful_stop: Duration,
) -> Watchdog {
    let done = CancellationToken::new();
    let finished = done.clone();
    let handle = thread::Builder::new()
        .name("k6-hardstop".into())
        .spawn(move || {
            let stopping = async {
                tokio::select! {
                    _ = finished.cancelled() => {}
                    _ = cancel.cancelled() => {}
                }
            };
            wait_until(deadline, stopping);
            let hard_at = Instant::now().min(deadline) + graceful_stop;
            if wait_until(hard_at, finished.cancelled()).is_none() {
                token.cancel();
            }
        })
        .expect("spawn hard-stop watchdog");
    Watchdog { handle, done }
}

// ---------------------------------------------------------------------------
// Arrival-rate: the coordinator + its VU control port.
// ---------------------------------------------------------------------------

/// The arrival-rate control port: at each `IterationBoundary` (and once up front)
/// the VU tallies the iteration it just finished, signals itself idle to the
/// coordinator, then parks awaiting its per-VU dispatch (`RunNext`). The VU is a
/// member of the coordinator's idle set **iff** parked here (= available); it is
/// removed the instant the coordinator dispatches it (= busy) and re-enters only
/// on its next boundary. The VU never touches the idle queue — it only SENDS its
/// id — so the coordinator is the single writer.
struct ArrivalControl {
    my_id: usize,
    idle_tx: UnboundedSender<usize>,
    run_next_rx: UnboundedReceiver<()>,
    result: Rc<RefCell<Option<IterationOutcome>>>,
    completed: Arc<AtomicU64>,
    errored: Arc<AtomicU64>,
    interrupted: Arc<AtomicU64>,
}

impl IterationControl for ArrivalControl {
    async fn next(&mut self, completed_iters: u32) -> bool {
        if completed_iters >= 1 {
            // Classify the finished iteration into its lane. A dispatched
            // iteration that threw is `errored`, NOT a completion and NOT a drop —
            // it consumed an arrival slot and ran, so conservation requires it be
            // counted here (else completed+dropped silently under-sums the
            // integral by the error count). A hard-stop interrupt is `interrupted`.
            tally_outcome(
                &self.result,
                &self.completed,
                &self.errored,
                &self.interrupted,
            );
        }
        // Signal idle, then await dispatch. A send error (coordinator gone) or a
        // closed channel (senders dropped at end-of-run) ⇒ graceful Stop.
        if self.idle_tx.send(self.my_id).is_err() {
            return false;
        }
        self.run_next_rx.recv().await.is_some()
    }
}

/// Run `num_vus` arrival-rate coroutine VUs of `script` driven by `curve` (constant
/// OR ramping — `ArrivalCurve::constant`/`::new`), sharded across `num_threads`
/// loop threads and paced by a single global coordinator. Blocks until the run
/// completes. Drops (an arrival with no idle VU) ARE the load-test result.
#[allow(clippy::too_many_arguments)]
pub fn run_arrival_rate<C>(
    spec: impl Into<VuSpec>,
    num_vus: usize,
    curve: ArrivalCurve,
    client: Arc<C>,
    bp: Backpressure,
    metrics: BuiltinMetrics,
    cancel: CancellationToken,
    graceful_stop: Duration,
) -> RunSummary
where
    C: HttpClient + 'static,
{
    run_arrival_rate_on(
        loop_thread_count(num_vus),
        spec,
        num_vus,
        curve,
        client,
        bp,
        metrics,
        cancel,
        graceful_stop,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_arrival_rate_on<C>(
    num_threads: usize,
    spec: impl Into<VuSpec>,
    num_vus: usize,
    curve: ArrivalCurve,
    client: Arc<C>,
    bp: Backpressure,
    metrics: BuiltinMetrics,
    cancel: CancellationToken,
    graceful_stop: Duration,
) -> RunSummary
where
    C: HttpClient + 'static,
{
    if num_vus == 0 || num_threads == 0 {
        return RunSummary::default();
    }
    let spec = spec.into();

    let completed = Arc::new(AtomicU64::new(0));
    let dropped = Arc::new(AtomicU64::new(0));
    let errored = Arc::new(AtomicU64::new(0));
    // Hard-cancellation tier: fired by the watchdog `graceful_stop` after the run
    // ends, to force_unwind any VU still parked mid-op (hung I/O) so the join
    // can't hang. Each such VU counts as one interrupted iteration.
    let hard = HardStop::from_control(spec.control.clone());

    // Per-VU dispatch channels: coordinator holds the senders (by id), each VU its
    // receiver. Idle channel: every VU clones `idle_tx` → coordinator's `idle_rx`.
    let (idle_tx, idle_rx) = tokio::sync::mpsc::unbounded_channel::<usize>();
    let mut run_next_tx: Vec<UnboundedSender<()>> = Vec::with_capacity(num_vus);
    let mut per_thread_rx: Vec<Vec<(usize, UnboundedReceiver<()>)>> =
        (0..num_threads).map(|_| Vec::new()).collect();
    for id in 0..num_vus {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        run_next_tx.push(tx);
        per_thread_rx[id % num_threads].push((id, rx));
    }

    // Spawn loop threads FIRST so their VUs park and report idle; the coordinator's
    // startup phase waits for all N reports before starting the clock.
    let mut loop_threads = Vec::with_capacity(num_threads);
    for (t, my_vus) in per_thread_rx.into_iter().enumerate() {
        if my_vus.is_empty() {
            continue;
        }
        let spec = spec.clone();
        let client = Arc::clone(&client);
        let bp = bp.clone();
        let metrics = metrics.clone();
        let idle_tx = idle_tx.clone();
        let completed = Arc::clone(&completed);
        let errored = Arc::clone(&errored);
        let hard = hard.clone();
        loop_threads.push(
            thread::Builder::new()
                .name(format!("k6-loop-{t}"))
                .spawn(move || {
                    run_arrival_loop_thread(
                        my_vus, spec, client, bp, metrics, idle_tx, completed, errored, hard,
                    )
                })
                .expect("spawn loop thread"),
        );
    }
    // Drop the main-thread idle_tx clone; only the VUs' clones keep it open.
    drop(idle_tx);

    // Coordinator on its own thread — it owns the idle set and the global arrival
    // view. Returns the tight execution window (post-startup → exit).
    let coordinator = {
        let dropped = Arc::clone(&dropped);
        thread::Builder::new()
            .name("k6-coordinator".into())
            .spawn(move || run_coordinator(idle_rx, run_next_tx, curve, num_vus, cancel, dropped))
            .expect("spawn coordinator")
    };

    // Join coordinator first (it drops the dispatch senders on exit → graceful stop
    // begins). Then, with the watchdog arming the hard tier `graceful_stop` later,
    // join the loop threads: VUs at a boundary stop gracefully; any still parked
    // mid-op past the deadline are force_unwound so the join can't hang.
    let duration = coordinator.join().unwrap_or(Duration::ZERO);
    let watchdog = spawn_hard_stop_watchdog(hard.token.clone(), graceful_stop);
    for h in loop_threads {
        if h.join().is_err() {
            eprintln!(
                "error: a k6 loop thread panicked; run is DEGRADED — a shard of VUs did not \
                 run, iteration counts are undercounted."
            );
        }
    }
    watchdog.finish();

    RunSummary {
        iterations_completed: completed.load(Ordering::Relaxed),
        iterations_dropped: dropped.load(Ordering::Relaxed),
        iterations_errored: errored.load(Ordering::Relaxed),
        iterations_interrupted: hard.interrupted.load(Ordering::Relaxed),
        vus_degraded: hard.degraded.load(Ordering::Relaxed),
        duration,
    }
}

/// One arrival-rate loop thread: a current-thread runtime + `LocalSet` hosting its
/// VUs, each with an [`ArrivalControl`] wired to its own dispatch receiver.
#[allow(clippy::too_many_arguments)]
fn run_arrival_loop_thread<C>(
    vus: Vec<(usize, UnboundedReceiver<()>)>,
    spec: VuSpec,
    client: Arc<C>,
    bp: Backpressure,
    metrics: BuiltinMetrics,
    idle_tx: UnboundedSender<usize>,
    completed: Arc<AtomicU64>,
    errored: Arc<AtomicU64>,
    hard: HardStop,
) where
    C: HttpClient + 'static,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build loop-thread runtime");

    LocalSet::new().block_on(&rt, async move {
        let mut handles = Vec::with_capacity(vus.len());
        for (id, run_next_rx) in vus {
            let shared = Shared::new();
            let result = Rc::new(RefCell::new(None));
            // Per-VU BUILD isolation (#9): see run_vus_on_loops. A skipped arrival
            // VU never reports idle, so the coordinator's startup proceeds degraded
            // after its timeout and any arrival routed to it drops (send fails).
            let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                build_coroutine_vu_spec(
                    spec.clone(),
                    id,
                    shared.clone(),
                    Some(metrics.clone()),
                    result.clone(),
                    hard.token.clone(),
                )
            }));
            let coro = match built {
                Ok(c) => c,
                Err(_) => {
                    hard.degraded.fetch_add(1, Ordering::Relaxed);
                    eprintln!(
                        "error: VU {id} failed to initialize (coroutine-stack allocation \
                         panicked — likely OOM); skipping it. Run is DEGRADED."
                    );
                    continue;
                }
            };
            let control = ArrivalControl {
                my_id: id,
                idle_tx: idle_tx.clone(),
                run_next_rx,
                result,
                completed: Arc::clone(&completed),
                errored: Arc::clone(&errored),
                interrupted: Arc::clone(&hard.interrupted),
            };
            handles.push(spawn_vu_hard(
                coro,
                shared,
                Arc::clone(&client),
                bp.clone(),
                control,
                hard.clone(),
            ));
        }
        for h in handles {
            if h.await.is_err() {
                eprintln!(
                    "error: a VU task panicked mid-run; run is DEGRADED (iteration counts \
                     may be undercounted)."
                );
            }
        }
    });
}

/// Collect all N VUs' initial idle reports (the "pool full at t=0" equivalence — no
/// startup skew). Cancel- and timeout-aware by design: a VU that dies before its
/// first report (e.g. a coroutine-stack alloc OOM at 7900 VUs — the soak condition)
/// must NOT hang the whole run. On cancel or at `deadline` we proceed DEGRADED with
/// whoever reported (logged); the un-reported VUs simply aren't in the idle set.
fn collect_ready_vus(
    idle_rx: &mut UnboundedReceiver<usize>,
    num_vus: usize,
    cancel: &CancellationToken,
    deadline: Instant,
) -> VecDeque<usize> {
    let mut idle = VecDeque::with_capacity(num_vus);
    while idle.len() < num_vus {
        let report = async {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                report = idle_rx.recv() => report,
            }
        };
        match wait_until(deadline, report) {
            Some(Some(id)) => idle.push_back(id),
            // Cancelled, or every VU dropped its idle sender before we got N
            // reports — nothing left to wait for.
            Some(None) => break,
            None => {
                eprintln!(
                    "warning: only {}/{num_vus} VUs ready at the startup deadline; \
                     proceeding degraded (the rest failed to initialize)",
                    idle.len()
                );
                break;
            }
        }
    }
    idle
}

/// The single global coordinator. Sole owner of the idle set; drives arrivals off
/// the shared [`ArrivalCurve`] integral. Returns the execution-window duration.
fn run_coordinator(
    mut idle_rx: UnboundedReceiver<usize>,
    run_next_tx: Vec<UnboundedSender<()>>,
    curve: ArrivalCurve,
    num_vus: usize,
    cancel: CancellationToken,
    dropped: Arc<AtomicU64>,
) -> Duration {
    // The clock only starts once the VUs are ready.
    let startup_deadline = Instant::now() + STARTUP_TIMEOUT;
    let mut idle = collect_ready_vus(&mut idle_rx, num_vus, &cancel, startup_deadline);
    if idle.is_empty() {
        // No VU ever became ready (all died, or cancelled during startup). Drop the
        // dispatch senders so any late survivor stops, and report a zero window.
        drop(run_next_tx);
        return Duration::ZERO;
    }

    let start = Instant::now();
    let total = curve.total_duration();
    let mut dispatched: u64 = 0;

    loop {
        if cancel.is_cancelled() {
            break;
        }
        // Drain new idle reports into the queue. SINGLE WRITER: this is the only
        // place the idle set is mutated.
        while let Ok(id) = idle_rx.try_recv() {
            idle.push_back(id);
        }

        let elapsed = start.elapsed();

        // Fire every arrival that is due: `idle.pop_front() == None` ⟺ pool
        // exhausted ⟺ DROP. The same due time ends the wait below, so the wait can
        // never be for an arrival that this loop does not consider due.
        let next_due = loop {
            let due = curve.arrival_time(dispatched + 1);
            if due.is_none_or(|at| at > elapsed) {
                break due;
            }
            dispatched += 1;
            match idle.pop_front() {
                // Dispatch to an idle VU. A closed VU channel (raced shutdown) is
                // treated as a drop — the arrival slot is still consumed.
                Some(id) => {
                    if run_next_tx[id].send(()).is_err() {
                        dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
                None => {
                    dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        };

        if elapsed >= total {
            break;
        }

        // Park until the next arrival is due, or the run ends. Idle reports do not
        // end the wait: they only matter once an arrival is due, and are drained
        // then. The catch-up loop above guarantees the count if this wakes late.
        let wake_at = (start + next_due.unwrap_or(total)).max(Instant::now() + MIN_DISPATCH_WAIT);
        wait_until(wake_at.min(start + total), cancel.cancelled());
    }

    let elapsed = start.elapsed();
    // Drop the dispatch senders → every VU's `recv()` returns None → graceful Stop
    // at its next boundary.
    drop(run_next_tx);
    elapsed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;

    use k6_core::traits::{HttpRequest, HttpResponse, ResponseBody, Timings};

    /// Send+Sync mock (crosses loop threads): every request → 200 with a tiny
    /// JSON body, no artificial delay.
    struct Mock200;
    impl HttpClient for Mock200 {
        fn send(
            &self,
            _req: HttpRequest,
        ) -> impl Future<Output = anyhow::Result<HttpResponse>> + Send {
            async {
                Ok(HttpResponse {
                    method: "GET".into(),
                    redirects: Vec::new(),
                    completed_at: std::time::SystemTime::now(),
                    status: 200,
                    headers: vec![("content-type".into(), "application/json".into())],
                    body: ResponseBody::Buffered(br#"{"ok":true}"#.to_vec()),
                    timings: Timings {
                        duration: 1.0,
                        ..Default::default()
                    },
                    url: "http://x/".into(),
                    data_sent: 20,
                    data_received: 30,
                })
            }
        }
    }

    /// A client whose `send` PANICS — injects a per-VU runtime fault (the panic
    /// happens inside `drive_vu`'s task, on the loop thread).
    struct PanicClient;
    impl HttpClient for PanicClient {
        fn send(
            &self,
            _req: HttpRequest,
        ) -> impl Future<Output = anyhow::Result<HttpResponse>> + Send {
            async { panic!("injected VU fault in http send") }
        }
    }

    /// #9 fault isolation: even VUs `http.get` (→ PanicClient panics their task),
    /// odd VUs loop http-free. A panicking VU must NOT take its peers: the odd VUs
    /// keep completing, and the run RETURNS (loop threads survive the panics, join
    /// cleanly) rather than crashing or hanging. Pinned 2 threads so both host a
    /// panicking + a surviving VU is not required — the point is peers survive.
    #[test]
    fn a_panicking_vu_does_not_take_its_peers() {
        let script = r#"
            export default function () {
                if (__VU % 2 === 0) { http.get('http://x/'); }  // even VUs panic
                // odd VUs just loop, completing many iterations
            }
        "#;
        let summary = run_constant_vus_on(
            2,
            script.to_string(),
            4, // VUs 0,2 panic; 1,3 survive
            Duration::from_millis(120),
            Arc::new(PanicClient),
            Backpressure::new(16),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_millis(80),
        );
        // Reaching here = the run returned (no propagated panic, no hang).
        // Odd VUs completed despite even VUs panicking → the fault was isolated.
        assert!(
            summary.iterations_completed > 0,
            "surviving VUs must keep completing despite peers panicking: {summary:?}"
        );
        // The 2 even VUs panicked and were isolated → counted degraded, so the run
        // is observably NOT clean (the soak-instrumentation the count exists for).
        assert_eq!(
            summary.vus_degraded, 2,
            "the 2 panicking VUs must be counted degraded: {summary:?}"
        );
    }

    /// A client whose `send` never resolves — models hung I/O (a server that
    /// accepts the connection but never responds). A VU issuing `http.get` against
    /// it parks mid-op forever; only the hard-cancellation tier can reclaim it.
    struct HangClient;
    impl HttpClient for HangClient {
        fn send(
            &self,
            _req: HttpRequest,
        ) -> impl Future<Output = anyhow::Result<HttpResponse>> + Send {
            async {
                std::future::pending::<()>().await;
                unreachable!()
            }
        }
    }

    /// Slice-1 headline: the spawn model runs coroutine VUs on loop threads to a
    /// graceful stop, with **many `!Send` VUs sharing one loop thread**
    /// (`num_vus=6` pinned to `num_threads=2` ⇒ 3 VUs per thread — the crux of the
    /// pool-of-loops memory model, impossible under one-thread-per-VU). Asserts:
    /// (a) iterations were counted across threads; (b) graceful stop (returns near
    /// the deadline, not far past it); (c) executor tally == the `iterations`
    /// metric counter == `http_reqs` (each iteration does exactly one `http.get`)
    /// — the three lanes agree.
    #[test]
    fn constant_vus_spawn_model_runs_on_loop_threads_and_counts_locally() {
        let metrics = BuiltinMetrics::with_series(
            ["http_reqs{expected_response:true,method:GET,status:200}"],
            0,
        );
        let script = r#"
            export default function () {
                const r = http.get('http://x/');
                if (r.json().ok !== true) throw new Error('bad');
            }
        "#;

        let summary = run_constant_vus_on(
            2, // pinned: 6 VUs / 2 threads ⇒ 3 !Send VUs per loop thread
            script.to_string(),
            6,
            Duration::from_millis(200),
            Arc::new(Mock200),
            Backpressure::new(32),
            metrics.clone(),
            CancellationToken::new(),
            Duration::from_secs(5),
        );

        // (a) Real work happened — with 6 VUs and near-instant http over 200 ms
        // this is comfortably in the hundreds; assert a floor well above the VU
        // count so "each VU ran many iterations" is proven, not just "ran once".
        assert!(
            summary.iterations_completed >= 60,
            "expected many iterations across 6 VUs, got {}",
            summary.iterations_completed
        );
        assert_eq!(summary.iterations_dropped, 0, "constant-vus never drops");

        // (b) Graceful stop: finished near the 200 ms deadline (each VU completes
        // its in-flight iteration then stops at the boundary), not far past it.
        assert!(
            summary.duration >= Duration::from_millis(190)
                && summary.duration < Duration::from_millis(800),
            "expected graceful stop near the 200 ms deadline, got {:?}",
            summary.duration
        );

        // (c) The three lanes agree: the executor's own tally, the coroutine-side
        // `iterations` counter, and `http_reqs` (one GET per iteration) are equal.
        let iterations_metric = metrics.registry.counter_get("iterations") as u64;
        let http_reqs = metrics
            .registry
            .counter_get("http_reqs{expected_response:true,method:GET,status:200}")
            as u64;
        assert_eq!(
            iterations_metric, summary.iterations_completed,
            "iterations metric (coroutine lane) must equal the executor tally"
        );
        assert_eq!(
            http_reqs, summary.iterations_completed,
            "one http.get per iteration ⇒ http_reqs == iterations_completed"
        );
        // iteration_duration trend was recorded too (parity with the sync VU).
        assert!(
            metrics.registry.trend_stats("iteration_duration").is_some(),
            "iteration_duration trend must be recorded on the coroutine path"
        );
    }

    /// Discriminating outcome test (finding #2): a script that does `http.get`
    /// and THEN throws every 3rd iteration. Because the request is recorded
    /// coroutine-side before the throw, `http_reqs` counts EVERY attempt while the
    /// pool tally + the `iterations` metric count only *completed* ones. So they
    /// must diverge: `iterations_completed < http_reqs` (≈ 2/3 of it). If the tally
    /// wrongly counted `Errored` too, the two would be equal — this is the only
    /// test that exercises the count-only-Completed branch (pool.rs).
    #[test]
    fn errored_iterations_are_not_counted_but_their_requests_are() {
        let metrics = BuiltinMetrics::with_series(
            ["http_reqs{expected_response:true,method:GET,status:200}"],
            0,
        );
        // Per-VU `globalThis.__n` persists across iterations (long-lived VU).
        let script = r#"
            export default function () {
                globalThis.__n = (globalThis.__n || 0) + 1;
                http.get('http://x/');           // recorded BEFORE any throw
                if (globalThis.__n % 3 === 0) throw new Error('every third');
            }
        "#;

        let summary = run_constant_vus_on(
            2,
            script.to_string(),
            4,
            Duration::from_millis(200),
            Arc::new(Mock200),
            Backpressure::new(16),
            metrics.clone(),
            CancellationToken::new(),
            Duration::from_secs(5),
        );

        let iterations_metric = metrics.registry.counter_get("iterations") as u64;
        let http_reqs = metrics
            .registry
            .counter_get("http_reqs{expected_response:true,method:GET,status:200}")
            as u64;

        assert!(
            summary.iterations_completed > 0,
            "some iterations completed"
        );
        // Every iteration (incl. thrown ones) issued exactly one GET, so http_reqs
        // == total attempts > completed. This is the discriminating assertion.
        assert!(
            summary.iterations_completed < http_reqs,
            "thrown iterations must NOT be counted: completed {} should be < http_reqs {}",
            summary.iterations_completed,
            http_reqs
        );
        // ~2/3 complete (every 3rd throws) — comfortably above half.
        assert!(
            summary.iterations_completed >= http_reqs / 2,
            "≈2/3 of attempts complete: completed {} vs http_reqs {}",
            summary.iterations_completed,
            http_reqs
        );
        // Three lanes still agree on the completed-only count.
        assert_eq!(
            iterations_metric, summary.iterations_completed,
            "iterations metric (coroutine lane) counts completed only, == executor tally"
        );
        // Conservation for constant-vus: every attempt did exactly one http.get and
        // ended completed or errored (nothing dropped/interrupted), so the two lanes
        // sum to http_reqs. This is where the errored lane earns its keep.
        assert!(summary.iterations_errored > 0, "every 3rd iteration throws");
        assert_eq!(
            summary.iterations_completed + summary.iterations_errored,
            http_reqs,
            "completed {} + errored {} should equal http_reqs {http_reqs}",
            summary.iterations_completed,
            summary.iterations_errored
        );
    }

    /// Cancellation (graceful, at the boundary): a token cancelled early stops the
    /// run well before the nominal duration. VUs stop at the next
    /// `IterationBoundary` — no force-unwind (that hard tier is a later slice).
    #[test]
    fn cancel_stops_the_run_at_the_next_boundary() {
        let metrics = BuiltinMetrics::new();
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        // Cancel after 60 ms from another thread.
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            cancel2.cancel();
        });

        let summary = run_constant_vus_on(
            2,
            "export default function () { http.get('http://x/'); }".to_string(),
            4,
            Duration::from_secs(30), // long nominal duration; cancel cuts it short
            Arc::new(Mock200),
            Backpressure::new(16),
            metrics,
            cancel,
            Duration::from_secs(5),
        );

        assert!(
            summary.duration < Duration::from_secs(2),
            "cancel should stop the run well before the 30 s duration, got {:?}",
            summary.duration
        );
        assert!(
            summary.iterations_completed > 0,
            "some iterations ran before cancel"
        );
    }

    /// Degenerate input: zero VUs ⇒ no loop threads, an immediate empty summary.
    #[test]
    fn zero_vus_is_an_immediate_empty_run() {
        let summary = run_constant_vus_on(
            0,
            "export default function () {}".to_string(),
            0,
            Duration::from_millis(50),
            Arc::new(Mock200),
            Backpressure::new(4),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        assert_eq!(summary.iterations_completed, 0);
        assert_eq!(summary.iterations_dropped, 0);
    }

    // --- arrival-rate coordinator ------------------------------------------

    /// Drop-accounting bar (no-drop half): with an ample pool of fast VUs the
    /// coordinator never finds the idle set empty at an arrival, so ZERO drops, and
    /// the completed count lands on the curve integral (50/s × 0.4 s ≈ 20). Fast
    /// http (instant mock) ⇒ each dispatched VU is back in the idle set long before
    /// the next arrival.
    #[test]
    fn arrival_rate_ample_pool_no_drops_and_hits_integral() {
        let curve = ArrivalCurve::constant(50, Duration::from_secs(1), Duration::from_millis(400));
        let integral = curve.expected_arrivals(Duration::from_millis(400)); // ≈ 20
        let summary = run_arrival_rate_on(
            2,
            "export default function () { http.get('http://x/'); }".to_string(),
            20, // ample
            curve,
            Arc::new(Mock200),
            Backpressure::new(64),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        assert_eq!(
            summary.iterations_dropped, 0,
            "ample fast pool must not drop"
        );
        // completed ≈ integral (a small tail either way for the final tick).
        let lo = (integral as u64).saturating_sub(6);
        let hi = integral as u64 + 3;
        assert!(
            (lo..=hi).contains(&summary.iterations_completed),
            "completed {} should land near the integral {integral:.1}",
            summary.iterations_completed
        );
    }

    /// Drop-accounting bar (the crux) + integral-total equivalence: 2 VUs each
    /// running a 50 ms iteration cannot sustain 100/s, so the coordinator finds the
    /// idle set empty at many arrivals ⇒ real drops. AND every arrival slot is
    /// accounted: completed + dropped ≈ the curve integral (100/s × 0.3 s ≈ 30) —
    /// idle-empty ⟺ pool-exhausted, nothing lost. This is the drop-accounting
    /// equivalence the coordinator exists to preserve; completed/dropped pull
    /// apart here as they never did in slice 1.
    #[test]
    fn arrival_rate_saturated_drops_and_total_equals_integral() {
        let curve = ArrivalCurve::constant(100, Duration::from_secs(1), Duration::from_millis(300));
        let integral = curve.expected_arrivals(Duration::from_millis(300)); // ≈ 30
        let summary = run_arrival_rate_on(
            2,
            "export default function () { sleep(0.05); }".to_string(), // 50 ms/iter
            2,                                                         // saturated: 2 VUs vs 100/s
            curve,
            Arc::new(Mock200),
            Backpressure::new(16),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_secs(5),
        );

        assert!(
            summary.iterations_completed > 0,
            "some iterations completed"
        );
        assert!(
            summary.iterations_dropped > 0,
            "2 slow VUs vs 100/s must drop, got 0 (completed {})",
            summary.iterations_completed
        );
        // No throw in this script ⇒ the errored bucket is empty, and graceful stop
        // interrupts nothing.
        assert_eq!(summary.iterations_errored, 0);
        assert_eq!(summary.iterations_interrupted, 0);
        // Every arrival is accounted for: completed + dropped ≈ integral. Small
        // tail for the boundary tick.
        let total = summary.iterations_completed + summary.iterations_dropped;
        let lo = (integral as u64).saturating_sub(3);
        let hi = integral as u64 + 3;
        assert!(
            (lo..=hi).contains(&total),
            "completed {} + dropped {} = {total} should equal the integral {integral:.1} \
             (idle-empty ⟺ pool-exhausted — every arrival dispatched or dropped)",
            summary.iterations_completed,
            summary.iterations_dropped
        );
    }

    /// Three-way conservation (slice-2 finding 1): a script that is BOTH slow
    /// (drops) AND throws every 3rd iteration (errors). All three buckets are
    /// non-empty and they conserve: completed + dropped + errored ≈ the integral.
    /// If errored iterations fell out of the accounting (the gap this closes),
    /// completed + dropped would under-sum the integral by the error count.
    /// interrupted stays 0 — graceful stop force-unwinds nothing.
    #[test]
    fn arrival_rate_mixed_outcomes_conserve_three_ways() {
        let curve = ArrivalCurve::constant(100, Duration::from_secs(1), Duration::from_millis(300));
        let integral = curve.expected_arrivals(Duration::from_millis(300)); // ≈ 30
        let script = r#"
            export default function () {
                globalThis.__n = (globalThis.__n || 0) + 1;
                sleep(0.03);                       // 30 ms ⇒ 2 VUs can't sustain 100/s
                if (globalThis.__n % 3 === 0) throw new Error('every third');
            }
        "#;
        let summary = run_arrival_rate_on(
            2,
            script.to_string(),
            2, // saturated
            curve,
            Arc::new(Mock200),
            Backpressure::new(16),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_secs(5),
        );

        assert!(
            summary.iterations_completed > 0,
            "some completed: {summary:?}"
        );
        assert!(summary.iterations_dropped > 0, "some dropped: {summary:?}");
        assert!(summary.iterations_errored > 0, "some errored: {summary:?}");
        assert_eq!(
            summary.iterations_interrupted, 0,
            "graceful stop interrupts nothing"
        );

        let total =
            summary.iterations_completed + summary.iterations_dropped + summary.iterations_errored;
        let lo = (integral as u64).saturating_sub(3);
        let hi = integral as u64 + 3;
        assert!(
            (lo..=hi).contains(&total),
            "completed {} + dropped {} + errored {} = {total} should conserve to the \
             integral {integral:.1}",
            summary.iterations_completed,
            summary.iterations_dropped,
            summary.iterations_errored
        );
    }

    /// Startup robustness (slice-2 finding 3): a token already cancelled when the
    /// coordinator reaches its startup collection must break out and return
    /// cleanly — NOT block forever in the wait-for-N-idle loop. Same exit path a
    /// VU dying before its first idle report takes (the deadlock this closes). The
    /// run terminates; it does not hang.
    #[test]
    fn arrival_startup_cancelled_returns_without_hang() {
        let cancel = CancellationToken::new();
        cancel.cancel(); // pre-cancelled
        let summary = run_arrival_rate_on(
            2,
            "export default function () { http.get('http://x/'); }".to_string(),
            4,
            ArrivalCurve::constant(50, Duration::from_secs(1), Duration::from_secs(10)),
            Arc::new(Mock200),
            Backpressure::new(16),
            BuiltinMetrics::new(),
            cancel,
            Duration::from_secs(5),
        );
        // Cancelled before the clock started ⇒ no arrivals, an empty summary, and
        // (the point) the call RETURNED rather than deadlocking.
        assert_eq!(summary.iterations_completed, 0);
        assert_eq!(summary.iterations_dropped, 0);
        assert!(summary.duration < Duration::from_secs(1));
    }

    /// Four-way conservation with the HARD tier (slice 3b): every VU issues an
    /// `http.get` against a client that never responds, so each parks mid-op
    /// forever. Graceful stop can't reclaim them (they never reach a boundary);
    /// only the watchdog's `force_unwind` at `graceful_stop` does — counting each
    /// as INTERRUPTED, not errored. Asserts (a) the run TERMINATES at all (proof
    /// force_unwind reclaims a coroutine parked inside QuickJS C frames — the join
    /// would hang forever otherwise); (b) both VUs are interrupted, nothing
    /// completed/errored; (c) four-way conservation: the remaining arrivals dropped
    /// (no idle VU), so completed + dropped + errored + interrupted == integral.
    #[test]
    fn arrival_rate_hung_vus_interrupted_and_conserve_four_ways() {
        let curve = ArrivalCurve::constant(100, Duration::from_secs(1), Duration::from_millis(200));
        let integral = curve.expected_arrivals(Duration::from_millis(200)); // ≈ 20
        let summary = run_arrival_rate_on(
            2,
            "export default function () { http.get('http://hang/'); }".to_string(),
            2, // both VUs will hang on their first dispatch
            curve,
            Arc::new(HangClient),
            Backpressure::new(16),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_millis(150), // short graceful stop → fast force_unwind
        );

        // (a) We reached this line ⇒ the loop-thread join returned ⇒ force_unwind
        // reclaimed the two coroutines parked mid-http.get.
        // (b) Nothing finished; both VUs were force-unwound → interrupted.
        assert_eq!(
            summary.iterations_completed, 0,
            "hung client completes nothing"
        );
        assert_eq!(summary.iterations_errored, 0, "hung ≠ errored");
        assert_eq!(
            summary.iterations_interrupted, 2,
            "both VUs hung mid-op and were force_unwound as interrupted: {summary:?}"
        );
        assert!(
            summary.iterations_dropped > 0,
            "arrivals past the 2 hung VUs had no idle VU → dropped: {summary:?}"
        );
        // (c) Four-way conservation.
        let total = summary.iterations_completed
            + summary.iterations_dropped
            + summary.iterations_errored
            + summary.iterations_interrupted;
        let lo = (integral as u64).saturating_sub(3);
        let hi = integral as u64 + 3;
        assert!(
            (lo..=hi).contains(&total),
            "completed {} + dropped {} + errored {} + interrupted {} = {total} should \
             conserve to the integral {integral:.1}",
            summary.iterations_completed,
            summary.iterations_dropped,
            summary.iterations_errored,
            summary.iterations_interrupted
        );
    }

    /// Constant-vus hard tier: a VU stuck on hung I/O past the duration must NOT
    /// hang the run — the watchdog force_unwinds it (counted interrupted) so the
    /// join returns. Without the hard tier this test would deadlock.
    #[test]
    fn constant_vus_hung_vu_is_force_unwound_not_a_deadlock() {
        let summary = run_constant_vus_on(
            1,
            "export default function () { http.get('http://hang/'); }".to_string(),
            1,
            Duration::from_millis(100), // duration
            Arc::new(HangClient),
            Backpressure::new(4),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_millis(100), // graceful stop
        );
        // Reaching here at all is the assertion: the run terminated. The stuck VU
        // is accounted as interrupted, not completed/errored.
        assert_eq!(summary.iterations_completed, 0);
        assert_eq!(summary.iterations_errored, 0);
        assert_eq!(
            summary.iterations_interrupted, 1,
            "the hung VU was force-unwound"
        );
    }

    /// #11 CPU-interrupt through the production executor: a VU spinning in
    /// `while(true){}` (uninterruptible by force_unwind — no suspend point) is
    /// broken by the CPU-interrupt handler when the WATCHDOG fires the hard token,
    /// counted Interrupted (not errored), and the run terminates instead of
    /// deadlocking on the wedged loop thread.
    #[test]
    fn constant_vus_cpu_spin_interrupted_via_watchdog_not_deadlock() {
        let summary = run_constant_vus_on(
            1,
            "export default function () { while (true) {} }".to_string(),
            1,
            Duration::from_millis(80), // duration
            Arc::new(Mock200),
            Backpressure::new(4),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_millis(80), // graceful stop → watchdog fires hard ~160ms
        );
        // Reaching here = the CPU-interrupt broke the runaway loop (else deadlock).
        assert_eq!(summary.iterations_completed, 0);
        assert_eq!(
            summary.iterations_errored, 0,
            "a shutdown interrupt is NOT an error"
        );
        assert_eq!(
            summary.iterations_interrupted, 1,
            "the spinning VU was interrupted"
        );
    }

    /// #11 four-way conservation with CPU-interrupt (design note 3): 2 VUs (one per
    /// pinned thread) each spin forever, so the coordinator dispatches both then
    /// finds the idle set empty ⇒ the rest drop. Both spinners are interrupted (not
    /// errored), and completed + dropped + errored + interrupted == integral holds
    /// — the invariant that silently breaks if an interrupt-throw leaks into errored.
    #[test]
    fn arrival_rate_cpu_spin_conserves_four_ways_with_interrupt() {
        let curve = ArrivalCurve::constant(100, Duration::from_secs(1), Duration::from_millis(150));
        let integral = curve.expected_arrivals(Duration::from_millis(150)); // ≈ 15
        let summary = run_arrival_rate_on(
            2, // 1 VU per thread ⇒ each spins independently (no intra-thread wedge)
            "export default function () { while (true) {} }".to_string(),
            2,
            curve,
            Arc::new(Mock200),
            Backpressure::new(8),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_millis(100),
        );
        assert_eq!(summary.iterations_completed, 0);
        assert_eq!(
            summary.iterations_errored, 0,
            "spin-interrupt is not an error"
        );
        assert_eq!(
            summary.iterations_interrupted, 2,
            "both spinning VUs interrupted, not errored: {summary:?}"
        );
        assert!(
            summary.iterations_dropped > 0,
            "arrivals past the 2 spinners dropped"
        );
        let total = summary.iterations_completed
            + summary.iterations_dropped
            + summary.iterations_errored
            + summary.iterations_interrupted;
        let lo = (integral as u64).saturating_sub(3);
        let hi = integral as u64 + 3;
        assert!(
            (lo..=hi).contains(&total),
            "four-way conservation with interrupt: {total} vs integral {integral:.1} ({summary:?})"
        );
    }

    /// ws-abort gate (slice 3b): a VU parked in a `ws.connect` recv loop — live ws
    /// read/write tasks, socket, and the sibling session registry all on its
    /// coroutine stack — is force_unwound at the hard deadline. Proves that path
    /// tears down CLEANLY (no abort/hang) through the production executor: the
    /// coroutine's Context drop runs `WsSession::drop`, aborting the read/write
    /// tasks. The server thread joins once the client side tore the socket down —
    /// the end-to-end signal the VU was fully reclaimed.
    #[test]
    fn constant_vus_ws_blocked_vu_force_unwound_cleanly() {
        use futures_util::StreamExt;
        use tokio::net::TcpListener;

        // WS server: accept one conn, never send, hold until the client drops.
        let (addr_tx, addr_rx) = std::sync::mpsc::channel();
        let server = thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                addr_tx.send(listener.local_addr().unwrap()).unwrap();
                if let Ok((stream, _)) = listener.accept().await {
                    if let Ok(ws) = tokio_tungstenite::accept_async(stream).await {
                        let (_w, mut r) = ws.split();
                        // Never send; loop until the client disconnects (read yields
                        // None) — which happens when its aborted tasks drop the socket.
                        while let Some(Ok(m)) = r.next().await {
                            if m.is_close() {
                                break;
                            }
                        }
                    }
                }
            });
        });
        let addr = addr_rx.recv().unwrap();

        // The recv loop waits forever (no message, no close) → the VU never returns
        // from ws.connect → force_unwound at the hard deadline.
        let script = format!(
            r#"export default function () {{
                ws.connect('ws://{addr}/', function (socket) {{
                    socket.on('message', function () {{}});
                }});
            }}"#
        );
        let summary = run_constant_vus_on(
            1,
            script,
            1,
            Duration::from_millis(150),
            Arc::new(Mock200),
            Backpressure::new(4),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_millis(100),
        );
        assert_eq!(
            summary.iterations_interrupted, 1,
            "ws-blocked VU must be force-unwound as interrupted: {summary:?}"
        );
        // The server thread returns only once the client tore the socket down —
        // i.e. the force_unwound VU's ws tasks/socket were dropped, not leaked.
        server
            .join()
            .expect("ws server thread joins ⇒ client fully torn down");
    }

    /// Ramp integral parity (mirrors the sync `ramp_matches_integral_count`): a
    /// 0→100/s ramp over 0.3 s integrates to ≈15; with ample fast VUs the completed
    /// count lands there — the coroutine coordinator honors the SAME `ArrivalCurve`
    /// integral as the sync executor, so arrival instants match by construction.
    #[test]
    fn arrival_rate_ramp_completed_lands_on_integral() {
        use k6_core::config::Stage;
        let curve = ArrivalCurve::new(
            0,
            &[Stage {
                duration: Duration::from_millis(300),
                target: 100,
            }],
            Duration::from_secs(1),
        );
        let integral = curve.expected_arrivals(Duration::from_millis(300)); // ≈ 15
        let summary = run_arrival_rate_on(
            2,
            "export default function () { http.get('http://x/'); }".to_string(),
            30, // ample
            curve,
            Arc::new(Mock200),
            Backpressure::new(64),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        assert_eq!(
            summary.iterations_dropped, 0,
            "ample pool ⇒ no drops on the ramp"
        );
        let lo = (integral as u64).saturating_sub(6);
        let hi = integral as u64 + 3;
        assert!(
            (lo..=hi).contains(&summary.iterations_completed),
            "ramp completed {} should land near the integral {integral:.1}",
            summary.iterations_completed
        );
    }

    // --- per-vu-iterations + shared-iterations ------------------------------

    /// per-vu-iterations: each of 3 VUs runs exactly 4 iterations ⇒ 12 total, none
    /// dropped (ample duration). Conservation: completed + errored + interrupted +
    /// dropped == planned (12).
    #[test]
    fn per_vu_iterations_each_vu_runs_its_quota() {
        let summary = run_per_vu_iterations(
            "export default function () { http.get('http://x/'); }".to_string(),
            3,
            4,
            Duration::from_secs(30), // ample: the quota, not the clock, bounds it
            Arc::new(Mock200),
            Backpressure::new(16),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        assert_eq!(
            summary.iterations_completed, 12,
            "3 VUs × 4 = 12: {summary:?}"
        );
        assert_eq!(
            summary.iterations_dropped, 0,
            "the quota was met, nothing dropped"
        );
        assert_eq!(summary.iterations_errored, 0);
        assert_eq!(summary.iterations_interrupted, 0);
    }

    /// per-vu-iterations with a max-duration cutoff: a slow script (sleep) can't
    /// finish the quota in time ⇒ the unrun per-VU iterations are dropped, and
    /// completed + dropped == planned.
    #[test]
    fn per_vu_iterations_maxduration_cutoff_drops_the_rest() {
        let planned = 2u64 * 100; // 2 VUs × 100 quota
        let summary = run_per_vu_iterations(
            "export default function () { sleep(0.02); }".to_string(), // 20 ms/iter
            2,
            100,                        // unreachable in the window
            Duration::from_millis(150), // ~7 iters/VU possible
            Arc::new(Mock200),
            Backpressure::new(8),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_millis(100),
        );
        assert!(summary.iterations_completed > 0, "some ran: {summary:?}");
        assert!(
            summary.iterations_dropped > 0,
            "the quota couldn't be met: {summary:?}"
        );
        let total = summary.iterations_completed
            + summary.iterations_dropped
            + summary.iterations_errored
            + summary.iterations_interrupted;
        assert_eq!(
            total, planned,
            "completed+dropped+errored+interrupted == planned"
        );
    }

    /// shared-iterations: 4 VUs draw from a shared budget of 20 ⇒ exactly 20 run,
    /// none dropped (ample duration). Faster VUs do more, but the total is the
    /// budget. Conservation: the four lanes sum to the budget.
    #[test]
    fn shared_iterations_budget_is_fully_drawn() {
        let summary = run_shared_iterations(
            "export default function () { http.get('http://x/'); }".to_string(),
            4,
            20,
            Duration::from_secs(30),
            Arc::new(Mock200),
            Backpressure::new(16),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        assert_eq!(
            summary.iterations_completed, 20,
            "budget of 20 fully drawn: {summary:?}"
        );
        assert_eq!(summary.iterations_dropped, 0);
        let total = summary.iterations_completed
            + summary.iterations_dropped
            + summary.iterations_errored
            + summary.iterations_interrupted;
        assert_eq!(total, 20, "the four lanes conserve to the shared budget");
    }

    /// shared-iterations three-way conservation: a script that throws every 3rd
    /// iteration ⇒ the 20-iteration budget splits across completed and errored,
    /// with the budget still fully drawn (nothing dropped). Locks that an errored
    /// claim is still an attempt (not re-dropped) — completed + errored == budget.
    #[test]
    fn shared_iterations_errored_claims_still_consume_budget() {
        let metrics = BuiltinMetrics::new();
        let summary = run_shared_iterations(
            r#"export default function () {
                globalThis.__n = (globalThis.__n || 0) + 1;
                if (globalThis.__n % 3 === 0) throw new Error('third');
            }"#
            .to_string(),
            2,
            20,
            Duration::from_secs(30),
            Arc::new(Mock200),
            Backpressure::new(8),
            metrics,
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        assert!(summary.iterations_errored > 0, "some threw: {summary:?}");
        assert_eq!(summary.iterations_dropped, 0, "the budget was fully drawn");
        assert_eq!(
            summary.iterations_completed + summary.iterations_errored,
            20,
            "completed + errored == budget (an errored claim is an attempt): {summary:?}"
        );
    }

    /// ramping-vus: ramp 0→4→0 over 100 ms + 100 ms with 4 pre-allocated VUs. The
    /// active count follows the schedule (only `desired` VUs run at a time); the
    /// run does real work, never drops, and finishes near the schedule end (200 ms)
    /// — the controller fires the graceful stop, VUs stop at a boundary.
    #[test]
    fn ramping_vus_follows_the_schedule() {
        use k6_core::config::Stage;
        let schedule = VuRampSchedule::new(
            0,
            &[
                Stage {
                    duration: Duration::from_millis(100),
                    target: 4,
                }, // ramp up
                Stage {
                    duration: Duration::from_millis(100),
                    target: 0,
                }, // ramp down
            ],
        );
        let summary = run_ramping_vus(
            "export default function () { http.get('http://x/'); }".to_string(),
            4,
            schedule,
            Arc::new(Mock200),
            Backpressure::new(16),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_secs(5),
        );
        assert!(
            summary.iterations_completed > 0,
            "ramp did real work: {summary:?}"
        );
        assert_eq!(summary.iterations_dropped, 0, "ramping-vus never drops");
        assert_eq!(
            summary.iterations_interrupted, 0,
            "graceful stop interrupts nothing"
        );
        assert!(
            summary.duration >= Duration::from_millis(180)
                && summary.duration < Duration::from_millis(800),
            "run tracks the ~200 ms schedule then graceful-stops, got {:?}",
            summary.duration
        );
    }

    /// ramping-vus respects an early cancel: the controller fires the graceful stop
    /// and the run ends well before the (long) schedule.
    #[test]
    fn ramping_vus_early_cancel_stops_promptly() {
        use k6_core::config::Stage;
        let schedule = VuRampSchedule::new(
            0,
            &[Stage {
                duration: Duration::from_secs(30),
                target: 4,
            }],
        );
        let cancel = CancellationToken::new();
        let cancel2 = cancel.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel2.cancel();
        });
        let summary = run_ramping_vus(
            "export default function () { http.get('http://x/'); }".to_string(),
            4,
            schedule,
            Arc::new(Mock200),
            Backpressure::new(16),
            BuiltinMetrics::new(),
            cancel,
            Duration::from_secs(5),
        );
        assert!(
            summary.duration < Duration::from_secs(2),
            "cancel should cut the 30 s ramp short, got {:?}",
            summary.duration
        );
    }

    // --- waits and wakeups ---------------------------------------------------

    fn stage(ms: u64, target: u32) -> k6_core::config::Stage {
        k6_core::config::Stage {
            duration: Duration::from_millis(ms),
            target,
        }
    }

    /// Far enough away that a test which waits for it has visibly hung.
    const FAR: Duration = Duration::from_secs(3600);

    /// Each way that waiting for the VUs can end, with the VUs that did report kept.
    #[test]
    fn startup_ends_on_readiness_closure_cancellation_or_timeout() {
        let collect = |reports: usize, cancel: &CancellationToken, wait: Duration, close: bool| {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            for id in 0..reports {
                tx.send(id).unwrap();
            }
            let _open = (!close).then_some(tx);
            collect_ready_vus(&mut rx, 3, cancel, Instant::now() + wait)
        };
        let live = CancellationToken::new();
        assert_eq!(collect(3, &live, FAR, false), [0, 1, 2], "all ready");
        assert_eq!(collect(2, &live, FAR, true), [0, 1], "the third VU died");
        assert!(collect(0, &live, FAR, true).is_empty(), "every VU died");
        let short = Duration::from_millis(20);
        assert_eq!(collect(2, &live, short, false), [0, 1], "timed out");
        // Reports that are already there count even if the deadline has passed.
        assert_eq!(collect(3, &live, Duration::ZERO, false), [0, 1, 2]);

        let cancel = CancellationToken::new();
        let remote = cancel.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            remote.cancel();
        });
        let ready = collect(2, &cancel, FAR, false);
        assert_eq!(ready, [0, 1], "cancelled while waiting");
        canceller.join().unwrap();
    }

    /// VUs reporting idle while the coordinator waits must not advance the schedule.
    #[test]
    fn idle_reports_do_not_trigger_early_arrivals() {
        let (idle_tx, idle_rx) = tokio::sync::mpsc::unbounded_channel();
        let (run_tx, mut run_rx) = tokio::sync::mpsc::unbounded_channel();
        idle_tx.send(0).unwrap();
        // One arrival, due at the end of the 300 ms.
        let window = Duration::from_millis(300);
        let curve = ArrivalCurve::constant(1, window, window);
        let dropped = Arc::new(AtomicU64::new(0));
        let started = Instant::now();
        let coordinator = {
            let dropped = Arc::clone(&dropped);
            let cancel = CancellationToken::new();
            thread::spawn(move || run_coordinator(idle_rx, vec![run_tx], curve, 1, cancel, dropped))
        };
        while started.elapsed() < Duration::from_millis(200) {
            idle_tx.send(0).unwrap();
            assert!(run_rx.try_recv().is_err(), "dispatched early");
            thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(run_rx.blocking_recv(), Some(()));
        assert!(started.elapsed() >= window, "dispatched early");
        assert_eq!(run_rx.blocking_recv(), None, "exactly one arrival");
        coordinator.join().unwrap();
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }

    /// An arrival due exactly where a ramp down ends is dispatched there, not when
    /// the zero-rate stage after it ends.
    #[test]
    fn arrival_at_the_end_of_a_ramp_down_is_not_delayed() {
        for (start_rate, ramp, count, due_ms) in [
            (1, &[stage(410, 1), stage(1_180, 0)][..], 1, 1_590),
            (10, &[stage(2_600, 0)][..], 13, 2_600),
        ] {
            let (idle_tx, idle_rx) = tokio::sync::mpsc::unbounded_channel();
            let (run_tx, mut run_rx) = tokio::sync::mpsc::unbounded_channel();
            idle_tx.send(0).unwrap();
            let stages = [ramp, &[stage(60_000, 0)]].concat();
            let curve = ArrivalCurve::new(start_rate, &stages, Duration::from_secs(1));
            let cancel = CancellationToken::new();
            let started = Instant::now();
            let coordinator = {
                let (cancel, dropped) = (cancel.clone(), Arc::new(AtomicU64::new(0)));
                thread::spawn(move || {
                    run_coordinator(idle_rx, vec![run_tx], curve, 1, cancel, dropped)
                })
            };
            // End the run well before the zero-rate stage does.
            let due = Duration::from_millis(due_ms);
            let canceller = thread::spawn(move || {
                thread::sleep((due + Duration::from_secs(2)).saturating_sub(started.elapsed()));
                cancel.cancel();
            });
            let mut last = Duration::ZERO;
            let mut dispatched = 0;
            while run_rx.blocking_recv().is_some() {
                dispatched += 1;
                last = started.elapsed();
                idle_tx.send(0).unwrap();
            }
            canceller.join().unwrap();
            coordinator.join().unwrap();
            assert_eq!(dispatched, count, "{stages:?}");
            assert!(last >= due, "{stages:?}: dispatched early, at {last:?}");
        }
    }

    /// With no arrival due for an hour, only cancellation can end the run.
    #[test]
    fn cancel_ends_a_zero_rate_stage() {
        let cancel = CancellationToken::new();
        let remote = cancel.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            remote.cancel();
        });
        let summary = run_arrival_rate_on(
            1,
            "export default function () {}".to_string(),
            2,
            ArrivalCurve::constant(0, Duration::from_secs(1), FAR),
            Arc::new(Mock200),
            Backpressure::new(4),
            BuiltinMetrics::new(),
            cancel,
            Duration::from_secs(5),
        );
        canceller.join().unwrap();
        assert!(summary.duration < Duration::from_secs(5), "{summary:?}");
        assert_eq!(summary.iterations_completed, 0);
        assert_eq!(summary.iterations_dropped, 0);
    }

    /// Every scheduled arrival ends up in exactly one bucket, with no tolerance,
    /// across a pause, a jump in rate and a ramp down.
    #[test]
    fn every_scheduled_arrival_is_accounted_for_exactly() {
        let stages = [
            stage(100, 200),
            stage(60, 0),
            stage(60, 0),
            stage(0, 400),
            stage(100, 400),
            stage(100, 0),
        ];
        let curve = ArrivalCurve::new(100, &stages, Duration::from_secs(1));
        let scheduled = curve.expected_arrivals(curve.total_duration()) as u64;
        let script = r#"
            export default function () {
                globalThis.__n = (globalThis.__n || 0) + 1;
                if (globalThis.__n === 9) http.get('http://hang/');
                sleep(0.01);
                if (globalThis.__n % 3 === 0) throw new Error('every third');
            }
        "#;
        let summary = run_arrival_rate_on(
            2,
            script.to_string(),
            2,
            curve,
            Arc::new(HangClient),
            Backpressure::new(4),
            BuiltinMetrics::new(),
            CancellationToken::new(),
            Duration::from_millis(100),
        );
        assert!(summary.iterations_completed > 0, "{summary:?}");
        assert!(summary.iterations_dropped > 0, "{summary:?}");
        assert_eq!(
            summary.iterations_completed
                + summary.iterations_dropped
                + summary.iterations_errored
                + summary.iterations_interrupted,
            scheduled,
            "{summary:?}"
        );
    }

    /// A ramp step must signal only the VUs that it starts or stops. Signalling the
    /// others would wake every parked VU on every step.
    #[test]
    fn ramp_signals_only_the_vus_that_change() {
        let (wanted, mut vus): (Vec<_>, Vec<_>) =
            (0..6).map(|_| tokio::sync::watch::channel(false)).unzip();
        let run = |start: u32, stages: &[k6_core::config::Stage]| {
            let schedule = VuRampSchedule::new(start, stages);
            let cancel = CancellationToken::new();
            run_ramp_controller(&schedule, Instant::now(), &wanted, &cancel);
        };
        // VUs 0 and 1 run from the start, 2 and 3 join, and 4 and 5 are never used.
        run(2, &[stage(40, 4), stage(10, 4)]);
        let signalled: Vec<bool> = vus.iter().map(|vu| vu.has_changed().unwrap()).collect();
        assert_eq!(signalled, [true, true, true, true, false, false]);
        let active: Vec<bool> = vus.iter_mut().map(|vu| *vu.borrow_and_update()).collect();
        assert_eq!(active, signalled);

        // Scaling down stops the highest first and leaves the others alone.
        for vu in &wanted {
            vu.send_replace(false);
        }
        run(4, &[stage(40, 1), stage(10, 1)]);
        let active: Vec<bool> = vus.iter_mut().map(|vu| *vu.borrow_and_update()).collect();
        assert_eq!(active, [true, false, false, false, false, false]);
    }

    #[test]
    fn watchdog_fires_only_after_the_graceful_stop() {
        let grace = Duration::from_millis(60);
        let fired_after = |cancel: CancellationToken, run: Duration| {
            let token = CancellationToken::new();
            let start = Instant::now();
            let watchdog = spawn_hard_stop_watchdog_at(token.clone(), cancel, start + run, grace);
            assert_eq!(wait_until(start + FAR, token.cancelled()), Some(()));
            let elapsed = start.elapsed();
            watchdog.finish();
            elapsed
        };
        let run = Duration::from_millis(40);
        assert!(fired_after(CancellationToken::new(), run) >= run + grace);
        // Cancelling starts the graceful stop at once instead of in an hour.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let elapsed = fired_after(cancelled, FAR);
        assert!(elapsed >= grace && elapsed < FAR, "{elapsed:?}");
    }

    /// `finish` joins the watchdog, so it must wake it up in either phase.
    #[test]
    fn finishing_releases_the_watchdog_without_firing() {
        for cancel_first in [false, true] {
            let (token, cancel) = (CancellationToken::new(), CancellationToken::new());
            let deadline = Instant::now() + FAR;
            let watchdog =
                spawn_hard_stop_watchdog_at(token.clone(), cancel.clone(), deadline, FAR);
            if cancel_first {
                cancel.cancel();
                thread::sleep(Duration::from_millis(20));
            }
            watchdog.finish();
            assert!(!token.is_cancelled());
        }
    }
}
