//! Supervises a script's init code, in every context that runs it: blocks network
//! access, and finds errors that nothing in the script handled.
//!
//! Init code runs once per VU, so a request there would be load that no option
//! controls. k6 refuses it too.
use std::sync::{Arc, Mutex, OnceLock};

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

/// Holds the blocked functions until [`InitGuard::lift`].
const STASH: &str = "__init_blocked_natives";

pub(crate) struct InitGuard {
    /// What the script first tried to do.
    attempt: Arc<OnceLock<&'static str>>,
    /// Rejected promises without a handler so far, by address, with their reasons.
    unhandled: Arc<Mutex<Vec<(usize, String)>>>,
}

impl InitGuard {
    /// Call after the k6 API is registered and before the script runs.
    pub(crate) fn install(context: &Context) -> Result<Self> {
        let guard = Self {
            attempt: Default::default(),
            unhandled: Default::default(),
        };
        context.with(|ctx| guard.block_network(&ctx))?;

        let unhandled = Arc::clone(&guard.unhandled);
        context
            .runtime()
            .set_host_promise_rejection_tracker(Some(Box::new(
                move |_, promise, reason, is_handled| {
                    let mut unhandled = unhandled.lock().unwrap();
                    let address = object_address(&promise);
                    if !is_handled {
                        unhandled.push((address, describe(&reason)));
                    } else if let Some(i) = unhandled.iter().rposition(|(a, _)| *a == address) {
                        // The latest, as a collected promise's address can be reused.
                        unhandled.remove(i);
                    }
                },
            )));
        Ok(guard)
    }

    fn block_network(&self, ctx: &Ctx<'_>) -> Result<()> {
        let globals = ctx.globals();
        let stash = Object::new(ctx.clone())?;
        for (name, what) in NATIVES {
            if !globals.contains_key(name)? {
                continue;
            }
            stash.set(name, globals.get::<_, Value>(name)?)?;
            let attempt = Arc::clone(&self.attempt);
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
        Ok(())
    }

    /// Finish a step of init: run the jobs it queued, which are still init code, then
    /// return its result, or an error if the network was used or a job failed.
    pub(crate) fn settle<T>(&self, context: &Context, result: Result<T>) -> Result<T> {
        let mut uncaught = None;
        if result.is_ok() {
            // Each error is one job that threw. The jobs after it must run now too, as
            // the network may be allowed later.
            context.with(|ctx| {
                while let Err(error) = ctx.drain_jobs() {
                    let thrown = error.into_value(&ctx);
                    uncaught.get_or_insert_with(|| match thrown {
                        Ok(value) => describe(&value),
                        Err(error) => error.to_string(),
                    });
                }
            });
        }
        // First, as a refusal is often why the script failed.
        if let Some(what) = self.attempt.get() {
            anyhow::bail!(
                "the script {what} in the init context, which is not supported; \
                 move it to setup() or the default function"
            );
        }
        let result = result?;
        if let Some(error) = uncaught {
            anyhow::bail!("uncaught error in init code: {error}");
        }
        if let Some((_, reason)) = self.unhandled.lock().unwrap().first() {
            anyhow::bail!("unhandled promise rejection in init code: {reason}");
        }
        Ok(result)
    }

    /// End init: allow network access, and stop tracking rejections.
    pub(crate) fn lift(self, context: &Context) -> Result<()> {
        context.runtime().set_host_promise_rejection_tracker(None);
        context.with(|ctx| Self::restore_network(&ctx))
    }

    fn restore_network(ctx: &Ctx<'_>) -> Result<()> {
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

fn object_address(value: &Value<'_>) -> usize {
    // Only compared, never dereferenced.
    unsafe { rquickjs::qjs::JS_VALUE_GET_PTR(value.as_raw()) as usize }
}

/// A thrown value for an error message, without running any code of the script.
fn describe(value: &Value<'_>) -> String {
    if let Some(exception) = value.as_exception() {
        return exception.to_string().trim_end().to_owned();
    }
    match value.as_string().and_then(|s| s.to_string().ok()) {
        Some(text) => text,
        None => format!("{value:?}"),
    }
}
