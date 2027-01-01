//! Blocks network access while a script's init code runs, in every context that runs
//! it. Init code runs once per VU, so a request there would be load that no option
//! controls. k6 refuses it too.
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use rquickjs::{Context, Ctx, Function, Object, Value};

/// The native functions that start network activity, and what using one is called in
/// errors. The JS APIs look them up on each call. All other WebSocket and gRPC
/// functions need a connection from one of these.
const NATIVES: [(&str, &str); 5] = [
    ("__http_request", "makes an HTTP request"),
    ("__http_batch", "makes an HTTP request"),
    ("__register_async_http", "makes an HTTP request"),
    ("__ws_open", "opens a WebSocket"),
    ("__grpc_connect", "opens a gRPC connection"),
];

/// Holds the blocked functions until [`InitNetworkBlock::lift`].
const STASH: &str = "__init_blocked_natives";

pub(crate) struct InitNetworkBlock {
    /// What the script first tried to do.
    attempt: Arc<OnceLock<&'static str>>,
}

impl InitNetworkBlock {
    /// Call after the k6 API is registered and before the script runs.
    pub(crate) fn install(ctx: &Ctx<'_>) -> Result<Self> {
        let attempt = Arc::new(OnceLock::new());
        let globals = ctx.globals();
        let stash = Object::new(ctx.clone())?;
        for (name, what) in NATIVES {
            if !globals.contains_key(name)? {
                continue;
            }
            stash.set(name, globals.get::<_, Value>(name)?)?;
            let attempt = Arc::clone(&attempt);
            let refuse = move || -> rquickjs::Result<()> {
                let _ = attempt.set(what);
                Err(rquickjs::Error::new_from_js_message(
                    "call",
                    "network",
                    "network access is not supported in the init context",
                ))
            };
            globals.set(name, Function::new(ctx.clone(), refuse)?)?;
        }
        globals.set(STASH, stash)?;
        Ok(Self { attempt })
    }

    /// Finish a step of init: run the jobs it queued, which are still init code, then
    /// return its result, or an error if the network was used.
    pub(crate) fn settle<T>(&self, context: &Context, result: Result<T>) -> Result<T> {
        if result.is_ok() {
            // Each error is one job that threw. The jobs after it must run now too, as
            // the network may be allowed later.
            context.with(|ctx| while ctx.drain_jobs().is_err() {});
        }
        // First, as a refusal is often why the script failed.
        if let Some(what) = self.attempt.get() {
            anyhow::bail!(
                "the script {what} in the init context, which is not supported; \
                 move it to setup() or the default function"
            );
        }
        result
    }

    /// Allow network access from here on.
    pub(crate) fn lift(self, ctx: &Ctx<'_>) -> Result<()> {
        let globals = ctx.globals();
        let stash: Object = globals.get(STASH)?;
        for (name, _) in NATIVES {
            if stash.contains_key(name)? {
                globals.set(name, stash.get::<_, Value>(name)?)?;
            }
        }
        globals.remove(STASH)?;
        Ok(())
    }
}
