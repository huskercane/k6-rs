//! Blocking host calls for contexts that own their thread: the lifecycle hooks.
//! Coroutine VUs yield to their scheduler instead (see `vu_sched`).
use std::future::Future;

use rquickjs::{Ctx, Exception};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

/// Blocks the calling thread on host operations, until they finish or `interrupt`
/// is cancelled. Every blocking API of a hook must wait through this: a wait that
/// ignores the token would outlast the hook's timeout and Ctrl+C.
///
/// Must not be used on a thread that is driving the runtime.
#[derive(Clone)]
pub struct HostBlock {
    handle: Handle,
    interrupt: CancellationToken,
}

impl HostBlock {
    pub fn new(handle: Handle, interrupt: CancellationToken) -> Self {
        Self { handle, interrupt }
    }

    /// Wait for `operation`, dropping it on interruption.
    pub(crate) fn run<T>(
        &self,
        ctx: &Ctx<'_>,
        operation: impl Future<Output = T>,
    ) -> rquickjs::Result<T> {
        let output = self.handle.block_on(async {
            tokio::select! {
                biased;
                _ = self.interrupt.cancelled() => None,
                output = operation => Some(output),
            }
        });
        output.ok_or_else(|| interrupted(ctx))
    }

    /// Wait for `operation` to finish by itself. It must observe the interruption,
    /// as requests do, which account for what they sent before they stop.
    /// Follow with [`Self::check`].
    pub(crate) fn run_to_end<T>(&self, operation: impl Future<Output = T>) -> T {
        self.handle.block_on(operation)
    }

    /// Do not return to the script after an interruption.
    pub(crate) fn check(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        if self.interrupt.is_cancelled() {
            return Err(interrupted(ctx));
        }
        Ok(())
    }
}

/// Never interrupted.
impl From<Handle> for HostBlock {
    fn from(handle: Handle) -> Self {
        Self::new(handle, CancellationToken::new())
    }
}

/// QuickJS does not let scripts catch an InternalError, so neither `catch` nor
/// `finally` can keep an interrupted hook running.
fn interrupted(ctx: &Ctx<'_>) -> rquickjs::Error {
    Exception::throw_internal(ctx, "execution interrupted")
}
