//! Blocking host calls for contexts that own their thread: the lifecycle hooks.
//! Coroutine VUs yield to their scheduler instead (see `vu_sched`).
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rquickjs::{Ctx, Exception};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

/// Stops a script when its token is cancelled, and knows whether it did.
///
/// The token alone cannot tell a hook that was stopped from one that finished just
/// before. Nor can the hook's result: if the script was stopped in a promise job,
/// the hook function itself has already returned.
#[derive(Clone, Default)]
pub(crate) struct Interrupt {
    token: CancellationToken,
    stopped_script: Arc<AtomicBool>,
}

impl Interrupt {
    pub(crate) fn new(token: CancellationToken) -> Self {
        Self {
            token,
            stopped_script: Arc::default(),
        }
    }

    pub(crate) fn is_requested(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Whether the script must stop now. If so, the caller must stop it.
    pub(crate) fn stop_script(&self) -> bool {
        let stop = self.is_requested();
        if stop {
            self.stopped_script.store(true, Ordering::Relaxed);
        }
        stop
    }

    pub(crate) fn stopped_script(&self) -> bool {
        self.stopped_script.load(Ordering::Relaxed)
    }
}

/// Blocks the calling thread on host operations, until they finish or the hook
/// is interrupted. Every blocking API of a hook must wait through this: a wait that
/// ignores the token would outlast the hook's timeout and Ctrl+C.
///
/// Must not be used on a thread that is driving the runtime.
#[derive(Clone)]
pub struct HostBlock {
    handle: Handle,
    interrupt: Interrupt,
}

impl HostBlock {
    pub(crate) fn new(handle: Handle, interrupt: Interrupt) -> Self {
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
                _ = self.interrupt.token.cancelled() => None,
                output = operation => Some(output),
            }
        });
        let Some(output) = output else {
            self.interrupt.stop_script();
            return Err(interrupted(ctx));
        };
        Ok(output)
    }

    /// Wait for `operation` to finish by itself. It must observe the interruption,
    /// as requests do, which account for what they sent before they stop.
    /// Follow with [`Self::check`].
    pub(crate) fn run_to_end<T>(&self, operation: impl Future<Output = T>) -> T {
        self.handle.block_on(operation)
    }

    /// Do not return to the script after an interruption.
    pub(crate) fn check(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        if self.interrupt.stop_script() {
            return Err(interrupted(ctx));
        }
        Ok(())
    }
}

/// Never interrupted.
impl From<Handle> for HostBlock {
    fn from(handle: Handle) -> Self {
        Self::new(handle, Interrupt::default())
    }
}

/// QuickJS does not let scripts catch an InternalError, so neither `catch` nor
/// `finally` can keep an interrupted hook running.
fn interrupted(ctx: &Ctx<'_>) -> rquickjs::Error {
    Exception::throw_internal(ctx, "execution interrupted")
}
