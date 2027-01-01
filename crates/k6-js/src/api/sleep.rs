use std::time::Duration;

use anyhow::Result;
use rquickjs::{Ctx, Function};

use crate::host_block::HostBlock;
use crate::vu_sched::{HostOp, YielderPtr};

/// Register the k6 `sleep(seconds)` function.
///
/// This blocks the current thread (spawn_blocking) but yields the
/// tokio runtime so other tasks can proceed.
pub fn register(ctx: &Ctx<'_>, block: impl Into<HostBlock>) -> Result<()> {
    let globals = ctx.globals();
    let block = block.into();

    globals.set(
        "sleep",
        Function::new(ctx.clone(), move |ctx: Ctx<'_>, seconds: f64| {
            let dur = Duration::from_secs_f64(seconds.max(0.0));
            // The timer must be created inside the runtime.
            block.run(&ctx, async { tokio::time::sleep(dur).await })
        })?,
    )?;

    Ok(())
}

/// Register a **yielding** `sleep(seconds)` for the coroutine VU: it YIELDS the
/// coroutine (`AwaitOne(Sleep)`) so other VUs on the loop run during the sleep,
/// instead of `block_on` (which panics on a loop thread). The scheduler owns the
/// `tokio::time` timer. This is the `block_on`→yield conversion for `sleep`.
pub(crate) fn register_yielding(ctx: &Ctx<'_>, yp: YielderPtr) -> Result<()> {
    ctx.globals().set(
        "sleep",
        Function::new(ctx.clone(), move |seconds: f64| {
            let dur = Duration::from_secs_f64(seconds.max(0.0));
            let _ = yp.await_one(HostOp::Sleep(dur));
        })?,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime;

    // Tests run in spawn_blocking to simulate real VU execution context
    // (block_on requires not being on an async thread).

    #[tokio::test]
    async fn sleep_basic() {
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let rt = runtime::create_runtime().unwrap();
            let ctx = runtime::create_context(&rt).unwrap();

            ctx.with(|ctx| {
                register(&ctx, handle).unwrap();

                let start = std::time::Instant::now();
                ctx.eval::<(), _>("sleep(0.05)").unwrap();
                let elapsed = start.elapsed();

                assert!(
                    elapsed >= Duration::from_millis(40),
                    "sleep was too short: {elapsed:?}"
                );
                assert!(
                    elapsed < Duration::from_millis(200),
                    "sleep was too long: {elapsed:?}"
                );
            });
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sleep_zero() {
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || {
            let rt = runtime::create_runtime().unwrap();
            let ctx = runtime::create_context(&rt).unwrap();

            ctx.with(|ctx| {
                register(&ctx, handle).unwrap();
                ctx.eval::<(), _>("sleep(0)").unwrap();
            });
        })
        .await
        .unwrap();
    }
}
