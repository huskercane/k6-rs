use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use rquickjs::{CatchResultExt, Context as JsContext, Function};

use k6_core::backpressure::Backpressure;
use k6_core::metrics::BuiltinMetrics;
use k6_core::traits::HttpClient;

use crate::runtime;
use crate::vu_sched::BatchLimits;

/// A virtual user backed by a QuickJS JS context.
///
/// Each VU owns its own QuickJS Runtime + Context for full isolation.
/// The script is compiled once and the default function is called
/// repeatedly for each iteration.
pub struct QuickJsVu {
    hook_cancel: Option<tokio_util::sync::CancellationToken>,
    ctx: JsContext,
    vu_id: u32,
    iteration: u32,
    metrics: Option<BuiltinMetrics>,
    /// Which function to call per iteration. None = "__k6_default", Some("fn") = named export.
    exec_fn: Option<String>,
}

impl QuickJsVu {
    /// Create a new VU with the given ID and script source.
    ///
    /// The script should already be transformed via `prepare_script()`.
    /// `export default function` should be rewritten to set `globalThis.__k6_default`.
    pub fn new(vu_id: u32, script: &str, env: &[(String, String)]) -> Result<Self> {
        let rt = runtime::create_runtime()?;
        let ctx = runtime::create_context(&rt)?;

        ctx.with(|ctx| {
            // Set k6 globals
            let globals = ctx.globals();
            globals.set("__VU", vu_id).context("failed to set __VU")?;
            globals
                .set("__ITER", 0i32)
                .context("failed to set __ITER")?;

            // Set __ENV
            let env_obj = rquickjs::Object::new(ctx.clone()).context("failed to create __ENV")?;
            for (key, val) in env {
                env_obj.set(key.as_str(), val.as_str())?;
            }
            globals.set("__ENV", env_obj)?;

            // Register console.log/warn/error
            crate::api::console::register(&ctx, Default::default())?;

            // Register Phase 3 modules (no dependencies)
            crate::api::encoding::register(&ctx)?;
            crate::api::crypto::register(&ctx)?;
            crate::api::execution::register(&ctx)?;
            crate::api::html::register(&ctx)?;
            crate::api::secrets::register(&ctx)?;
            crate::api::csv::register(&ctx)?;
            crate::api::fs::register(&ctx)?;
            crate::api::streams::register(&ctx)?;
            crate::api::webcrypto::register(&ctx)?;

            // Register fail() and randomSeed()
            Self::register_fail(&ctx)?;
            Self::register_random_seed(&ctx)?;

            // Evaluate the script
            evaluate_script(&ctx, script)?;

            Ok::<_, anyhow::Error>(())
        })?;

        // Run pending jobs
        runtime::drain_pending_jobs(&ctx);

        Ok(Self {
            hook_cancel: None,
            ctx,
            vu_id,
            iteration: 0,
            metrics: None,
            exec_fn: None,
        })
    }

    /// Create a new VU with full k6 API support (HTTP, check, sleep, group).
    ///
    /// This is the constructor used in production. The script should be
    /// pre-processed via `prepare_script()`.
    pub fn new_with_http<C: HttpClient + 'static>(
        vu_id: u32,
        script: &str,
        env: &[(String, String)],
        handle: tokio::runtime::Handle,
        client: Arc<C>,
        backpressure: Backpressure,
    ) -> Result<Self> {
        Self::new_with_http_and_metrics(vu_id, script, env, handle, client, backpressure, None)
    }

    /// Create a new VU with full k6 API and metrics collection.
    pub fn new_with_http_and_metrics<C: HttpClient + 'static>(
        vu_id: u32,
        script: &str,
        env: &[(String, String)],
        handle: tokio::runtime::Handle,
        client: Arc<C>,
        backpressure: Backpressure,
        metrics: Option<BuiltinMetrics>,
    ) -> Result<Self> {
        Self::new_full(
            vu_id,
            script,
            env,
            handle,
            client,
            backpressure,
            metrics,
            None,
        )
    }

    /// Create a new VU with full k6 API, metrics, and file system access.
    ///
    /// `script_dir` enables `open()` for reading files relative to the script location.
    pub fn new_full<C: HttpClient + 'static>(
        vu_id: u32,
        script: &str,
        env: &[(String, String)],
        handle: tokio::runtime::Handle,
        client: Arc<C>,
        backpressure: Backpressure,
        metrics: Option<BuiltinMetrics>,
        script_dir: Option<PathBuf>,
    ) -> Result<Self> {
        Self::new_full_with_console(
            vu_id,
            script,
            env,
            handle,
            client,
            backpressure,
            metrics,
            script_dir,
            None,
            BatchLimits::default(),
        )
    }

    /// Create a new VU with all options including console output redirection.
    ///
    /// `sleep`, HTTP, WebSocket and gRPC calls block on `handle`, so neither this
    /// nor the hooks may run on a thread that is driving the runtime.
    pub fn new_full_with_console<C: HttpClient + 'static>(
        vu_id: u32,
        script: &str,
        env: &[(String, String)],
        handle: tokio::runtime::Handle,
        client: Arc<C>,
        backpressure: Backpressure,
        metrics: Option<BuiltinMetrics>,
        script_dir: Option<PathBuf>,
        console_output: Option<k6_core::console::ConsoleSink>,
        batch_limits: BatchLimits,
    ) -> Result<Self> {
        Self::new_full_with_control(
            vu_id,
            script,
            env,
            handle,
            client,
            backpressure,
            metrics,
            script_dir,
            console_output,
            batch_limits,
            None,
        )
    }

    pub fn new_full_with_control<C: HttpClient + 'static>(
        vu_id: u32,
        script: &str,
        env: &[(String, String)],
        handle: tokio::runtime::Handle,
        client: Arc<C>,
        backpressure: Backpressure,
        metrics: Option<BuiltinMetrics>,
        script_dir: Option<PathBuf>,
        console_output: Option<k6_core::console::ConsoleSink>,
        batch_limits: BatchLimits,
        control: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<Self> {
        Self::build(
            vu_id,
            script,
            env,
            handle,
            client,
            backpressure,
            metrics,
            script_dir,
            console_output,
            batch_limits,
            control,
            |_| Ok(()),
        )
    }

    /// Run the script's init code with the full k6 API but no network access, and
    /// return the options it exports. Any init error is returned: options that were
    /// not reached would otherwise be replaced by the default load.
    ///
    /// `script` must be transformed by `prepare_script_with_dir()`. As with
    /// [`Self::new_full_with_console`], do not call this on a thread that is driving
    /// the runtime.
    pub fn exported_options(
        script: &str,
        env: &[(String, String)],
        script_dir: Option<PathBuf>,
        handle: tokio::runtime::Handle,
    ) -> Result<serde_json::Value> {
        let attempts = NetworkAttempts::default();
        let vu = Self::build(
            0,
            script,
            env,
            handle,
            Arc::new(RefusingClient(attempts.clone())),
            Backpressure::new(1),
            Some(BuiltinMetrics::new()),
            script_dir,
            // Init code runs again in every other context, and those do print.
            Some(k6_core::console::ConsoleSink::discard()),
            BatchLimits::default(),
            None,
            |ctx| {
                // Every WebSocket and gRPC call needs a connection from one of these.
                for (function, what) in [
                    ("__ws_open", "opens a WebSocket"),
                    ("__grpc_connect", "opens a gRPC connection"),
                ] {
                    let attempts = attempts.clone();
                    let refuse = move || -> rquickjs::Result<()> {
                        Err(rquickjs::Error::new_from_js_message(
                            "call",
                            "connection",
                            attempts.refuse(what).to_string(),
                        ))
                    };
                    ctx.globals()
                        .set(function, Function::new(ctx.clone(), refuse)?)?;
                }
                Ok(())
            },
        );
        // Checked first: init code may have caught the refusal, or failed due to it.
        if let Some(what) = attempts.0.get() {
            anyhow::bail!(
                "the script {what} in the init context, which is not supported; \
                 move it to setup() or the default function"
            );
        }
        vu?.options()
    }

    /// `before_script` runs once the k6 API is registered.
    #[allow(clippy::too_many_arguments)]
    fn build<C: HttpClient + 'static>(
        vu_id: u32,
        script: &str,
        env: &[(String, String)],
        handle: tokio::runtime::Handle,
        client: Arc<C>,
        backpressure: Backpressure,
        metrics: Option<BuiltinMetrics>,
        script_dir: Option<PathBuf>,
        console_output: Option<k6_core::console::ConsoleSink>,
        batch_limits: BatchLimits,
        control: Option<tokio_util::sync::CancellationToken>,
        before_script: impl FnOnce(&rquickjs::Ctx<'_>) -> Result<()>,
    ) -> Result<Self> {
        let hook_cancel = control.clone();
        let rt = runtime::create_runtime()?;
        if let Some(control) = control.clone() {
            rt.set_interrupt_handler(Some(Box::new(move || control.is_cancelled())));
        }
        let ctx = runtime::create_context(&rt)?;

        ctx.with(|ctx| {
            let globals = ctx.globals();
            globals.set("__VU", vu_id).context("failed to set __VU")?;
            globals
                .set("__ITER", 0i32)
                .context("failed to set __ITER")?;

            let env_obj = rquickjs::Object::new(ctx.clone())?;
            for (key, val) in env {
                env_obj.set(key.as_str(), val.as_str())?;
            }
            globals.set("__ENV", env_obj)?;

            crate::api::console::register(&ctx, console_output.unwrap_or_default())?;

            // Register Phase 3 modules (no dependencies)
            crate::api::encoding::register(&ctx)?;
            crate::api::crypto::register(&ctx)?;
            crate::api::execution::register(&ctx)?;
            crate::api::html::register(&ctx)?;
            crate::api::secrets::register(&ctx)?;
            crate::api::csv::register(&ctx)?;
            crate::api::fs::register(&ctx)?;
            crate::api::streams::register(&ctx)?;
            crate::api::webcrypto::register(&ctx)?;

            // Register fail() and randomSeed()
            Self::register_fail(&ctx)?;
            Self::register_random_seed(&ctx)?;

            // Register open() if script directory is known
            if let Some(dir) = script_dir {
                Self::register_open(&ctx, dir)?;
            }

            // Register all k6 API shims
            crate::api::http::register_with_metrics(
                &ctx,
                handle.clone(),
                client,
                backpressure,
                metrics.clone(),
                batch_limits,
            )?;
            crate::api::check::register_with_metrics(&ctx, metrics.clone())?;
            crate::api::check::register_group_with_metrics(&ctx, metrics.clone())?;
            if let Some(control) = control {
                let sleep_handle = handle.clone();
                ctx.globals().set("sleep", Function::new(ctx.clone(), move |seconds: f64| {
                    sleep_handle.block_on(async {tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_secs_f64(seconds.max(0.0))) => {},
                        _ = control.cancelled() => {},
                    }});
                })?)?;
            } else {crate::api::sleep::register(&ctx, handle.clone())?;}
            crate::api::timers::register(&ctx)?;

            // Register WebSocket support (k6/ws)
            crate::api::ws::register(&ctx, handle.clone(), metrics.clone())?;

            // Register gRPC support (k6/net/grpc)
            crate::api::grpc::register(&ctx, handle, metrics.clone())?;

            // Register custom metrics constructors (Trend, Counter, Rate, Gauge)
            if let Some(ref m) = metrics {
                crate::api::metrics::register(&ctx, m.registry.clone())?;
            }

            before_script(&ctx)?;

            // Evaluate the script
            evaluate_script(&ctx, script)?;

            Ok::<_, anyhow::Error>(())
        })?;

        runtime::drain_pending_jobs(&ctx);

        // Disable open() in VU context (init is done)
        ctx.with(|ctx| {
            let _ = ctx.globals().set("__open_init_only", false);
        });

        Ok(Self {
            hook_cancel,
            ctx,
            vu_id,
            iteration: 0,
            metrics,
            exec_fn: None,
        })
    }

    /// The options the script exports, as they are once init code has finished.
    /// An empty object if it exports none.
    fn options(&self) -> Result<serde_json::Value> {
        let json: Option<String> = self.ctx.with(|ctx| {
            ctx.eval(
                "globalThis.__k6_options == null ? null : (JSON.stringify(__k6_options) ?? 'null')",
            )
            .catch(&ctx)
            .map_err(|e| anyhow::anyhow!("reading the exported options: {e}"))
        })?;
        let Some(json) = json else {
            return Ok(serde_json::json!({}));
        };
        let options: serde_json::Value = serde_json::from_str(&json)?;
        anyhow::ensure!(
            options.is_object(),
            "the exported options must be an object"
        );
        Ok(options)
    }

    /// Attach metrics collection to this VU.
    pub fn set_metrics(&mut self, metrics: BuiltinMetrics) {
        self.metrics = Some(metrics);
    }

    fn register_open(ctx: &rquickjs::Ctx<'_>, script_dir: PathBuf) -> Result<()> {
        let globals = ctx.globals();

        // __open_init_only flag — set to true during init, false during VU execution
        globals.set("__open_init_only", true)?;

        globals.set(
            "__open_file",
            Function::new(
                ctx.clone(),
                move |path: String| -> rquickjs::Result<String> {
                    let resolved = if Path::new(&path).is_absolute() {
                        PathBuf::from(&path)
                    } else {
                        script_dir.join(&path)
                    };
                    std::fs::read_to_string(&resolved).map_err(|e| {
                        rquickjs::Error::new_from_js_message(
                            "string",
                            "string",
                            &format!("open({path}): {e}"),
                        )
                    })
                },
            )?,
        )?;

        ctx.eval::<(), _>(
            r#"
            globalThis.open = function(path, mode) {
                if (!__open_init_only) {
                    throw new Error('open() can only be called in the init context (i.e. the global scope), not inside VU code');
                }
                return __open_file(String(path));
            };
        "#,
        )?;
        Ok(())
    }

    // pub(crate): reused by the coroutine VU (crate::coroutine_vu) so the seeded
    // PRNG / fail() have ONE source of truth — no second impl to drift.
    pub(crate) fn register_fail(ctx: &rquickjs::Ctx<'_>) -> Result<()> {
        ctx.eval::<(), _>(
            r#"
            globalThis.fail = function(msg) {
                throw new Error('fail: ' + (msg || 'test aborted'));
            };
        "#,
        )?;
        Ok(())
    }

    pub(crate) fn register_random_seed(ctx: &rquickjs::Ctx<'_>) -> Result<()> {
        // randomSeed() replaces Math.random with a seeded PRNG (xorshift32)
        // for reproducible test runs, matching k6 behavior.
        ctx.eval::<(), _>(
            r#"
            globalThis.randomSeed = function(seed) {
                var state = seed | 0;
                if (state === 0) state = 1;
                Math.random = function() {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    return (state >>> 0) / 4294967296;
                };
            };
        "#,
        )?;
        Ok(())
    }

    /// Get the VU ID.
    pub fn vu_id(&self) -> u32 {
        self.vu_id
    }

    /// Get current iteration count.
    pub fn iteration(&self) -> u32 {
        self.iteration
    }

    /// Set the function name to call per iteration (for `exec` scenario option).
    pub fn set_exec_fn(&mut self, name: &str) {
        self.exec_fn = Some(name.to_string());
    }

    /// Check if the script defines a handleSummary() function.
    pub fn has_handle_summary(&self) -> bool {
        self.ctx.with(|ctx| {
            ctx.globals()
                .get::<_, rquickjs::Value>("handleSummary")
                .map(|v| v.is_function())
                .unwrap_or(false)
        })
    }

    /// Execute handleSummary(data) and return the output map.
    ///
    /// Returns a map of destination → content:
    /// - "stdout" → printed to stdout
    /// - "stderr" → printed to stderr
    /// - "path/to/file" → written to file
    pub fn run_handle_summary(&mut self, data_json: &str) -> Result<Vec<(String, String)>> {
        let data_json = data_json.to_string();
        let results = self.ctx.with(|ctx| -> Result<Vec<(String, String)>> {
            let globals = ctx.globals();
            let func: Function = globals
                .get("handleSummary")
                .context("handleSummary not found")?;

            // Parse data and call handleSummary
            let data: rquickjs::Value = ctx
                .eval::<rquickjs::Value, _>(format!(
                    "JSON.parse('{}')",
                    data_json.replace('\\', "\\\\").replace('\'', "\\'")
                ))
                .catch(&ctx)
                .map_err(|e| anyhow::anyhow!("failed to parse summary data: {e:?}"))?;

            let result: rquickjs::Value = func
                .call((data,))
                .catch(&ctx)
                .map_err(|e| anyhow::anyhow!("handleSummary() error: {e:?}"))?;
            let result = self.resolve_hook_result("handleSummary", result)?;

            // Result should be an object: { "stdout": "...", "file.json": "..." }
            let mut outputs = Vec::new();
            if let Some(obj) = result.as_object() {
                for entry in obj.props::<String, String>() {
                    if let Ok((key, val)) = entry {
                        outputs.push((key, val));
                    }
                }
            }

            Ok(outputs)
        })?;

        runtime::drain_pending_jobs(&self.ctx);
        Ok(results)
    }

    /// Check if the script defines a setup() function.
    pub fn has_setup(&self) -> bool {
        self.ctx.with(|ctx| {
            ctx.globals()
                .get::<_, rquickjs::Value>("setup")
                .map(|v| v.is_function())
                .unwrap_or(false)
        })
    }

    /// Check if the script defines a teardown() function.
    pub fn has_teardown(&self) -> bool {
        self.ctx.with(|ctx| {
            ctx.globals()
                .get::<_, rquickjs::Value>("teardown")
                .map(|v| v.is_function())
                .unwrap_or(false)
        })
    }

    fn resolve_hook_result<'js>(
        &self,
        hook: &str,
        value: rquickjs::Value<'js>,
    ) -> Result<rquickjs::Value<'js>> {
        let Some(promise) = value.as_promise() else {
            return Ok(value);
        };
        let ctx = promise.ctx();
        while promise.state() == rquickjs::promise::PromiseState::Pending {
            if let Some(cancel) = &self.hook_cancel {
                anyhow::ensure!(!cancel.is_cancelled(), "lifecycle execution interrupted");
            }
            // drain_jobs stops at the first throwing microtask. That job may
            // be unrelated to the hook, so resume draining while it is pending.
            if ctx.drain_jobs().is_ok()
                && promise.state() == rquickjs::promise::PromiseState::Pending
            {
                anyhow::ensure!(
                    self.hook_cancel.is_some(),
                    "{hook}() promise is still pending with no jobs left"
                );
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        promise
            .result()
            .expect("settled hook promise")
            .catch(ctx)
            .map_err(|error| anyhow::anyhow!("{hook}() error: {error}"))
    }

    /// Execute setup() and return the JSON-serialized result.
    /// The result is stored as `__k6_setup_data` for use in iterations.
    pub fn run_setup(&mut self) -> Result<Option<String>> {
        let result = self.ctx.with(|ctx| -> Result<Option<String>> {
            let globals = ctx.globals();
            let setup_fn: Function = match globals.get("setup") {
                Ok(f) => f,
                Err(_) => return Ok(None),
            };

            let result: rquickjs::Value = setup_fn
                .call(())
                .catch(&ctx)
                .map_err(|e| anyhow::anyhow!("setup() error: {e:?}"))?;

            let result = self.resolve_hook_result("setup", result)?;
            // Explicit JSON null is distinct from an undefined setup result.
            if result.is_undefined() {
                Ok(None)
            } else {
                let json_fn: Function = ctx.eval("JSON.stringify").unwrap();
                let json: String = json_fn
                    .call((result,))
                    .catch(&ctx)
                    .map_err(|e| anyhow::anyhow!("failed to serialize setup data: {e:?}"))?;
                Ok(Some(json))
            }
        })?;

        runtime::drain_pending_jobs(&self.ctx);

        // Store setup data as global for this VU
        if let Some(ref json) = result {
            self.set_setup_data(json)?;
        }

        Ok(result)
    }

    /// Set the setup data from JSON string (for VUs that didn't run setup themselves).
    pub fn set_setup_data(&mut self, json: &str) -> Result<()> {
        let json_owned = json.to_string();
        self.ctx.with(|ctx| -> Result<()> {
            ctx.eval::<(), _>(format!(
                "globalThis.__k6_setup_data = JSON.parse('{}');",
                json_owned.replace('\\', "\\\\").replace('\'', "\\'")
            ))
            .catch(&ctx)
            .map_err(|e| anyhow::anyhow!("failed to set setup data: {e:?}"))?;
            Ok(())
        })
    }

    /// Execute teardown(data).
    pub fn run_teardown(&mut self) -> Result<()> {
        self.ctx.with(|ctx| -> Result<()> {
            let globals = ctx.globals();
            let teardown_fn: Function = match globals.get("teardown") {
                Ok(f) => f,
                Err(_) => return Ok(()),
            };

            let data: rquickjs::Value = ctx
                .eval("typeof __k6_setup_data !== 'undefined' ? __k6_setup_data : undefined")
                .unwrap_or(rquickjs::Value::new_undefined(ctx.clone()));

            let result = teardown_fn
                .call::<_, rquickjs::Value>((data,))
                .catch(&ctx)
                .map_err(|e| anyhow::anyhow!("teardown() error: {e:?}"))?;
            self.resolve_hook_result("teardown", result)?;

            Ok(())
        })?;

        runtime::drain_pending_jobs(&self.ctx);
        Ok(())
    }
}

impl QuickJsVu {
    /// Run the default (or named `exec`) function once. The per-VU ITERATION
    /// executor path is gone (the coroutine pool replaced it); this survives as
    /// the one-shot eval primitive the lifecycle hooks + tests use.
    pub fn run_iteration(&mut self) -> Result<()> {
        let iteration = self.iteration;
        self.iteration += 1;

        let start = Instant::now();

        self.ctx.with(|ctx| {
            // Update __ITER
            let globals = ctx.globals();
            globals.set("__ITER", iteration)?;

            // Call the exec function (default or named), passing setup data if available
            let fn_name = match &self.exec_fn {
                Some(name) => name.as_str(),
                None => "__k6_default",
            };
            let func: Function = globals.get(fn_name).with_context(|| {
                if self.exec_fn.is_none() {
                    "script must export a default function. \
                         Use: export default function() { ... }"
                        .to_string()
                } else {
                    format!("exec function '{fn_name}' not found")
                }
            })?;

            // Read setup data via a direct global lookup rather than
            // `ctx.eval` of a source string. `eval` re-tokenizes, re-parses,
            // and re-generates bytecode on *every* iteration — a QuickJS
            // parse hotspot (js_parse_*, __JS_NewAtom, next_token) that showed
            // up as ~25-30% of on-CPU time in early profiles. A missing global
            // reads back as `undefined` by JS semantics, so the old
            // `typeof ... !== 'undefined'` guard is unnecessary.
            let data: rquickjs::Value = globals
                .get("__k6_setup_data")
                .unwrap_or_else(|_| rquickjs::Value::new_undefined(ctx.clone()));

            func.call::<_, rquickjs::Value>((data,))
                .catch(&ctx)
                .map_err(|e| anyhow::anyhow!("iteration error: {e:?}"))?;

            Ok::<_, anyhow::Error>(())
        })?;

        // Run any pending jobs
        runtime::drain_pending_jobs(&self.ctx);

        let duration = start.elapsed();

        // Record iteration metrics
        if let Some(ref metrics) = self.metrics {
            metrics.record_iteration(duration.as_secs_f64() * 1000.0);
        }

        Ok(())
    }
}

/// What the script first tried to do on the network while that was not allowed.
#[derive(Clone, Default)]
struct NetworkAttempts(Arc<std::sync::OnceLock<&'static str>>);

impl NetworkAttempts {
    fn refuse(&self, what: &'static str) -> anyhow::Error {
        let _ = self.0.set(what);
        anyhow::anyhow!("network access is not supported in the init context")
    }
}

struct RefusingClient(NetworkAttempts);

impl HttpClient for RefusingClient {
    async fn send(&self, _: k6_core::traits::HttpRequest) -> Result<k6_core::traits::HttpResponse> {
        Err(self.0.refuse("makes an HTTP request"))
    }
}

/// Evaluate the user's script, telling a script that does not parse from one that
/// throws.
fn evaluate_script(ctx: &rquickjs::Ctx<'_>, script: &str) -> Result<()> {
    ctx.eval::<(), _>(script)
        .catch(ctx)
        .map_err(|e| match syntax_error(&e, script) {
            Some(message) => anyhow::anyhow!(message),
            None => anyhow::anyhow!("script evaluation error: {e:?}"),
        })
}

/// The message for a script that does not parse, or `None` if `error` was thrown
/// by running it.
fn syntax_error(error: &rquickjs::CaughtError<'_>, script: &str) -> Option<String> {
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
    let line = location
        .split_once(':')
        .and_then(|(line, _)| {
            script
                .lines()
                .nth(line.parse::<usize>().ok()?.checked_sub(1)?)
        })
        .unwrap_or_default();
    let hint = if line.trim_start().starts_with("import") {
        // Well-formed imports were removed when the script was prepared.
        "\nthis import is malformed or not supported"
    } else if message.contains("export") {
        "\nk6-rs needs each `export` to start on its own line, and supports only \
         exported functions, `const`, `let` and `var`"
    } else {
        ""
    };
    Some(format!(
        "script syntax error at {location}: {message}{hint}"
    ))
}

/// Wraps a k6-style script so that `export default function` and
/// `export const options` are accessible as globals.
///
/// QuickJS module exports are not directly accessible from Rust,
/// so we rewrite the script to assign them to `globalThis`.
///
/// If `script_dir` is provided, local file imports (starting with `./ ` or `../`)
/// are resolved and inlined. k6 built-in imports (k6/*, k6) are removed.
pub fn prepare_script(source: &str) -> String {
    prepare_script_with_dir(source, None)
}

/// Same as `prepare_script` but resolves local imports relative to `script_dir`.
pub fn prepare_script_with_dir(source: &str, script_dir: Option<&Path>) -> String {
    // Only the script being run configures the load. An imported module's `options`
    // are an ordinary export.
    prepare_module(source, script_dir, "__k6_options")
}

/// Rewrite one module. `options_global` is where its exported `options` can be read.
fn prepare_module(source: &str, script_dir: Option<&Path>, options_global: &str) -> String {
    let mut output = String::new();
    let mut inlined_files: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    let mut rest = source;
    while !rest.is_empty() {
        // Whatever follows an import on its line is handled by the next pass, as if
        // it started a line of its own.
        if let Some(import) = parse_import(rest) {
            let declaration = &rest[..import.len];
            match script_dir.and_then(|dir| ImportedFile::resolve(import.path, dir)) {
                Some(file) => file.inline_into(&mut output, &mut inlined_files),
                // The k6 APIs are globals, so a built-in import is dropped. Its line
                // breaks stay, to keep line numbers in error messages right.
                None => output.extend(declaration.chars().filter(|c| *c == '\n')),
            }
            rest = &rest[import.len..];
            continue;
        }

        let (line, next) = rest.split_once('\n').unwrap_or((rest, ""));
        let line = line.strip_suffix('\r').unwrap_or(line);
        rest = next;
        let trimmed = line.trim();
        if trimmed.starts_with("export default function")
            || trimmed.starts_with("export default async function")
        {
            // export default [async] function() {...} → globalThis.__k6_default = [async] function() {...}
            // (async default fns are needed for await http.asyncRequest / Promise.all.)
            let rest = trimmed.strip_prefix("export default ").unwrap();
            output.push_str("globalThis.__k6_default = ");
            output.push_str(rest);
            output.push('\n');
        } else if trimmed.starts_with("export function")
            || trimmed.starts_with("export async function")
        {
            let rest = trimmed.strip_prefix("export ").unwrap();
            if let Some(name) = rest
                .strip_prefix("async ")
                .unwrap_or(rest)
                .strip_prefix("function ")
                .and_then(|s| s.split('(').next())
            {
                output.push_str(&format!("globalThis.{name} = "));
            }
            output.push_str(rest);
            output.push('\n');
        } else if trimmed.starts_with("export let ")
            || trimmed.starts_with("export var ")
            || trimmed.starts_with("export const ")
        {
            let (keyword, rest) = trimmed["export ".len()..].split_once(' ').unwrap();
            match exported_name(rest) {
                Some(("options", after_name)) => {
                    // Stays a variable, read through a getter: the script may assign
                    // it again, and another module may have its own. Defining the
                    // getter fails, harmlessly, if the script being run has a
                    // `var options`, as it then cannot import this one.
                    output.push_str(&format!(
                        "Reflect.defineProperty(globalThis, '{options_global}', \
                         {{ get: () => options, configurable: true }}); \
                         {keyword} options{after_name}"
                    ));
                }
                // export const/let/var foo = ... → globalThis.foo = ...
                Some((name, after_name)) => {
                    output.push_str(&format!("globalThis.{name}{after_name}"));
                }
                // Left as it is, which QuickJS rejects.
                None => output.push_str(line),
            }
            output.push('\n');
        } else {
            output.push_str(line);
            output.push('\n');
        }
    }

    output
}

/// Split `name = value` after its name. `None` if the name is not written plainly on
/// this line, such as a destructuring pattern or a name with escapes.
fn exported_name(declaration: &str) -> Option<(&str, &str)> {
    let declaration = skip_trivia(declaration)?;
    let end = declaration
        .find(|c| !is_ident_char(c))
        .unwrap_or(declaration.len());
    let (name, after) = declaration.split_at(end);
    (!name.is_empty() && !after.starts_with('\\')).then_some((name, after))
}

/// A local file or `k6/x/` extension whose source replaces its import.
struct ImportedFile<'a> {
    specifier: &'a str,
    path: PathBuf,
    is_extension: bool,
}

impl<'a> ImportedFile<'a> {
    /// `None` for modules that are not files, such as `k6/http`.
    fn resolve(specifier: &'a str, dir: &Path) -> Option<Self> {
        let (path, is_extension) = if let Some(name) = specifier.strip_prefix("k6/x/") {
            let extensions = dir.join("extensions");
            let file = extensions.join(format!("{name}.js"));
            let path = if file.exists() {
                file
            } else {
                extensions.join(name).join("index.js")
            };
            (path, true)
        } else if specifier.starts_with("./") || specifier.starts_with("../") {
            (dir.join(specifier), false)
        } else {
            return None;
        };
        Some(Self {
            specifier,
            path,
            is_extension,
        })
    }

    fn inline_into(&self, output: &mut String, inlined: &mut std::collections::HashSet<PathBuf>) {
        let specifier = self.specifier;
        if !inlined.insert(self.path.clone()) {
            output.push_str(&format!("// already inlined: {specifier}\n"));
            return;
        }
        match std::fs::read_to_string(&self.path) {
            Ok(contents) => {
                let label = if self.is_extension {
                    "extension"
                } else {
                    "inlined"
                };
                output.push_str(&format!("// {label}: {specifier}\n"));
                // Its own scope, so that only its exports reach the importing script.
                output.push_str(";(function () {\n");
                output.push_str(&prepare_module(&contents, self.path.parent(), "options"));
                output.push_str("\n})();\n");
            }
            Err(e) if self.is_extension => {
                output.push_str(&format!("// ERROR: extension {specifier} not found: {e}\n"))
            }
            Err(e) => {
                output.push_str(&format!("// ERROR: could not import {specifier}: {e}\n"));
            }
        }
    }
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// An import declaration at the start of some source text.
#[derive(Debug, PartialEq)]
struct ImportDeclaration<'a> {
    path: &'a str,
    /// Bytes up to the end of the declaration, with its semicolon if it has one.
    len: usize,
}

/// Parse the import declaration that `source` starts with, which may span lines.
///
/// Returns `None` for anything else, including `import()`, `import.meta` and
/// malformed imports. Those are left in the script for QuickJS to judge.
fn parse_import(source: &str) -> Option<ImportDeclaration<'_>> {
    let mut rest = source.trim_start().strip_prefix("import")?;
    if rest.starts_with(is_ident_char) {
        return None;
    }
    let mut bindings = Vec::new();
    let mut token = next_token(&mut rest)?;
    if !is_string(token) {
        let has_default = is_binding(token);
        if has_default {
            bindings.push(token);
            token = next_token(&mut rest)?;
        }
        if !has_default || token == "," {
            if has_default {
                token = next_token(&mut rest)?;
            }
            match token {
                "*" => {
                    if next_token(&mut rest)? != "as" {
                        return None;
                    }
                    bindings.push(next_token(&mut rest)?);
                }
                "{" => parse_named_imports(&mut rest, &mut bindings)?,
                _ => return None,
            }
            token = next_token(&mut rest)?;
        }
        if token != "from" {
            return None;
        }
        token = next_token(&mut rest)?;
        if !is_string(token) {
            return None;
        }
    }
    let path = &token[1..token.len() - 1];
    let mut seen = std::collections::HashSet::new();
    if !bindings
        .iter()
        .all(|name| is_binding(name) && seen.insert(name))
    {
        return None;
    }

    let after_path = rest.trim_start_matches([' ', '\t', '\r']);
    if let Some(after) = after_path.strip_prefix(';') {
        rest = after;
    } else if !(after_path.is_empty() || after_path.starts_with(['\n', '/'])) {
        // Without a semicolon, only a line break can end the declaration.
        return None;
    }
    Some(ImportDeclaration {
        path,
        len: source.len() - rest.len(),
    })
}

/// Parse `a, b as c, 'd-e' as f }`, after the opening brace.
fn parse_named_imports<'a>(rest: &mut &'a str, bindings: &mut Vec<&'a str>) -> Option<()> {
    let mut token = next_token(rest)?;
    while token != "}" {
        let name = token;
        if !is_string(name) && !name.starts_with(is_ident_char) {
            return None;
        }
        token = next_token(rest)?;
        // `as` can itself be imported, but is then followed by `,` or `}`.
        let binding = if token == "as" {
            let alias = next_token(rest)?;
            token = next_token(rest)?;
            alias
        } else {
            name
        };
        bindings.push(binding);
        match token {
            "," => token = next_token(rest)?,
            "}" => {}
            _ => return None,
        }
    }
    Some(())
}

/// Take the next word, string or punctuator of an import declaration.
fn next_token<'a>(rest: &mut &'a str) -> Option<&'a str> {
    let source = skip_trivia(rest)?;
    let first = source.chars().next()?;
    let len = match first {
        '\'' | '"' => {
            let end = 1 + source[1..].find([first, '\n'])?;
            if !source[end..].starts_with(first) {
                return None;
            }
            end + 1
        }
        '{' | '}' | ',' | '*' => 1,
        c if is_ident_char(c) => source.find(|c| !is_ident_char(c)).unwrap_or(source.len()),
        _ => return None,
    };
    let (token, after) = source.split_at(len);
    *rest = after;
    Some(token)
}

fn is_string(token: &str) -> bool {
    token.starts_with(['\'', '"'])
}

/// Whether a token can name an imported binding.
fn is_binding(token: &str) -> bool {
    #[rustfmt::skip]
    const RESERVED: &[&str] = &[
        "arguments", "await", "break", "case", "catch", "class", "const", "continue",
        "debugger", "default", "delete", "do", "else", "enum", "eval", "export", "extends",
        "false", "finally", "for", "function", "if", "implements", "import", "in",
        "instanceof", "interface", "let", "new", "null", "package", "private", "protected",
        "public", "return", "static", "super", "switch", "this", "throw", "true", "try",
        "typeof", "var", "void", "while", "with", "yield",
    ];
    token.starts_with(|c: char| is_ident_char(c) && !c.is_numeric()) && !RESERVED.contains(&token)
}

/// Skip whitespace and comments. `None` if a block comment is not closed.
fn skip_trivia(mut source: &str) -> Option<&str> {
    loop {
        source = source.trim_start();
        if let Some(comment) = source.strip_prefix("//") {
            source = &comment[comment.find('\n')?..];
        } else if let Some(comment) = source.strip_prefix("/*") {
            source = comment.split_once("*/")?.1;
        } else {
            return Some(source);
        }
    }
}

/// Extract named imports from an import statement.
/// e.g. `import { foo, bar } from 'k6/x/mymodule'` → `["foo", "bar"]`
#[cfg(test)]
fn extract_import_names(import_line: &str) -> Option<Vec<&str>> {
    let open = import_line.find('{')?;
    let close = import_line.find('}')?;
    let inner = &import_line[open + 1..close];
    let names: Vec<&str> = inner
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if names.is_empty() { None } else { Some(names) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lifecycle_hooks_await_promises_and_preserve_explicit_null() {
        let mut vu = QuickJsVu::new(0, "function setup() { return Promise.resolve(null); } function teardown(data) { if (data !== null) throw Error('lost null'); return Promise.reject(Error('rejected teardown')); }", &[]).unwrap();
        assert_eq!(vu.run_setup().unwrap().as_deref(), Some("null"));
        let error = vu.run_teardown().unwrap_err().to_string();
        assert!(error.contains("rejected teardown"), "{error}");
        let mut vu = QuickJsVu::new(
            0,
            "function setup() { return Promise.resolve({token:42}); }",
            &[],
        )
        .unwrap();
        assert_eq!(vu.run_setup().unwrap().as_deref(), Some(r#"{"token":42}"#));
    }

    #[test]
    fn setup_reports_its_own_rejection_after_an_unrelated_error() {
        let mut vu = QuickJsVu::new(
            0,
            r#"
            async function setup() {
                queueMicrotask(() => { throw Error("other job"); });
                await Promise.resolve();
                throw Error("actual setup failure");
            }
        "#,
            &[],
        )
        .unwrap();
        let error = vu.run_setup().unwrap_err().to_string();
        assert!(error.contains("actual setup failure"), "{error}");
        assert!(!error.contains("other job"));
    }

    #[test]
    fn create_vu_and_run_iteration() {
        let script = r#"
            globalThis.__k6_default = function() {
                return 42;
            };
        "#;

        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();
        assert_eq!(vu.vu_id(), 1);
        assert_eq!(vu.iteration(), 0);

        vu.run_iteration().unwrap();
        assert_eq!(vu.iteration(), 1);
    }

    #[test]
    fn vu_has_env_access() {
        let script = r#"
            globalThis.__k6_default = function() {
                if (__ENV.BASE_URL !== 'http://localhost:8080') {
                    throw new Error('wrong BASE_URL: ' + __ENV.BASE_URL);
                }
            };
        "#;

        let env = vec![("BASE_URL".to_string(), "http://localhost:8080".to_string())];
        let mut vu = QuickJsVu::new(1, script, &env).unwrap();
        vu.run_iteration().unwrap();
    }

    #[test]
    fn vu_tracks_iteration_count() {
        let script = r#"
            globalThis.__k6_default = function() {};
        "#;

        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();

        for i in 1..=5 {
            vu.run_iteration().unwrap();
            assert_eq!(vu.iteration(), i);
        }
    }

    #[test]
    fn vu_exposes_zero_based_iteration_indexes_to_js() {
        // Upstream k6 exposes __ITER and execution.vu.iterationInInstance as
        // zero-based indexes during the iteration. QuickJsVu::iteration()
        // still reports the number of completed/started iterations to Rust.
        let script = r#"
            globalThis.__seen = [];
            globalThis.__k6_default = function() {
                __seen.push({
                    iter: __ITER,
                    vuIter: execution.vu.iterationInInstance,
                    scenarioIter: execution.scenario.iterationInInstance,
                    testIter: execution.scenario.iterationInTest,
                });
            };
        "#;

        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();
        vu.run_iteration().unwrap();
        vu.run_iteration().unwrap();

        vu.ctx.with(|ctx| {
            let first_iter: i32 = ctx.eval("__seen[0].iter").unwrap();
            let first_vu_iter: i32 = ctx.eval("__seen[0].vuIter").unwrap();
            let first_scenario_iter: i32 = ctx.eval("__seen[0].scenarioIter").unwrap();
            let first_test_iter: i32 = ctx.eval("__seen[0].testIter").unwrap();
            assert_eq!(first_iter, 0);
            assert_eq!(first_vu_iter, 0);
            assert_eq!(first_scenario_iter, 0);
            assert_eq!(first_test_iter, 0);

            let second_iter: i32 = ctx.eval("__seen[1].iter").unwrap();
            let second_vu_iter: i32 = ctx.eval("__seen[1].vuIter").unwrap();
            assert_eq!(second_iter, 1);
            assert_eq!(second_vu_iter, 1);
        });

        assert_eq!(vu.iteration(), 2);
    }

    #[test]
    fn vu_state_persists_across_iterations() {
        let script = r#"
            let counter = 0;
            globalThis.__k6_default = function() {
                counter++;
                globalThis.__counter = counter;
            };
        "#;

        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();

        vu.run_iteration().unwrap();
        vu.run_iteration().unwrap();
        vu.run_iteration().unwrap();

        vu.ctx.with(|ctx| {
            let counter: i32 = ctx.globals().get("__counter").unwrap();
            assert_eq!(counter, 3);
        });
    }

    #[test]
    fn vu_error_on_missing_default() {
        let script = "let x = 1;";
        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();
        let result = vu.run_iteration();
        assert!(result.is_err());
        let err = result.err().unwrap().to_string();
        assert!(err.contains("default function"), "error was: {err}");
    }

    #[test]
    fn vu_reports_js_errors() {
        let script = r#"
            globalThis.__k6_default = function() {
                throw new Error('intentional error');
            };
        "#;

        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();
        let result = vu.run_iteration();
        assert!(result.is_err());
    }

    #[test]
    fn prepare_script_transforms_exports() {
        let input = r#"
import http from 'k6/http';
import { check, sleep } from 'k6';

export const options = {
  vus: 10,
  duration: '30s',
};

export default function() {
  const res = http.get('http://test.k6.io');
}

export function setup() {
  console.log('setup');
}
"#;

        let output = prepare_script(input);

        assert!(output.contains("globalThis.__k6_default = function()"));
        assert!(output.contains("const options = {"));
        assert!(output.contains("globalThis.setup = function setup()"));
        assert!(!output.contains("import "), "output: {output}");
    }

    #[test]
    fn console_log_works() {
        let script = r#"
            globalThis.__k6_default = function() {
                console.log('hello from VU', __VU);
            };
        "#;

        let mut vu = QuickJsVu::new(42, script, &[]).unwrap();
        vu.run_iteration().unwrap();
    }

    #[test]
    fn prepare_and_run_k6_script() {
        // Test the full pipeline: prepare_script → QuickJsVu::new → run
        let k6_script = r#"
export const options = {
  vus: 10,
  duration: '30s',
};

export default function() {
  // In a real script this would call http.get etc.
  globalThis.__test_ran = true;
}
"#;

        let prepared = prepare_script(k6_script);
        let mut vu = QuickJsVu::new(1, &prepared, &[]).unwrap();
        vu.run_iteration().unwrap();

        vu.ctx.with(|ctx| {
            let ran: bool = ctx.globals().get("__test_ran").unwrap();
            assert!(ran);
        });
    }

    #[test]
    fn setup_returns_data() {
        let script = prepare_script(
            r#"
export function setup() {
    return { token: 'abc123', users: [1, 2, 3] };
}

export default function(data) {
    if (data.token !== 'abc123') throw new Error('wrong token');
    globalThis.__data_ok = true;
}
"#,
        );

        let mut vu = QuickJsVu::new(1, &script, &[]).unwrap();

        assert!(vu.has_setup());
        let data = vu.run_setup().unwrap();
        assert!(data.is_some());

        let json = data.unwrap();
        assert!(json.contains("abc123"));

        vu.run_iteration().unwrap();

        vu.ctx.with(|ctx| {
            let ok: bool = ctx.globals().get("__data_ok").unwrap();
            assert!(ok);
        });
    }

    #[test]
    fn setup_data_shared_across_vus() {
        let script = prepare_script(
            r#"
export function setup() {
    return { count: 42 };
}

export default function(data) {
    globalThis.__received_count = data.count;
}
"#,
        );

        // VU 1 runs setup
        let mut vu1 = QuickJsVu::new(1, &script, &[]).unwrap();
        let data = vu1.run_setup().unwrap().unwrap();

        // VU 2 receives setup data without running setup
        let mut vu2 = QuickJsVu::new(2, &script, &[]).unwrap();
        vu2.set_setup_data(&data).unwrap();
        vu2.run_iteration().unwrap();

        vu2.ctx.with(|ctx| {
            let count: i32 = ctx.globals().get("__received_count").unwrap();
            assert_eq!(count, 42);
        });
    }

    #[test]
    fn teardown_receives_setup_data() {
        let script = prepare_script(
            r#"
export function setup() {
    return { msg: 'hello' };
}

export default function(data) {}

export function teardown(data) {
    globalThis.__teardown_msg = data.msg;
}
"#,
        );

        let mut vu = QuickJsVu::new(1, &script, &[]).unwrap();

        assert!(vu.has_setup());
        assert!(vu.has_teardown());

        let _data = vu.run_setup().unwrap().unwrap();
        vu.run_iteration().unwrap();
        vu.run_teardown().unwrap();

        vu.ctx.with(|ctx| {
            let msg: String = ctx.globals().get("__teardown_msg").unwrap();
            assert_eq!(msg, "hello");
        });
    }

    #[test]
    fn no_setup_no_teardown() {
        let script = prepare_script(
            r#"
export default function() {
    globalThis.__ran = true;
}
"#,
        );

        let mut vu = QuickJsVu::new(1, &script, &[]).unwrap();
        assert!(!vu.has_setup());
        assert!(!vu.has_teardown());

        vu.run_iteration().unwrap();

        vu.ctx.with(|ctx| {
            let ran: bool = ctx.globals().get("__ran").unwrap();
            assert!(ran);
        });
    }

    #[test]
    fn exec_named_function() {
        let script = prepare_script(
            r#"
export default function() {
    globalThis.__which = 'default';
}

export function myScenario() {
    globalThis.__which = 'myScenario';
}
"#,
        );

        // Default exec
        let mut vu1 = QuickJsVu::new(1, &script, &[]).unwrap();
        vu1.run_iteration().unwrap();
        vu1.ctx.with(|ctx| {
            let which: String = ctx.globals().get("__which").unwrap();
            assert_eq!(which, "default");
        });

        // Named exec
        let mut vu2 = QuickJsVu::new(2, &script, &[]).unwrap();
        vu2.set_exec_fn("myScenario");
        vu2.run_iteration().unwrap();
        vu2.ctx.with(|ctx| {
            let which: String = ctx.globals().get("__which").unwrap();
            assert_eq!(which, "myScenario");
        });
    }

    #[test]
    fn exec_named_function_without_default() {
        let script = prepare_script(
            r#"
export function myScenario() {
    globalThis.__which = 'myScenario';
}
"#,
        );

        let mut vu = QuickJsVu::new(1, &script, &[]).unwrap();
        vu.set_exec_fn("myScenario");
        vu.run_iteration().unwrap();
        vu.ctx.with(|ctx| {
            let which: String = ctx.globals().get("__which").unwrap();
            assert_eq!(which, "myScenario");
        });
    }

    #[test]
    fn handle_summary_callback() {
        let script = prepare_script(
            r#"
export default function() {}

export function handleSummary(data) {
    return {
        stdout: JSON.stringify(data.metrics) + '\n',
    };
}
"#,
        );

        let mut vu = QuickJsVu::new(1, &script, &[]).unwrap();
        assert!(vu.has_handle_summary());

        let data_json = r#"{"metrics":{"http_reqs":{"type":"counter","contains":"default","values":{"count":100,"rate":10}}},"root_group":{"name":"","path":""},"state":{"is_std_out_tty":false,"test_run_duration_ms":10000}}"#;
        let outputs = vu.run_handle_summary(data_json).unwrap();

        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].0, "stdout");
        assert!(outputs[0].1.contains("http_reqs"));
    }

    #[test]
    fn no_handle_summary() {
        let script = prepare_script(
            r#"
export default function() {}
"#,
        );
        let vu = QuickJsVu::new(1, &script, &[]).unwrap();
        assert!(!vu.has_handle_summary());
    }

    #[test]
    fn fail_aborts_iteration() {
        let script = prepare_script(
            r#"
export default function() {
    fail('something went wrong');
    globalThis.__should_not_reach = true;
}
"#,
        );
        let mut vu = QuickJsVu::new(1, &script, &[]).unwrap();
        let result = vu.run_iteration();
        assert!(result.is_err());
        let err = result.err().unwrap().to_string();
        assert!(err.contains("fail:"), "error was: {err}");
    }

    // run_iteration reads setup data via a direct global lookup (globals.get)
    // rather than `ctx.eval` of a source string, so the QuickJS parser is not
    // re-invoked every iteration. These lock the observable behavior of both
    // branches the old `typeof ... !== 'undefined'` eval used to cover.

    #[test]
    fn setup_data_passed_to_default_fn_each_iteration() {
        // Default fn echoes its `data` argument into a global we can inspect.
        let script = r#"
            globalThis.__k6_default = function(data) {
                globalThis.__seen = data ? data.token : null;
            };
        "#;
        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();
        vu.set_setup_data(r#"{"token":"abc"}"#).unwrap();

        // Stable across repeated iterations (the eval-free path must keep
        // returning the same setup data, not just on the first pass).
        for _ in 0..3 {
            vu.run_iteration().unwrap();
            vu.ctx.with(|ctx| {
                let seen: String = ctx.globals().get("__seen").unwrap();
                assert_eq!(seen, "abc");
            });
        }
    }

    #[test]
    fn missing_setup_data_yields_undefined() {
        // No setup data set: the default fn must receive `undefined`, exactly
        // as the removed `typeof` guard produced (a missing global reads back
        // as undefined, so globals.get must not error the iteration).
        let script = r#"
            globalThis.__k6_default = function(data) {
                globalThis.__was_undefined = (data === undefined);
            };
        "#;
        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();
        vu.run_iteration().unwrap();
        vu.ctx.with(|ctx| {
            let was_undefined: bool = ctx.globals().get("__was_undefined").unwrap();
            assert!(was_undefined);
        });
    }

    #[test]
    fn encoding_available_in_vu() {
        let script = r#"
            globalThis.__k6_default = function() {
                globalThis.__encoded = b64encode('test');
                globalThis.__decoded = b64decode(globalThis.__encoded);
            };
        "#;
        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();
        vu.run_iteration().unwrap();
        vu.ctx.with(|ctx| {
            let encoded: String = ctx.globals().get("__encoded").unwrap();
            assert_eq!(encoded, "dGVzdA==");
            let decoded: String = ctx.globals().get("__decoded").unwrap();
            assert_eq!(decoded, "test");
        });
    }

    #[test]
    fn crypto_available_in_vu() {
        let script = r#"
            globalThis.__k6_default = function() {
                globalThis.__hash = crypto.sha256('hello');
            };
        "#;
        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();
        vu.run_iteration().unwrap();
        vu.ctx.with(|ctx| {
            let hash: String = ctx.globals().get("__hash").unwrap();
            assert_eq!(
                hash,
                "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
            );
        });
    }

    #[test]
    fn execution_available_in_vu() {
        let script = r#"
            globalThis.__k6_default = function() {
                globalThis.__vu_id = execution.vu.idInInstance;
            };
        "#;
        let mut vu = QuickJsVu::new(42, script, &[]).unwrap();
        vu.run_iteration().unwrap();
        vu.ctx.with(|ctx| {
            let id: i32 = ctx.globals().get("__vu_id").unwrap();
            assert_eq!(id, 42);
        });
    }

    #[test]
    fn html_available_in_vu() {
        let script = r#"
            globalThis.__k6_default = function() {
                var doc = parseHTML('<div><span class="test">hello</span></div>');
                globalThis.__text = doc.find('span').text();
            };
        "#;
        let mut vu = QuickJsVu::new(1, script, &[]).unwrap();
        vu.run_iteration().unwrap();
        vu.ctx.with(|ctx| {
            let text: String = ctx.globals().get("__text").unwrap();
            assert_eq!(text, "hello");
        });
    }

    #[test]
    fn prepare_script_with_local_imports() {
        // Create temp files for testing imports
        let dir = std::env::temp_dir().join("k6rs_test_imports");
        let _ = std::fs::create_dir_all(&dir);

        std::fs::write(
            dir.join("helpers.js"),
            "export function greet(name) { return 'hello ' + name; }\n",
        )
        .unwrap();

        let script = r#"
import { greet } from './helpers.js';
import http from 'k6/http';

export default function() {
    globalThis.__greeting = greet('world');
}
"#;

        let output = prepare_script_with_dir(script, Some(&dir));

        // Local import should be inlined
        assert!(
            output.contains("// inlined: ./helpers.js"),
            "output: {output}"
        );
        assert!(output.contains("globalThis.greet = function greet"));

        // k6 import should be removed
        assert!(!output.contains("import http"), "output: {output}");

        // Clean up
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_script_exports_const_let_var() {
        let script = r#"
export const BASE_URL = 'http://localhost:8080';
export let counter = 0;
export var name = 'test';

export default function() {}
"#;

        let output = prepare_script(script);
        assert!(
            output.contains("globalThis.BASE_URL = 'http://localhost:8080'"),
            "output: {output}"
        );
        assert!(
            output.contains("globalThis.counter = 0"),
            "output: {output}"
        );
        assert!(
            output.contains("globalThis.name = 'test'"),
            "output: {output}"
        );
    }

    #[test]
    fn random_seed_produces_deterministic_output() {
        let script = r#"
            randomSeed(42);
            globalThis.__k6_default = function() {
                globalThis.__r1 = Math.random();
                globalThis.__r2 = Math.random();
            };
        "#;

        let mut vu1 = QuickJsVu::new(1, script, &[]).unwrap();
        vu1.run_iteration().unwrap();

        let (r1a, r2a) = vu1.ctx.with(|ctx| {
            let r1: f64 = ctx.globals().get("__r1").unwrap();
            let r2: f64 = ctx.globals().get("__r2").unwrap();
            (r1, r2)
        });

        // Same seed should produce same sequence
        let mut vu2 = QuickJsVu::new(2, script, &[]).unwrap();
        vu2.run_iteration().unwrap();

        let (r1b, r2b) = vu2.ctx.with(|ctx| {
            let r1: f64 = ctx.globals().get("__r1").unwrap();
            let r2: f64 = ctx.globals().get("__r2").unwrap();
            (r1, r2)
        });

        assert_eq!(r1a, r1b);
        assert_eq!(r2a, r2b);
        // Should be different values
        assert_ne!(r1a, r2a);
    }

    #[test]
    fn parses_import_declarations_and_what_follows_them() {
        for (source, path, rest) in [
            ("import { foo } from './utils.js'", "./utils.js", ""),
            ("import http from \"k6/http\"\nx", "k6/http", "\nx"),
            ("  import { a } from 'k6'; b();", "k6", " b();"),
            ("import{a}from\"k6\";b()", "k6", "b()"),
            ("import './setup.js';", "./setup.js", ""),
            ("import {} from 'k6';", "k6", ""),
            ("import from from 'k6';", "k6", ""),
            ("import { as, default as b, } from 'k6';", "k6", ""),
            ("import * as k6 from 'k6'; b()", "k6", " b()"),
            ("import d, { 'a-b' as c } from 'k6'; b()", "k6", " b()"),
            (
                "import {\r\n  a, // it's\r\n  b\r\n} from 'k6';\r\nc",
                "k6",
                "\r\nc",
            ),
            ("import a /* ' */ from 'k6' // note", "k6", " // note"),
        ] {
            let import = parse_import(source).unwrap_or_else(|| panic!("{source}"));
            assert_eq!((import.path, &source[import.len..]), (path, rest));
        }
        for source in [
            "import('k6')",
            "import.meta.url",
            "imports from 'k6';",
            "import a 'k6';",
            "import a from 'k6' b()",
            "import a from 'k6",
            "important('k6');",
            "import{sleep check}from'k6';",
            "import { sleep, sleep } from 'k6';",
            "import a, { b as a } from 'k6';",
            "import a, * as a from 'k6';",
            "import {,} from 'k6';",
            "import { default } from 'k6';",
            "import { 'a-b' } from 'k6';",
            "import { a as 1b } from 'k6';",
            "import { a from 'k6';",
            "import a b from 'k6';",
            "import a, from 'k6';",
            "import * from 'k6';",
            "import from 'k6';",
        ] {
            assert_eq!(parse_import(source), None, "{source}");
        }
    }

    #[test]
    fn keeps_line_numbers_when_removing_builtin_imports() {
        let output = prepare_script("import {\n  sleep\n} from 'k6'; a();\nb();\n");
        assert_eq!(output, "\n\n a();\nb();\n");
    }

    #[test]
    fn reads_exported_options_after_init() {
        for (script, expected) in [
            ("export const options = { vus: 1 };", r#"{"vus":1}"#),
            ("export var  options = { vus: 1 }, x = 2;", r#"{"vus":1}"#),
            ("export let options; options = { vus: 1 };", r#"{"vus":1}"#),
            (
                "export let options = { vus: 1 };\noptions = { vus: 2 };",
                r#"{"vus":2}"#,
            ),
            (
                "export const options = { vus: 1 };\noptions.vus = 2;",
                r#"{"vus":2}"#,
            ),
            (
                "export const /* load */ options = { vus: 1 };",
                r#"{"vus":1}"#,
            ),
            (
                "export var options = options || { vus: 1 };",
                r#"{"vus":1}"#,
            ),
            ("const options = { vus: 1 };", "{}"),
            ("/*\nexport const options = { vus: 1 };\n*/", "{}"),
            ("export const optionsFile = 'a';", "{}"),
        ] {
            let vu = QuickJsVu::new(0, &prepare_script(script), &[]).unwrap();
            assert_eq!(vu.options().unwrap().to_string(), expected, "{script}");
        }
        for script in [
            "export const // load\noptions = { vus: 1 };",
            "export const \\u006fptions = { vus: 1 };",
            "export const opt\\u0069ons = { vus: 1 };",
            "export const { options } = { options: { vus: 1 } };",
        ] {
            let vu = QuickJsVu::new(0, &prepare_script(script), &[]);
            let error = vu.err().expect(script).to_string();
            assert!(error.contains("script syntax error"), "{script}: {error}");
        }
        for script in [
            "export const options = 5;",
            "export const options = () => 1;",
        ] {
            let vu = QuickJsVu::new(0, &prepare_script(script), &[]).unwrap();
            assert!(vu.options().is_err(), "{script}");
        }
    }

    #[test]
    fn extract_import_names_basic() {
        let names = extract_import_names("import { foo, bar } from 'k6/x/mod'").unwrap();
        assert_eq!(names, vec!["foo", "bar"]);
    }

    #[test]
    fn extract_import_names_single() {
        let names = extract_import_names("import { greet } from 'k6/x/mymod'").unwrap();
        assert_eq!(names, vec!["greet"]);
    }

    #[test]
    fn extract_import_names_none() {
        assert!(extract_import_names("import http from 'k6/http'").is_none());
    }

    #[test]
    fn extension_import_inlines_file() {
        let dir = std::env::temp_dir().join("k6rs_test_ext");
        let ext_dir = dir.join("extensions");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(
            ext_dir.join("mymod.js"),
            "export function greet(name) { return 'hello ' + name; }\n",
        )
        .unwrap();

        let script = r#"
import { greet } from 'k6/x/mymod';
export default function() { console.log(greet('world')); }
"#;
        let prepared = prepare_script_with_dir(script, Some(&dir));
        assert!(prepared.contains("// extension: k6/x/mymod"));
        assert!(prepared.contains("globalThis.greet = function greet"));
        assert!(!prepared.contains("import { greet }"));

        // Cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extension_import_index_js() {
        let dir = std::env::temp_dir().join("k6rs_test_ext_idx");
        let ext_dir = dir.join("extensions").join("complex");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(
            ext_dir.join("index.js"),
            "export const VERSION = '1.0';\nexport function run() { return true; }\n",
        )
        .unwrap();

        let script = r#"
import { VERSION, run } from 'k6/x/complex';
export default function() {}
"#;
        let prepared = prepare_script_with_dir(script, Some(&dir));
        assert!(prepared.contains("// extension: k6/x/complex"));
        assert!(prepared.contains("globalThis.VERSION"));
        assert!(prepared.contains("globalThis.run = function run"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extension_import_missing_file() {
        let dir = std::env::temp_dir().join("k6rs_test_ext_missing");
        std::fs::create_dir_all(&dir).unwrap();

        let script = "import { foo } from 'k6/x/nonexistent';\nexport default function() {}\n";
        let prepared = prepare_script_with_dir(script, Some(&dir));
        assert!(prepared.contains("// ERROR: extension k6/x/nonexistent not found"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extension_dedup_multiple_imports() {
        let dir = std::env::temp_dir().join("k6rs_test_ext_dedup");
        let ext_dir = dir.join("extensions");
        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(
            ext_dir.join("utils.js"),
            "export function helper() { return 42; }\n",
        )
        .unwrap();

        let script = r#"
import { helper } from 'k6/x/utils';
import { helper } from 'k6/x/utils';
export default function() {}
"#;
        let prepared = prepare_script_with_dir(script, Some(&dir));
        // Should only inline once
        let count = prepared.matches("// extension: k6/x/utils").count();
        assert_eq!(count, 1);
        assert!(prepared.contains("// already inlined: k6/x/utils"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
