//! Supervises a script's init code, in every context that runs it: blocks network
//! access, and finds errors that nothing in the script handled.
//!
//! Init code runs once per VU, so a request there would be load that no option
//! controls. k6 refuses it too.
use std::cell::RefCell;
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use rquickjs::{Context, Ctx, Function, JsLifetime, Object, Value};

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
}

/// The promises that were rejected and have no handler so far, with their reasons.
/// The reasons are kept as they are: even reading a message can run code of the
/// script, and the rejection may still be handled.
///
/// Stored as userdata of the runtime, which drops it before the runtime itself.
#[derive(Default)]
struct Unhandled<'js>(RefCell<Vec<(Value<'js>, Value<'js>)>>);

// SAFETY: `Changed` is the same type with only the `'js` lifetime replaced.
unsafe impl<'js> JsLifetime<'js> for Unhandled<'js> {
    type Changed<'to> = Unhandled<'to>;
}

impl<'js> Unhandled<'js> {
    fn track(ctx: &Ctx<'js>, promise: Value<'js>, reason: Value<'js>, is_handled: bool) {
        let Some(unhandled) = ctx.userdata::<Self>() else {
            return;
        };
        if !is_handled {
            unhandled.0.borrow_mut().push((promise, reason));
            return;
        }
        let mut rejections = unhandled.0.borrow_mut();
        let index = rejections.iter().position(|(p, _)| *p == promise);
        let handled = index.map(|i| rejections.remove(i));
        // Release the list before the values, in case freeing them has effects.
        drop(rejections);
        drop(handled);
    }

    fn take(ctx: &Ctx<'js>) -> Vec<(Value<'js>, Value<'js>)> {
        ctx.userdata::<Self>()
            .map(|unhandled| unhandled.0.take())
            .unwrap_or_default()
    }
}

impl InitGuard {
    /// Call after the k6 API is registered and before the script runs.
    pub(crate) fn install(context: &Context) -> Result<Self> {
        let guard = Self {
            attempt: Default::default(),
        };
        context.with(|ctx| {
            guard.block_network(&ctx)?;
            ctx.store_userdata(Unhandled::default())
                .map_err(|error| anyhow::anyhow!("tracking promise rejections: {error}"))?;
            anyhow::Ok(())
        })?;
        context
            .runtime()
            .set_host_promise_rejection_tracker(Some(Box::new(
                |ctx, promise, reason, is_handled| {
                    Unhandled::track(&ctx, promise, reason, is_handled);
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
        if result.is_err() {
            // First, as a refusal is often why the script failed.
            self.check_network()?;
            return result;
        }
        context.with(|ctx| {
            // Each error is one job that threw. The jobs after it must run now too, as
            // the network may be allowed later.
            let mut uncaught = None;
            while let Err(error) = ctx.drain_jobs() {
                let thrown = error.into_value(&ctx);
                uncaught.get_or_insert(thrown);
            }
            self.check_network()?;
            // Init has failed from here on, so describing values may run code.
            if let Some(thrown) = uncaught {
                anyhow::bail!("uncaught error in init code: {}", describe(&thrown?));
            }
            if let Some((_, reason)) = Unhandled::take(&ctx).into_iter().next() {
                anyhow::bail!(
                    "unhandled promise rejection in init code: {}",
                    describe(&reason)
                );
            }
            Ok(())
        })?;
        result
    }

    fn check_network(&self) -> Result<()> {
        if let Some(what) = self.attempt.get() {
            anyhow::bail!(
                "the script {what} in the init context, which is not supported; \
                 move it to setup() or the default function"
            );
        }
        Ok(())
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

/// A thrown value for an error message. This can run code of the script, such as a
/// getter for the message.
fn describe(value: &Value<'_>) -> String {
    if let Some(exception) = value.as_exception() {
        return exception.to_string().trim_end().to_owned();
    }
    match value.as_string().and_then(|s| s.to_string().ok()) {
        Some(text) => text,
        None => format!("{value:?}"),
    }
}
