mod analysis;
mod env;

use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio_util::sync::CancellationToken;

use k6_core::backpressure::Backpressure;
use k6_core::config::{self, ExecutorType, TestConfig};
use k6_core::executor::arrival::ArrivalCurve;
use k6_core::executor::vu_ramp::VuRampSchedule;
use k6_core::metrics::BuiltinMetrics;
use k6_js::coroutine_vu::{BatchLimits, VuSpec};
use k6_js::http_client::ReqwestHttpClient;
use k6_js::hyper_client::{AnyHttpClient, HyperHttpClient};
use k6_js::pool;
use k6_js::vu::{self, QuickJsVu};
use rquickjs::CatchResultExt;

// Serialize aggregate gauge updates so concurrent starts/stops cannot publish
// stale totals. The guard also releases a scenario's contribution on errors.
struct ScenarioVus {
    active: Arc<std::sync::Mutex<u32>>,
    metrics: BuiltinMetrics,
    count: u32,
}

impl ScenarioVus {
    fn new(active: Arc<std::sync::Mutex<u32>>, metrics: BuiltinMetrics, count: u32) -> Self {
        {
            let mut total = active.lock().unwrap();
            *total += count;
            metrics.set_vus(*total);
        }
        Self {
            active,
            metrics,
            count,
        }
    }
}

impl Drop for ScenarioVus {
    fn drop(&mut self) {
        let mut total = self.active.lock().unwrap();
        *total -= self.count;
        self.metrics.set_vus(*total);
    }
}

#[derive(Parser)]
#[command(name = "k6-rs", version, about)]
struct Cli {
    /// Enable the REST API at this address (e.g. 127.0.0.1:6565). Empty disables it.
    #[arg(long, short = 'a', global = true)]
    address: Option<String>,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run a k6 test script
    Run {
        /// Path to the test script
        script: String,

        /// Path to a JSON config file (same format as script options)
        #[arg(long)]
        config: Option<String>,

        /// Wait for REST resume before setup and execution.
        #[arg(long, short = 'p')]
        paused: bool,

        // --- Execution ---
        /// Number of virtual users (overrides script options)
        #[arg(long, short = 'u')]
        vus: Option<u32>,

        /// Test duration (e.g., "30s", "5m") (overrides script options)
        #[arg(long, short = 'd')]
        duration: Option<String>,

        /// Script total iteration limit (among all VUs), creates shared-iterations scenario
        #[arg(long, short = 'i')]
        iterations: Option<u32>,

        /// Add a ramping stage as duration:target (e.g., "1m:10"), repeatable
        #[arg(long = "stage", short = 's')]
        stages: Vec<String>,

        // --- Output ---
        /// Output plugin(s): json=file.json, csv=file.csv, influxdb=url, prometheus=url, duckdb=file.duckdb
        #[arg(long = "out", short = 'o')]
        outputs: Vec<String>,

        /// InfluxDB URL for metrics output (shorthand for --out influxdb=url)
        #[arg(long)]
        influxdb: Option<String>,

        /// Bounded channel capacity for the --out json event sink (CG-6).
        /// Drop-newest policy on overflow; per-metric drop counts are
        /// emitted to the `<path>.diagnostics.json` sidecar. Default
        /// 1_048_576 (~256 MB worst case at ~256 B/event).
        #[arg(long = "out-buffer-size")]
        out_buffer_size: Option<usize>,

        // --- HTTP & networking ---
        /// Skip verification of TLS certificates
        #[arg(long)]
        insecure_skip_tls_verify: bool,

        /// Disable keep-alive connections
        #[arg(long)]
        no_connection_reuse: bool,

        /// Don't reuse connections between iterations
        #[arg(long)]
        no_vu_connection_reuse: bool,

        /// Follow at most n redirects
        #[arg(long)]
        max_redirects: Option<u32>,

        /// User agent for HTTP requests
        #[arg(long)]
        user_agent: Option<String>,

        /// Log all HTTP requests and responses ("" or "full")
        #[arg(long)]
        http_debug: Option<String>,

        /// Limit requests per second (0 = unlimited)
        #[arg(long)]
        rps: Option<u32>,

        /// Throw warnings (like failed HTTP requests) as errors
        #[arg(long, short = 'w')]
        throw: bool,

        /// Read but don't process or save HTTP response bodies
        #[arg(long)]
        discard_response_bodies: bool,

        /// Blacklist IP ranges (CIDR), repeatable
        #[arg(long = "blacklist-ip")]
        blacklist_ips: Vec<String>,

        /// Block hostnames (supports * wildcards), repeatable
        #[arg(long)]
        block_hostnames: Vec<String>,

        /// Client IP ranges for outgoing requests (comma-separated)
        #[arg(long)]
        local_ips: Option<String>,

        /// DNS config as key=value pairs (e.g., "ttl=5m,select=random,policy=preferIPv4")
        #[arg(long)]
        dns: Option<String>,

        // --- Lifecycle & runtime ---
        /// Don't run setup()
        #[arg(long)]
        no_setup: bool,

        /// Don't run teardown()
        #[arg(long)]
        no_teardown: bool,

        /// Don't evaluate thresholds
        #[arg(long)]
        no_thresholds: bool,

        /// Don't show the summary at the end of the test
        #[arg(long)]
        no_summary: bool,

        /// Export end-of-test summary as JSON to file
        #[arg(long)]
        summary_export: Option<String>,

        /// Redirect console output to file path
        #[arg(long)]
        console_output: Option<String>,

        /// Add/override environment variable as VAR=value, repeatable
        #[arg(long = "env", short = 'e')]
        envs: Vec<String>,

        /// Add a tag applied to all samples as name=value, repeatable
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
}

/// Parsed CLI overrides that map to TestConfig fields.
struct CliOverrides {
    address: Option<String>,
    paused: bool,
    vus: Option<u32>,
    duration: Option<String>,
    iterations: Option<u32>,
    stages: Vec<String>,
    insecure_skip_tls_verify: bool,
    no_connection_reuse: bool,
    no_vu_connection_reuse: bool,
    max_redirects: Option<u32>,
    user_agent: Option<String>,
    http_debug: Option<String>,
    rps: Option<u32>,
    throw: bool,
    discard_response_bodies: bool,
    blacklist_ips: Vec<String>,
    block_hostnames: Vec<String>,
    local_ips: Option<String>,
    dns: Option<String>,
    no_setup: bool,
    no_teardown: bool,
    no_thresholds: bool,
    no_summary: bool,
    summary_export: Option<String>,
    console_output: Option<String>,
    envs: Vec<String>,
    tags: Vec<String>,
    out_buffer_size: Option<usize>,
}

fn main() -> Result<()> {
    let result = build_runtime()?.block_on(async_main());
    if let Err(error) = &result
        && error.downcast_ref::<config::UnknownExecutor>().is_some()
    {
        eprintln!("Error: {error:#}");
        // k6 v2.0.0: InvalidConfig during script initialization.
        std::process::exit(104);
    }
    result
}

/// Build the CLI runtime. Blocking workers host executor coordinators and
/// isolated lifecycle calls; VUs themselves share the coroutine pool's pinned
/// loop threads. Preserve the existing lazy blocking-worker ceiling.
fn build_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .max_blocking_threads(16_384)
        .build()
        .context("failed to build tokio runtime")
}

async fn async_main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Run {
            script,
            paused,
            config,
            vus,
            duration,
            iterations,
            stages,
            mut outputs,
            influxdb,
            out_buffer_size,
            insecure_skip_tls_verify,
            no_connection_reuse,
            no_vu_connection_reuse,
            max_redirects,
            user_agent,
            http_debug,
            rps,
            throw,
            discard_response_bodies,
            blacklist_ips,
            block_hostnames,
            local_ips,
            dns,
            no_setup,
            no_teardown,
            no_thresholds,
            no_summary,
            summary_export,
            console_output,
            envs,
            tags,
        } => {
            // --influxdb=URL is shorthand for --out influxdb=URL
            if let Some(url) = influxdb {
                outputs.push(format!("influxdb={url}"));
            }
            let overrides = CliOverrides {
                address: cli
                    .address
                    .or_else(|| std::env::var("K6_ADDRESS").ok())
                    .filter(|s| !s.is_empty()),
                paused: paused || std::env::var("K6_PAUSED").as_deref() == Ok("true"),
                vus,
                duration,
                iterations,
                stages,
                insecure_skip_tls_verify,
                no_connection_reuse,
                no_vu_connection_reuse,
                max_redirects,
                user_agent,
                http_debug,
                rps,
                throw,
                discard_response_bodies,
                blacklist_ips,
                block_hostnames,
                local_ips,
                dns,
                no_setup,
                no_teardown,
                no_thresholds,
                no_summary,
                summary_export,
                console_output,
                envs,
                tags,
                out_buffer_size,
            };
            run_test(&script, config.as_deref(), overrides, &outputs).await
        }
    }
}

async fn run_test(
    script_path: &str,
    config_path: Option<&str>,
    cli: CliOverrides,
    output_specs: &[String],
) -> Result<()> {
    // Read and prepare the script, resolving local imports relative to script directory
    let raw_script =
        std::fs::read_to_string(script_path).with_context(|| format!("reading {script_path}"))?;
    let script_dir = std::path::Path::new(script_path)
        .parent()
        .map(|p| p.to_path_buf());
    let script = vu::prepare_script_with_dir(&raw_script, script_dir.as_deref());

    // Resolve env vars before option extraction because script options are
    // often derived from __ENV at init time.
    let script_dotenv_dir = std::path::Path::new(script_path)
        .parent()
        .unwrap_or(std::path::Path::new("."));
    let cwd = std::env::current_dir().context("reading current directory")?;
    let script_dotenv_dir_abs = if script_dotenv_dir.is_absolute() {
        script_dotenv_dir.to_path_buf()
    } else {
        cwd.join(script_dotenv_dir)
    };
    let env_vars = if cwd == script_dotenv_dir_abs {
        env::resolve_env_vars(&cli.envs, &cwd, &mut std::io::stderr())?
    } else {
        env::resolve_env_vars_from_dirs(
            &cli.envs,
            &[&cwd, &script_dotenv_dir_abs],
            &mut std::io::stderr(),
        )?
    };

    // Extract options from the script by evaluating it in a temporary context.
    let script_options = extract_options(&script, &env_vars)?;

    // Merge config file options (lowest priority) with script options (higher priority)
    let options = if let Some(path) = config_path {
        let config_json =
            std::fs::read_to_string(path).with_context(|| format!("reading config file {path}"))?;
        let config_value: serde_json::Value = serde_json::from_str(&config_json)
            .with_context(|| format!("parsing config file {path}"))?;
        merge_json(config_value, script_options)
    } else {
        script_options
    };

    // Parse config, apply CLI overrides (CLI has highest priority)
    let mut test_config = config::parse_options(&options)?;

    // Parse --tag flags into run-level tags
    let run_tags: std::collections::HashMap<String, String> = cli
        .tags
        .iter()
        .map(|s| {
            let (k, v) = s
                .split_once('=')
                .with_context(|| format!("invalid --tag format '{s}', expected name=value"))?;
            anyhow::ensure!(!k.is_empty(), "empty tag name in --tag '{s}'");
            anyhow::ensure!(!v.is_empty(), "empty tag value in --tag '{s}'");
            Ok((k.to_string(), v.to_string()))
        })
        .collect::<Result<std::collections::HashMap<_, _>>>()?;

    apply_cli_overrides(&mut test_config, &cli, &run_tags)?;

    // Run static analysis
    let max_vus: u32 = test_config
        .scenarios
        .values()
        .map(|s| scenario_max_vus(&s.executor))
        .sum();

    let lint_warnings =
        analysis::script_lint::lint_script(&script, max_vus, test_config.discard_response_bodies);
    if !lint_warnings.is_empty() {
        eprint!("{}", analysis::script_lint::format_warnings(&lint_warnings));
    }

    // Initialize output plugins
    let mut output_plugins: Vec<Box<dyn k6_core::output::Output>> = Vec::new();
    for spec in output_specs {
        let (name, arg) = k6_core::output::parse_out_flag(spec);
        let mut plugin =
            k6_core::output::create_output_with_buffer_size(name, arg, cli.out_buffer_size)?;
        plugin.start()?;
        output_plugins.push(plugin);
    }

    // Print banner
    print_banner(&test_config, script_path, &output_plugins);

    // Create HTTP client and shared metrics.
    // The hyper-level client is the default: it captures DNS/TCP/sending
    // phase timings and exact wire-byte counts that reqwest's high-level
    // API can't surface, matching upstream k6's timing model more closely,
    // and it carries ~20µs/req less fixed overhead on localhost (measured
    // 2026-07-09). It has full network parity (HTTPS/HTTP2, proxy,
    // redirects, localIPs). Set K6RS_HTTP_CLIENT=reqwest to fall back to
    // the reqwest client.
    let use_reqwest_client = std::env::var("K6RS_HTTP_CLIENT").as_deref() == Ok("reqwest");
    let client = Arc::new(if use_reqwest_client {
        AnyHttpClient::Reqwest(ReqwestHttpClient::from_config(&test_config)?)
    } else {
        AnyHttpClient::Hyper(HyperHttpClient::from_config(&test_config)?)
    });
    if test_config.insecure_skip_tls_verify {
        eprintln!(
            "warning: insecureSkipTLSVerify disables TLS certificate verification for this run"
        );
    }
    let handle = tokio::runtime::Handle::current();
    let cancel = CancellationToken::new();
    let metrics = BuiltinMetrics::new();

    // CG-6: install any output-provided event sinks on the metrics
    // registry so per-sample emission flows to the JSON event stream.
    // Snapshot-only outputs return None and are skipped. The OnceLock
    // accepts a single install; if multiple sinks ever needed to coexist
    // we'd build a fan-out wrapper, but today only `--out json` provides
    // one. Failure to install (already set) surfaces as a wiring bug.
    for plugin in &output_plugins {
        if let Some(sink) = plugin.event_sink() {
            metrics.registry.set_event_sink(sink).map_err(|_| {
                anyhow::anyhow!(
                    "multiple --out json sinks attempted to install on a single registry"
                )
            })?;
        }
    }

    // Set up global rate limiter if rps is configured
    let rate_limiter = k6_core::backpressure::RateLimiter::new(test_config.rps);
    let _rate_limiter_handle = rate_limiter.start_replenish(cancel.clone());

    // One bounded writer shared by lifecycle contexts and coroutine VUs.
    let console_file = if let Some(ref path) = test_config.console_output {
        let file = std::fs::File::create(path)
            .with_context(|| format!("creating console output file: {path}"))?;
        Some(file)
    } else {
        None
    };
    let console_writer =
        k6_core::console::ConsoleWriter::start(console_file).context("starting console writer")?;
    let console_output = Some(console_writer.sink());

    // Set up Ctrl+C handler — first press stops gracefully, second force-kills
    let cancel_clone = cancel.clone();
    tokio::spawn(async move {
        tokio::signal::ctrl_c().await.ok();
        eprintln!("\nInterrupted — stopping gracefully (press Ctrl+C again to force)...");
        cancel_clone.cancel();

        // Second Ctrl+C: force exit
        tokio::signal::ctrl_c().await.ok();
        eprintln!("\nForce stopping...");
        std::process::exit(130);
    });

    let control = if cli.address.is_some() || cli.paused {
        let (name, scenario) = test_config
            .scenarios
            .iter()
            .min_by_key(|(name, _)| *name)
            .context("no scenarios configured")?;
        let lifecycle = Arc::new(k6_js::lifecycle::JsLifecycle {
            setup_timeout: test_config.setup_timeout,
            teardown_timeout: test_config.teardown_timeout,
            spec: VuSpec {
                script: raw_script.clone(),
                script_dir: script_dir.clone(),
                env: env_vars.clone(),
                console: console_output.clone(),
                batch_limits: BatchLimits::from(&test_config),
                ..Default::default()
            },
            client: client.clone(),
            metrics: metrics.clone(),
        });
        Some(k6_core::control::Control::new(
            cli.paused,
            max_vus,
            executor_name(&scenario.executor).into(),
            name.clone(),
            metrics.registry.clone(),
            if cli.no_thresholds {
                Default::default()
            } else {
                test_config.thresholds.clone()
            },
            cancel.clone(),
            lifecycle,
        ))
    } else {
        None
    };
    let server = if let (Some(address), Some(control)) = (&cli.address, &control) {
        let server = k6_core::control::Server::bind(address, control.clone())
            .await
            .context("starting REST API")?;
        eprintln!("  REST API: http://{}", server.address);
        Some(server)
    } else {
        None
    };
    let started = if let Some(control) = &control {
        control.wait_for_start().await
    } else {
        true
    };

    let test_start = std::time::Instant::now();

    // setup(), teardown() and handleSummary() each run once, in their own context.
    // Its sleep, HTTP, WebSocket and gRPC calls block on the runtime, which panics
    // on a thread that is driving it, as this one is. Create and use the context
    // only inside `block_in_place`.
    let hook_vu = |metrics: BuiltinMetrics| {
        QuickJsVu::new_full_with_console(
            0,
            &script,
            &env_vars,
            handle.clone(),
            Arc::clone(&client),
            Backpressure::new(1),
            Some(metrics),
            script_dir.clone(),
            console_output.clone(),
            BatchLimits::from(&test_config),
        )
    };

    // Run setup() if the script defines it (unless --no-setup)
    let setup_data = if !started || cli.no_setup {
        control.as_ref().and_then(|c| c.setup_data())
    } else if let Some(control) = &control {
        control.phase(6);
        match control.hook(true).await {
            Ok(data) => data,
            Err(_) if control.stopped() => None,
            Err(error) => return Err(error),
        }
    } else {
        tokio::task::block_in_place(|| {
            let mut setup_vu = hook_vu(metrics.clone())?;
            if setup_vu.has_setup() {
                eprintln!("  running setup()...");
                setup_vu.run_setup()
            } else {
                Ok(None)
            }
        })?
    };

    // VUs are now built inside the coroutine executors (k6_js::pool) from a
    // per-scenario VuSpec; the sync create_vus helper is gone. setup()/teardown()
    // still run on the one-off sync QuickJsVu below (they run once, not per-VU) —
    // retired with the rest of the sync path at #6.

    // All scenario delays and threshold rates share this post-setup clock.
    let execution_start = std::time::Instant::now();
    let threshold_stop = cancel.child_token();
    // CG-4: periodic threshold evaluator. Spawns only when at least one
    // threshold has `abort_on_fail` set — without that, mid-run state
    // tracking has no observable effect (end-of-run eval still runs
    // unconditionally). The task snapshots metrics every 1s, updates
    // per-threshold state, and triggers `cancel.cancel()` if any
    // `abort_on_fail` threshold has been failing continuously for at
    // least its `delay_abort_eval` grace period.
    //
    // The snapshot's `duration_secs` MUST be the real elapsed time since
    // test start, not zero — counter rates are computed as
    // `value / duration_secs`, and a zero duration makes all counter
    // rates collapse to 0. Without this, a rate-based abort threshold
    // like `http_reqs: 'rate<1'` would always see rate=0 mid-run and
    // either spuriously pass or spuriously fail depending on direction.
    //
    if !cli.no_thresholds
        && test_config
            .thresholds
            .values()
            .flatten()
            .any(|t| t.abort_on_fail)
    {
        let thresholds = test_config.thresholds.clone();
        let registry = Arc::clone(&metrics.registry);
        let cancel_eval = cancel.clone();
        let eval_start = execution_start;
        let stop_eval = threshold_stop.clone();
        tokio::spawn(async move {
            use k6_core::thresholds::{TickDecision, update_states};
            let mut states = std::collections::HashMap::new();
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
            // Skip the immediate first tick — give the run ~1s to
            // accumulate samples before the first eval.
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = stop_eval.cancelled() => break,
                    _ = ticker.tick() => {
                        let elapsed_secs = eval_start.elapsed().as_secs_f64();
                        let snap = registry.snapshot(elapsed_secs);
                        let now = std::time::Instant::now();
                        if update_states(&thresholds, &snap, &mut states, now)
                            == TickDecision::Abort
                        {
                            eprintln!("threshold abort: failing threshold(s) crossed delayAbortEval window — stopping run");
                            cancel_eval.cancel();
                            break;
                        }
                    }
                }
            }
        });
    }

    let active_vus = Arc::new(std::sync::Mutex::new(0_u32));
    metrics.set_vus(0);
    metrics.set_vus_max(max_vus);
    let mut scenarios = tokio::task::JoinSet::new();
    if let Some(control) = &control {
        control.phase(7);
    }
    for (name, scenario) in &test_config.scenarios {
        // One VuSpec per scenario: the RAW script (build_coroutine_vu_spec prepares
        // it with script_dir for local imports) + env + setup() data + the exec fn.
        let spec = VuSpec {
            control: control.clone(),
            script: raw_script.clone(),
            script_dir: script_dir.clone(),
            env: env_vars.clone(),
            setup_data: setup_data.clone(),
            exec_fn: scenario.exec.clone(),
            console: console_output.clone(),
            batch_limits: BatchLimits::from(&test_config),
        };
        let graceful_stop = scenario.graceful_stop;
        let name = name.clone();
        let scenario = scenario.clone();
        let client = client.clone();
        let metrics = metrics.clone();
        let cancel = cancel.clone();
        let active_vus = active_vus.clone();
        scenarios.spawn(async move {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                _ = tokio::time::sleep_until((execution_start + scenario.start_time).into()) => {},
            }
            if cancel.is_cancelled() {
                return Ok(None);
            }
            eprintln!("  running scenario: {name}");
            let num_vus = scenario_max_vus(&scenario.executor);
            let _vus = ScenarioVus::new(active_vus, metrics.clone(), num_vus);

            // The coroutine executors block (they own loop threads + join); run each on
            // a blocking task so the async main loop isn't stalled.
            let summary = match &scenario.executor {
                ExecutorType::ConstantVus { vus, duration } => {
                    let nv = *vus as usize;
                    let bp = Backpressure::from_vus(nv);
                    let (client, metrics, cancel, duration) = (
                        Arc::clone(&client),
                        metrics.clone(),
                        cancel.clone(),
                        *duration,
                    );
                    tokio::task::spawn_blocking(move || {
                        pool::run_constant_vus(
                            spec,
                            nv,
                            duration,
                            client,
                            bp,
                            metrics,
                            cancel,
                            graceful_stop,
                        )
                    })
                    .await?
                }
                ExecutorType::ConstantArrivalRate {
                    rate,
                    time_unit,
                    duration,
                    pre_allocated_vus,
                    max_vus,
                } => {
                    let nv = max_vus.unwrap_or(*pre_allocated_vus) as usize;
                    let bp = Backpressure::from_vus(nv);
                    let curve = ArrivalCurve::constant(*rate, *time_unit, *duration);
                    let (client, metrics, cancel) =
                        (Arc::clone(&client), metrics.clone(), cancel.clone());
                    tokio::task::spawn_blocking(move || {
                        pool::run_arrival_rate(
                            spec,
                            nv,
                            curve,
                            client,
                            bp,
                            metrics,
                            cancel,
                            graceful_stop,
                        )
                    })
                    .await?
                }
                ExecutorType::RampingVus {
                    start_vus, stages, ..
                } => {
                    let nv = stages
                        .iter()
                        .map(|s| s.target)
                        .max()
                        .unwrap_or(*start_vus)
                        .max(*start_vus) as usize;
                    let bp = Backpressure::from_vus(nv);
                    let schedule = VuRampSchedule::new(*start_vus, stages);
                    let (client, metrics, cancel) =
                        (Arc::clone(&client), metrics.clone(), cancel.clone());
                    tokio::task::spawn_blocking(move || {
                        pool::run_ramping_vus(
                            spec,
                            nv,
                            schedule,
                            client,
                            bp,
                            metrics,
                            cancel,
                            graceful_stop,
                        )
                    })
                    .await?
                }
                ExecutorType::RampingArrivalRate {
                    start_rate,
                    stages,
                    time_unit,
                    pre_allocated_vus,
                    max_vus,
                } => {
                    let nv = max_vus.unwrap_or(*pre_allocated_vus) as usize;
                    let bp = Backpressure::from_vus(nv);
                    let curve = ArrivalCurve::new(*start_rate as f64, stages, *time_unit);
                    let (client, metrics, cancel) =
                        (Arc::clone(&client), metrics.clone(), cancel.clone());
                    tokio::task::spawn_blocking(move || {
                        pool::run_arrival_rate(
                            spec,
                            nv,
                            curve,
                            client,
                            bp,
                            metrics,
                            cancel,
                            graceful_stop,
                        )
                    })
                    .await?
                }
                ExecutorType::PerVuIterations {
                    vus,
                    iterations,
                    max_duration,
                } => {
                    let nv = *vus as usize;
                    let bp = Backpressure::from_vus(nv);
                    let (client, metrics, cancel, iters, md) = (
                        Arc::clone(&client),
                        metrics.clone(),
                        cancel.clone(),
                        *iterations,
                        *max_duration,
                    );
                    tokio::task::spawn_blocking(move || {
                        pool::run_per_vu_iterations(
                            spec,
                            nv,
                            iters,
                            md,
                            client,
                            bp,
                            metrics,
                            cancel,
                            graceful_stop,
                        )
                    })
                    .await?
                }
                ExecutorType::SharedIterations {
                    vus,
                    iterations,
                    max_duration,
                } => {
                    let nv = *vus as usize;
                    let bp = Backpressure::from_vus(nv);
                    let (client, metrics, cancel, iters, md) = (
                        Arc::clone(&client),
                        metrics.clone(),
                        cancel.clone(),
                        *iterations,
                        *max_duration,
                    );
                    tokio::task::spawn_blocking(move || {
                        pool::run_shared_iterations(
                            spec,
                            nv,
                            iters,
                            md,
                            client,
                            bp,
                            metrics,
                            cancel,
                            graceful_stop,
                        )
                    })
                    .await?
                }
            };

            Ok::<_, anyhow::Error>(Some((name, num_vus, summary, execution_start.elapsed())))
        });
    }

    // Drain every executor, including after errors: blocking pool tasks must finish
    // before teardown or output shutdown can observe a complete run.
    let mut scenario_error = None;
    let mut exec_duration = std::time::Duration::ZERO;
    while let Some(result) = scenarios.join_next().await {
        let (name, num_vus, summary, finished_at) = match result {
            Ok(Ok(Some(summary))) => summary,
            Ok(Ok(None)) => {
                exec_duration = exec_duration.max(execution_start.elapsed());
                continue;
            }
            error => {
                cancel.cancel();
                scenario_error.get_or_insert_with(|| match error {
                    Ok(Err(error)) => error,
                    Err(error) => error.into(),
                    _ => unreachable!(),
                });
                continue;
            }
        };
        exec_duration = exec_duration.max(finished_at);

        eprintln!(
            "  scenario {name}: {} iterations in {:?}",
            summary.iterations_completed, summary.duration
        );
        // Surface the non-completed lanes — each is a distinct load-test signal:
        // errored = ran but threw (app health), interrupted = force-unwound at
        // shutdown (artifact, NOT a failure), dropped = never started (capacity).
        if summary.iterations_errored > 0 {
            eprintln!("    errored: {} iterations", summary.iterations_errored);
        }
        if summary.iterations_interrupted > 0 {
            eprintln!(
                "    interrupted: {} iterations (force-stopped at shutdown)",
                summary.iterations_interrupted
            );
        }
        if summary.vus_degraded > 0 {
            // A degraded VU failed to initialize (stack OOM at scale) or panicked
            // and was isolated — the run had FEWER effective VUs than requested and
            // its counts are undercounted. Loud so a "clean" soak that silently
            // shed load can't be mistaken for a healthy one.
            eprintln!(
                "    WARNING: {} of {num_vus} VUs DEGRADED (failed/panicked, isolated) — \
                 run undercounted",
                summary.vus_degraded
            );
        }
        if summary.iterations_dropped > 0 {
            // Emit the dropped_iterations metric (parity with upstream, which
            // emits one sample per scenario). The cause differs by executor —
            // maxDuration cutoff for shared/per-vu, VU-pool saturation for
            // arrival-rate — so the console line stays cause-neutral.
            metrics.record_dropped_iterations(summary.iterations_dropped);
            eprintln!("    dropped: {} iterations", summary.iterations_dropped);
        }

        // Push snapshot to output plugins after each scenario. The snapshot's
        // rate denominator uses the shared clock because other scenarios may
        // still be running; final duration uses executor completion timestamps
        // so output plugin latency does not inflate the execution window.
        if !output_plugins.is_empty() {
            let elapsed = test_start.elapsed().as_secs_f64();
            let snap = metrics
                .registry
                .snapshot(execution_start.elapsed().as_secs_f64());
            for plugin in &mut output_plugins {
                if let Err(e) = plugin.add_snapshot(&snap, elapsed) {
                    eprintln!("  warning: output plugin error: {e}");
                }
            }
        }
    }

    // Stop threshold evaluation once workload execution is complete.
    threshold_stop.cancel();
    if let Some(error) = scenario_error {
        return Err(error);
    }

    // Run teardown() if the script defines it (unless --no-teardown)
    if started
        && !cli.no_teardown
        && let Some(control) = &control
    {
        control.phase(8);
        control.hook(false).await?;
    } else if started && !cli.no_teardown {
        tokio::task::block_in_place(|| {
            let mut teardown_vu = hook_vu(metrics.clone())?;
            if teardown_vu.has_teardown() {
                eprintln!("  running teardown()...");
                if let Some(ref data) = setup_data {
                    teardown_vu.set_setup_data(data)?;
                }
                teardown_vu.run_teardown()?;
            }
            anyhow::Ok(())
        })?;
    }

    if let Some(control) = &control {
        control.close_lifecycle().await;
        control.end();
    }

    // Use the shared execution window, including scheduled idle gaps but
    // excluding setup and teardown. Overlapping scenario durations are not summed.
    let total_duration = exec_duration;
    let snapshot = metrics.registry.snapshot(total_duration.as_secs_f64());

    // Evaluate thresholds (unless --no-thresholds)
    let threshold_results = if !cli.no_thresholds && !test_config.thresholds.is_empty() {
        Some(k6_core::thresholds::evaluate(
            &test_config.thresholds,
            &snapshot,
        ))
    } else {
        None
    };

    // CG-4 follow-up: `--no-thresholds` means "disable threshold behavior
    // entirely" — both end-of-run evaluation AND the threshold-driven
    // summary shaping (filter to threshold-targeted tagged submetrics +
    // subset-merge synthesis from CG-3). Passing `Some(&thresholds)` to
    // build_summary_data while skipping the evaluator would leave summary
    // shape coupled to a config the user asked to ignore.
    let summary_thresholds = if cli.no_thresholds {
        None
    } else {
        Some(&test_config.thresholds)
    };

    // Export summary as JSON if --summary-export is set
    if let Some(ref path) = cli.summary_export {
        let summary_data =
            k6_core::summary::build_summary_data(&snapshot, total_duration, summary_thresholds);
        let json = serde_json::to_string_pretty(&summary_data)?;
        std::fs::write(path, &json).with_context(|| format!("writing summary export to {path}"))?;
        eprintln!("  summary exported to {path}");
    }

    // Show summary (unless --no-summary)
    if !cli.no_summary {
        // Try handleSummary() if defined, else use default summary
        let mut used_handle_summary = false;
        tokio::task::block_in_place(|| {
            // The run is already measured. Keep what the report itself does out of
            // the outputs, which still receive samples from the run's registry.
            let mut summary_vu = hook_vu(BuiltinMetrics::new())?;
            if summary_vu.has_handle_summary() {
                let summary_data = k6_core::summary::build_summary_data(
                    &snapshot,
                    total_duration,
                    summary_thresholds,
                );
                let data_json = serde_json::to_string(&summary_data)?;
                match summary_vu.run_handle_summary(&data_json) {
                    Ok(outputs) => {
                        used_handle_summary = true;
                        for (dest, content) in outputs {
                            match dest.as_str() {
                                "stdout" => print!("{content}"),
                                "stderr" => eprint!("{content}"),
                                path => {
                                    if let Err(e) = std::fs::write(path, &content) {
                                        eprintln!("  warning: failed to write {path}: {e}");
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("  warning: handleSummary() failed: {e}");
                    }
                }
            }
            anyhow::Ok(())
        })?;

        if !used_handle_summary {
            eprintln!();
            eprint!(
                "{}",
                k6_core::summary::format_summary(
                    &snapshot,
                    total_duration,
                    threshold_results.as_ref()
                )
            );
        }
    }

    let console_stats = console_writer.finish();
    if console_stats.has_loss() {
        eprintln!("  warning: {console_stats}");
    }

    // Stop output plugins. CG-6: also await event-stream writer tasks so
    // the final NDJSON flush + sidecar emit complete before we exit.
    // Order matters in three steps:
    //   1. plugin.stop() — drops the plugin's local EventSink clone.
    //   2. clear_event_sink() on the registry — drops the REGISTRY's
    //      EventSink clone. Without this, the bounded channel keeps a
    //      live sender and the writer's `rx.recv()` blocks forever.
    //   3. await writer_handle — waits for the drained-and-closed signal.
    let mut writer_handles = Vec::new();
    for plugin in &mut output_plugins {
        if let Err(e) = plugin.stop() {
            eprintln!("  warning: output plugin stop error: {e}");
        }
        if let Some(h) = plugin.take_writer_handle() {
            writer_handles.push(h);
        }
    }
    metrics.registry.clear_event_sink();
    for h in writer_handles {
        if let Err(e) = h.await {
            eprintln!("  warning: output writer task join error: {e}");
        }
    }

    if let Some(server) = server {
        server.shutdown().await;
    }
    if control.as_ref().is_some_and(|c| c.stopped()) {
        std::process::exit(103);
    }

    // Exit with code 99 if thresholds failed (same as k6)
    if let Some(ref results) = threshold_results {
        if !results.all_passed() {
            eprintln!();
            eprintln!("  some thresholds have failed");
            std::process::exit(99);
        }
    }

    Ok(())
}

fn apply_cli_overrides(
    test_config: &mut TestConfig,
    cli: &CliOverrides,
    run_tags: &std::collections::HashMap<String, String>,
) -> Result<()> {
    if let Some(v) = cli.vus {
        test_config.vus = v;
    }
    if let Some(d) = &cli.duration {
        test_config.duration = config::parse_duration(d)?;
    }

    if cli.insecure_skip_tls_verify {
        test_config.insecure_skip_tls_verify = true;
    }
    if cli.no_connection_reuse {
        test_config.no_connection_reuse = true;
    }
    if cli.no_vu_connection_reuse {
        test_config.no_vu_connection_reuse = true;
    }
    if let Some(v) = cli.max_redirects {
        test_config.max_redirects = Some(v);
    }
    if let Some(ref v) = cli.user_agent {
        test_config.user_agent = Some(v.clone());
    }
    if let Some(ref v) = cli.http_debug {
        test_config.http_debug = Some(v.clone());
    }
    if let Some(v) = cli.rps {
        test_config.rps = v;
    }
    if cli.throw {
        test_config.throw = true;
    }
    if cli.discard_response_bodies {
        test_config.discard_response_bodies = true;
    }
    if !cli.blacklist_ips.is_empty() {
        test_config.blacklist_ips = cli.blacklist_ips.clone();
    }
    if !cli.block_hostnames.is_empty() {
        test_config.block_hostnames = cli.block_hostnames.clone();
    }
    if let Some(ref v) = cli.local_ips {
        test_config.local_ips = v.split(',').map(|s| s.trim().to_string()).collect();
    }
    if let Some(ref v) = cli.dns {
        test_config.dns = Some(parse_dns_flag(v)?);
    }
    if let Some(ref v) = cli.console_output {
        test_config.console_output = Some(v.clone());
    }

    apply_execution_overrides(test_config, cli)?;

    if !run_tags.is_empty() {
        for scenario in test_config.scenarios.values_mut() {
            for (k, v) in run_tags {
                scenario.tags.insert(k.clone(), v.clone());
            }
        }
    }

    Ok(())
}

fn apply_execution_overrides(test_config: &mut TestConfig, cli: &CliOverrides) -> Result<()> {
    if let Some(iters) = cli.iterations {
        let template = default_scenario_template(test_config);
        replace_default_scenario(
            test_config,
            template,
            ExecutorType::SharedIterations {
                vus: test_config.vus,
                iterations: iters,
                max_duration: test_config.duration,
            },
        );
        return Ok(());
    }

    if !cli.stages.is_empty() {
        let stages = parse_stage_flags(&cli.stages)?;
        let template = default_scenario_template(test_config);
        let graceful_ramp_down = match &template.executor {
            ExecutorType::RampingVus {
                graceful_ramp_down, ..
            } => *graceful_ramp_down,
            _ => std::time::Duration::from_secs(30),
        };
        replace_default_scenario(
            test_config,
            template,
            ExecutorType::RampingVus {
                start_vus: test_config.vus,
                stages,
                graceful_ramp_down,
            },
        );
        return Ok(());
    }

    let Some(default) = test_config.scenarios.get_mut("default") else {
        if test_config.scenarios.is_empty() && test_config.vus > 0 {
            test_config.scenarios.insert(
                "default".to_string(),
                default_scenario_with_executor(ExecutorType::ConstantVus {
                    vus: test_config.vus,
                    duration: test_config.duration,
                }),
            );
        }
        return Ok(());
    };

    if let ExecutorType::ConstantVus { vus, duration } = &mut default.executor {
        if let Some(v) = cli.vus {
            *vus = v;
        }
        if cli.duration.is_some() {
            *duration = test_config.duration;
        }
    }

    Ok(())
}

fn parse_stage_flags(stages: &[String]) -> Result<Vec<config::Stage>> {
    stages
        .iter()
        .map(|s| {
            let (dur_str, target_str) = s.split_once(':').with_context(|| {
                format!("invalid --stage format '{s}', expected duration:target")
            })?;
            let duration = config::parse_duration(dur_str)?;
            let target: u32 = target_str
                .parse()
                .with_context(|| format!("invalid target VU count in --stage '{s}'"))?;
            Ok(config::Stage { duration, target })
        })
        .collect()
}

fn default_scenario_template(test_config: &TestConfig) -> config::ScenarioConfig {
    test_config
        .scenarios
        .get("default")
        .cloned()
        .unwrap_or_else(|| {
            default_scenario_with_executor(ExecutorType::ConstantVus {
                vus: test_config.vus,
                duration: test_config.duration,
            })
        })
}

fn default_scenario_with_executor(executor: ExecutorType) -> config::ScenarioConfig {
    config::ScenarioConfig {
        executor,
        exec: None,
        start_time: std::time::Duration::ZERO,
        graceful_stop: std::time::Duration::from_secs(30),
        env: std::collections::HashMap::new(),
        tags: std::collections::HashMap::new(),
    }
}

fn replace_default_scenario(
    test_config: &mut TestConfig,
    template: config::ScenarioConfig,
    executor: ExecutorType,
) {
    test_config.scenarios.clear();
    test_config.scenarios.insert(
        "default".to_string(),
        config::ScenarioConfig {
            executor,
            exec: template.exec,
            start_time: template.start_time,
            graceful_stop: template.graceful_stop,
            env: template.env,
            tags: template.tags,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    // RETIRED at the #5 cutover: `runtime_starts_more_than_512_concurrent_vus`
    // regression-locked the old spawn_blocking-per-VU 512-thread ceiling stopgap.
    // VUs are now `!Send` coroutines sharded onto ~cores loop threads (k6_js::pool),
    // so there is no per-VU blocking thread and no 512 ceiling — the property it
    // guarded is provided structurally by the coroutine model, and validated at
    // scale by the 7900-VU soak (pending). The pool tests cover many-VUs-per-thread.

    fn empty_overrides() -> CliOverrides {
        CliOverrides {
            address: None,
            paused: false,
            vus: None,
            duration: None,
            iterations: None,
            stages: Vec::new(),
            insecure_skip_tls_verify: false,
            no_connection_reuse: false,
            no_vu_connection_reuse: false,
            max_redirects: None,
            user_agent: None,
            http_debug: None,
            rps: None,
            throw: false,
            discard_response_bodies: false,
            blacklist_ips: Vec::new(),
            block_hostnames: Vec::new(),
            local_ips: None,
            dns: None,
            no_setup: false,
            no_teardown: false,
            no_thresholds: false,
            no_summary: false,
            summary_export: None,
            console_output: None,
            envs: Vec::new(),
            tags: Vec::new(),
            out_buffer_size: None,
        }
    }

    #[test]
    fn vus_override_preserves_non_constant_default_executor() {
        let mut config = TestConfig::default();
        config.vus = 10;
        config.duration = std::time::Duration::from_secs(30);
        config.scenarios.insert(
            "default".to_string(),
            config::ScenarioConfig {
                executor: ExecutorType::ConstantArrivalRate {
                    rate: 25,
                    time_unit: std::time::Duration::from_secs(1),
                    duration: std::time::Duration::from_secs(45),
                    pre_allocated_vus: 5,
                    max_vus: Some(20),
                },
                exec: Some("login".to_string()),
                start_time: std::time::Duration::from_secs(2),
                graceful_stop: std::time::Duration::from_secs(9),
                env: HashMap::from([("A".to_string(), "1".to_string())]),
                tags: HashMap::from([("scenario".to_string(), "login".to_string())]),
            },
        );

        let mut cli = empty_overrides();
        cli.vus = Some(99);
        cli.duration = Some("1m".to_string());

        apply_cli_overrides(&mut config, &cli, &HashMap::new()).unwrap();

        let scenario = config.scenarios.get("default").unwrap();
        assert!(matches!(
            scenario.executor,
            ExecutorType::ConstantArrivalRate { .. }
        ));
        assert_eq!(scenario.exec.as_deref(), Some("login"));
        assert_eq!(scenario.start_time, std::time::Duration::from_secs(2));
        assert_eq!(scenario.graceful_stop, std::time::Duration::from_secs(9));
        assert_eq!(scenario.env.get("A").map(String::as_str), Some("1"));
        assert_eq!(
            scenario.tags.get("scenario").map(String::as_str),
            Some("login")
        );
    }

    #[test]
    fn stage_override_preserves_default_scenario_metadata() {
        let mut config = TestConfig::default();
        config.vus = 4;
        config.duration = std::time::Duration::from_secs(20);
        config.scenarios.insert(
            "default".to_string(),
            config::ScenarioConfig {
                executor: ExecutorType::ConstantVus {
                    vus: 4,
                    duration: std::time::Duration::from_secs(20),
                },
                exec: Some("checkout".to_string()),
                start_time: std::time::Duration::from_secs(5),
                graceful_stop: std::time::Duration::from_secs(11),
                env: HashMap::from([("TOKEN".to_string(), "abc".to_string())]),
                tags: HashMap::from([("suite".to_string(), "smoke".to_string())]),
            },
        );

        let mut cli = empty_overrides();
        cli.stages = vec!["10s:7".to_string(), "20s:0".to_string()];

        apply_cli_overrides(&mut config, &cli, &HashMap::new()).unwrap();

        let scenario = config.scenarios.get("default").unwrap();
        match &scenario.executor {
            ExecutorType::RampingVus {
                start_vus, stages, ..
            } => {
                assert_eq!(*start_vus, 4);
                assert_eq!(stages.len(), 2);
                assert_eq!(stages[0].target, 7);
                assert_eq!(stages[1].target, 0);
            }
            other => panic!("expected ramping-vus, got {other:?}"),
        }
        assert_eq!(scenario.exec.as_deref(), Some("checkout"));
        assert_eq!(scenario.start_time, std::time::Duration::from_secs(5));
        assert_eq!(scenario.graceful_stop, std::time::Duration::from_secs(11));
        assert_eq!(scenario.env.get("TOKEN").map(String::as_str), Some("abc"));
        assert_eq!(
            scenario.tags.get("suite").map(String::as_str),
            Some("smoke")
        );
    }

    #[test]
    fn dns_flag_validates_upstream_enums_and_ttl() {
        let dns = parse_dns_flag("ttl=1.5s,select=roundRobin,policy=any").unwrap();
        assert_eq!(dns.ttl.as_deref(), Some("1.5s"));
        assert_eq!(dns.select.as_deref(), Some("roundRobin"));
        assert_eq!(dns.policy.as_deref(), Some("any"));

        assert!(parse_dns_flag("select=middle").is_err());
        assert!(parse_dns_flag("policy=ipv5").is_err());
        assert!(parse_dns_flag("ttl=sometimes").is_err());
    }

    #[test]
    fn config_consolidation_precedence_preserves_scenario_metadata() {
        let file_options = serde_json::json!({
            "vus": 2,
            "duration": "20s",
            "scenarios": {
                "default": {
                    "executor": "constant-vus",
                    "vus": 2,
                    "duration": "20s",
                    "exec": "fromFile",
                    "startTime": "3s",
                    "gracefulStop": "7s",
                    "env": { "SOURCE": "file" },
                    "tags": { "suite": "file" }
                }
            }
        });
        let script_options = serde_json::json!({
            "vus": 4,
            "duration": "40s",
            "scenarios": {
                "default": {
                    "executor": "constant-vus",
                    "vus": 4,
                    "duration": "40s",
                    "exec": "fromScript",
                    "startTime": "5s",
                    "gracefulStop": "11s",
                    "env": { "SOURCE": "script" },
                    "tags": { "suite": "script" }
                }
            }
        });

        let merged = merge_json(file_options, script_options);
        let mut config = config::parse_options(&merged).unwrap();
        let mut cli = empty_overrides();
        cli.duration = Some("1.5s".to_string());
        apply_cli_overrides(&mut config, &cli, &HashMap::new()).unwrap();

        assert_eq!(config.vus, 4);
        assert_eq!(config.duration, std::time::Duration::from_millis(1500));
        let scenario = config.scenarios.get("default").unwrap();
        assert_eq!(scenario.exec.as_deref(), Some("fromScript"));
        assert_eq!(scenario.start_time, std::time::Duration::from_secs(5));
        assert_eq!(scenario.graceful_stop, std::time::Duration::from_secs(11));
        assert_eq!(
            scenario.env.get("SOURCE").map(String::as_str),
            Some("script")
        );
        assert_eq!(
            scenario.tags.get("suite").map(String::as_str),
            Some("script")
        );
        match &scenario.executor {
            ExecutorType::ConstantVus { vus, duration } => {
                assert_eq!(*vus, 4);
                assert_eq!(*duration, std::time::Duration::from_millis(1500));
            }
            other => panic!("expected constant-vus, got {other:?}"),
        }
    }
}

/// Parse --dns flag format: "ttl=5m,select=random,policy=preferIPv4"
fn parse_dns_flag(s: &str) -> Result<config::DnsConfig> {
    let mut dns = config::DnsConfig {
        ttl: None,
        select: None,
        policy: None,
    };
    for part in s.split(',') {
        let part = part.trim();
        if let Some((key, val)) = part.split_once('=') {
            match key.trim() {
                "ttl" => dns.ttl = Some(val.trim().to_string()),
                "select" => dns.select = Some(val.trim().to_string()),
                "policy" => dns.policy = Some(val.trim().to_string()),
                other => anyhow::bail!("unknown DNS option: {other}"),
            }
        }
    }
    dns.validate()?;
    Ok(dns)
}

/// Deep-merge two JSON values. `overlay` values take priority over `base`.
/// For objects, keys from both are merged recursively. For all other types,
/// `overlay` replaces `base` entirely.
fn merge_json(base: serde_json::Value, overlay: serde_json::Value) -> serde_json::Value {
    match (base, overlay) {
        (serde_json::Value::Object(mut base_map), serde_json::Value::Object(overlay_map)) => {
            for (key, overlay_val) in overlay_map {
                let merged = if let Some(base_val) = base_map.remove(&key) {
                    merge_json(base_val, overlay_val)
                } else {
                    overlay_val
                };
                base_map.insert(key, merged);
            }
            serde_json::Value::Object(base_map)
        }
        (_, overlay) => overlay,
    }
}

/// The message for a script that does not parse, or `None` if `error` was thrown
/// by running it.
fn syntax_error(error: &rquickjs::CaughtError<'_>) -> Option<String> {
    let rquickjs::CaughtError::Exception(exception) = error else {
        return None;
    };
    // A parse error is located in the script, but has no call frame. Running code
    // can throw a SyntaxError too, for example from JSON.parse.
    let name: String = exception.as_object().get("name").ok()?;
    let stack = exception.stack()?;
    let location = stack.trim().strip_prefix("at eval_script:")?;
    if name != "SyntaxError" || location.contains('\n') {
        return None;
    }
    let message = exception.message().unwrap_or_default();
    let hint = if message.contains("export") {
        "\nk6-rs needs each `export` to start on its own line, and supports only \
         exported functions, `const`, `let` and `var`"
    } else {
        ""
    };
    Some(format!(
        "script syntax error at {location}: {message}{hint}"
    ))
}

fn extract_options(script: &str, env_vars: &[(String, String)]) -> Result<serde_json::Value> {
    let rt = k6_js::runtime::create_runtime()?;
    let ctx = k6_js::runtime::create_context(&rt)?;

    let options = ctx.with(|ctx| -> Result<serde_json::Value> {
        let globals = ctx.globals();
        let env_obj = rquickjs::Object::new(ctx.clone())?;
        for (key, val) in env_vars {
            env_obj.set(key.as_str(), val.as_str())?;
        }
        globals.set("__ENV", env_obj)?;

        // Option extraction runs before the real VU context exists. Stub the
        // metric constructors so init-time declarations don't abort before
        // `export const options` is reached.
        ctx.eval::<(), _>(
            r#"
            globalThis.Trend = function() { return { add: function() {} }; };
            globalThis.Rate = function() { return { add: function() {} }; };
            globalThis.Counter = function() { return { add: function() {} }; };
            globalThis.Gauge = function() { return { add: function() {} }; };
            globalThis.console = {
                log: function() {},
                warn: function() {},
                error: function() {},
            };
            "#,
        )?;

        // Evaluate just enough to get options — skip HTTP calls,
        // and ignore what they throw. A script that does not parse must stop here,
        // or it would run with the default load.
        if let Err(error) = ctx.eval::<(), _>(script).catch(&ctx)
            && let Some(message) = syntax_error(&error)
        {
            anyhow::bail!(message);
        }

        let json_str: Option<String> = ctx
            .eval("typeof __k6_options === 'object' ? JSON.stringify(__k6_options) : null")
            .ok();

        Ok(json_str
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(serde_json::json!({})))
    })?;

    Ok(options)
}

fn print_banner(
    config: &TestConfig,
    script_path: &str,
    outputs: &[Box<dyn k6_core::output::Output>],
) {
    eprintln!();
    eprintln!("         /\\      k6-rs     /‾‾/  ");
    eprintln!("    /\\  /  \\     |\\  __   /  /   ");
    eprintln!("   /  \\/    \\    | |/ /  /   ‾‾\\ ");
    eprintln!("  /          \\   |   (  |  (‾)  |");
    eprintln!(" / __________ \\  |_|\\_\\  \\_____/ ");
    eprintln!();
    eprintln!("     execution: local");
    eprintln!("        script: {script_path}");
    if outputs.is_empty() {
        eprintln!("        output: -");
    } else {
        let descs: Vec<String> = outputs.iter().map(|o| o.description()).collect();
        eprintln!("        output: {}", descs.join(", "));
    }

    let scenario_count = config.scenarios.len();
    let max_vus: u32 = config
        .scenarios
        .values()
        .map(|s| scenario_max_vus(&s.executor))
        .sum();

    // Estimate memory: ~4MB per QuickJS context + overhead
    let estimated_mb = (max_vus as f64 * 4.0) + 50.0; // 4MB/VU + 50MB base
    let memory_str = if estimated_mb >= 1024.0 {
        format!("{:.1} GB", estimated_mb / 1024.0)
    } else {
        format!("{:.0} MB", estimated_mb)
    };

    eprintln!("     scenarios: {scenario_count} scenario(s), {max_vus} max VUs");
    eprintln!("        memory: ~{memory_str} (max {max_vus} VUs)");

    for (name, scenario) in &config.scenarios {
        let desc = format_executor_desc(&scenario.executor);
        eprintln!("              * {name}: {desc}");
    }
    eprintln!();
}

fn scenario_max_vus(executor: &ExecutorType) -> u32 {
    match executor {
        ExecutorType::ConstantVus { vus, .. } => *vus,
        ExecutorType::RampingVus {
            start_vus, stages, ..
        } => stages
            .iter()
            .map(|s| s.target)
            .max()
            .unwrap_or(*start_vus)
            .max(*start_vus),
        ExecutorType::ConstantArrivalRate {
            max_vus,
            pre_allocated_vus,
            ..
        } => max_vus.unwrap_or(*pre_allocated_vus),
        ExecutorType::RampingArrivalRate {
            max_vus,
            pre_allocated_vus,
            ..
        } => max_vus.unwrap_or(*pre_allocated_vus),
        ExecutorType::PerVuIterations { vus, .. } => *vus,
        ExecutorType::SharedIterations { vus, .. } => *vus,
    }
}

fn format_executor_desc(executor: &ExecutorType) -> String {
    match executor {
        ExecutorType::ConstantVus { vus, duration } => {
            format!("{vus} looping VUs for {duration:?}")
        }
        ExecutorType::RampingVus {
            stages, start_vus, ..
        } => {
            let max_target = stages.iter().map(|s| s.target).max().unwrap_or(0);
            let total_dur: std::time::Duration = stages.iter().map(|s| s.duration).sum();
            format!("ramping {start_vus}→{max_target} VUs over {total_dur:?}")
        }
        ExecutorType::ConstantArrivalRate {
            rate,
            duration,
            pre_allocated_vus,
            ..
        } => {
            format!("{rate} iters/s for {duration:?} ({pre_allocated_vus} pre-allocated VUs)")
        }
        ExecutorType::RampingArrivalRate {
            start_rate,
            stages,
            pre_allocated_vus,
            ..
        } => {
            let max_target = stages.iter().map(|s| s.target).max().unwrap_or(0);
            let total_dur: std::time::Duration = stages.iter().map(|s| s.duration).sum();
            format!(
                "ramping {start_rate}→{max_target} iters/s over {total_dur:?} ({pre_allocated_vus} pre-allocated VUs)"
            )
        }
        ExecutorType::PerVuIterations {
            vus, iterations, ..
        } => {
            format!("{vus} VUs × {iterations} iterations each")
        }
        ExecutorType::SharedIterations {
            vus, iterations, ..
        } => {
            format!("{iterations} iterations shared across {vus} VUs")
        }
    }
}

fn executor_name(executor: &ExecutorType) -> &'static str {
    match executor {
        ExecutorType::ConstantVus { .. } => "constant-vus",
        ExecutorType::RampingVus { .. } => "ramping-vus",
        ExecutorType::ConstantArrivalRate { .. } => "constant-arrival-rate",
        ExecutorType::RampingArrivalRate { .. } => "ramping-arrival-rate",
        ExecutorType::PerVuIterations { .. } => "per-vu-iterations",
        ExecutorType::SharedIterations { .. } => "shared-iterations",
    }
}
