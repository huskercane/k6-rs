//! REST lifecycle calls use isolated QuickJS contexts on blocking workers.
//! No context crosses threads, and calls are serialized by the control surface.
use crate::{
    coroutine_vu::VuSpec,
    vu::{QuickJsVu, prepare_script_with_dir},
};
use k6_core::{
    backpressure::Backpressure,
    control::{HookFuture, Lifecycle},
    metrics::BuiltinMetrics,
    traits::HttpClient,
};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub struct JsLifecycle<C> {
    pub setup_timeout: Duration,
    pub teardown_timeout: Duration,
    pub spec: VuSpec,
    pub client: Arc<C>,
    pub metrics: BuiltinMetrics,
}
impl<C: HttpClient + 'static> Lifecycle for JsLifecycle<C> {
    fn invoke(&self, setup: bool, data: Option<String>, cancel: CancellationToken) -> HookFuture {
        let spec = self.spec.clone();
        let client = self.client.clone();
        let metrics = self.metrics.clone();
        let handle = tokio::runtime::Handle::current();
        let timeout = if setup {
            self.setup_timeout
        } else {
            self.teardown_timeout
        };
        Box::pin(async move {
            let interrupted = cancel.clone();
            let _cancel_on_drop = cancel.clone().drop_guard();
            let client = Arc::new(CancelClient {
                client,
                cancel: cancel.clone(),
            });
            let mut task = tokio::task::spawn_blocking(move || {
                let script = prepare_script_with_dir(&spec.script, spec.script_dir.as_deref());
                let mut vu = QuickJsVu::new_full_with_control(
                    0,
                    &script,
                    &spec.env,
                    handle,
                    client,
                    Backpressure::new(1),
                    Some(metrics),
                    spec.script_dir,
                    spec.console,
                    spec.batch_limits,
                    Some(cancel),
                )?;
                if setup {
                    vu.run_setup()
                } else {
                    if let Some(data) = data {
                        vu.set_setup_data(&data)?;
                    }
                    vu.run_teardown()?;
                    Ok(None)
                }
            });
            tokio::select! {
                result = &mut task => result?,
                _ = tokio::time::sleep(timeout) => {
                    interrupted.cancel();
                    let _ = task.await;
                    anyhow::bail!("{}() execution timed out after {:?}",if setup {"setup"} else {"teardown"},timeout)
                }
            }
        })
    }
}

/// The hook was cancelled before this request was sent. It is not a request the
/// run made, so it must not be recorded in the HTTP metrics.
#[derive(Debug)]
pub(crate) struct NotSent;
impl std::fmt::Display for NotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("execution interrupted before the request was sent")
    }
}
impl std::error::Error for NotSent {}

/// Interrupts requests in flight on cancellation, and refuses to start new ones:
/// `http.batch` still runs through its queue before the hook can stop.
struct CancelClient<C> {
    client: Arc<C>,
    cancel: CancellationToken,
}
impl<C: HttpClient> HttpClient for CancelClient<C> {
    async fn send(
        &self,
        req: k6_core::traits::HttpRequest,
    ) -> anyhow::Result<k6_core::traits::HttpResponse> {
        if self.cancel.is_cancelled() {
            return Err(NotSent.into());
        }
        tokio::select! {
            result = self.client.send(req) => result,
            _ = self.cancel.cancelled() => anyhow::bail!("execution interrupted"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vu_sched::BatchLimits;
    use k6_core::traits::{HttpRequest, HttpResponse};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Counts requests and never answers.
    #[derive(Default)]
    struct Hanging(AtomicUsize);
    impl HttpClient for Hanging {
        async fn send(&self, _: HttpRequest) -> anyhow::Result<HttpResponse> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn timed_out_batch_counts_only_the_requests_it_sent() {
        // With batchPerHost: 1, requests also wait for their host inside a slot.
        for (total, per_host, sent) in [(1, 0, 1), (5, 0, 5), (20, 1, 1)] {
            let client = Arc::new(Hanging::default());
            let metrics = BuiltinMetrics::new();
            let lifecycle = JsLifecycle {
                setup_timeout: Duration::from_millis(150),
                teardown_timeout: Duration::from_secs(60),
                spec: VuSpec {
                    script: "import http from 'k6/http';
                        export function setup() { http.batch(Array(1000).fill('http://a.test/')); }
                        export default function() {}"
                        .into(),
                    batch_limits: BatchLimits { total, per_host },
                    ..Default::default()
                },
                client: client.clone(),
                metrics: metrics.clone(),
            };
            let result = lifecycle.invoke(true, None, CancellationToken::new()).await;
            let error = result.unwrap_err().to_string();
            assert!(error.contains("timed out"), "{error}");
            assert_eq!(client.0.load(Ordering::SeqCst), sent);
            let snapshot = metrics.registry.snapshot(1.0);
            let counted = snapshot.counters.iter().find(|c| c.0 == "http_reqs");
            assert_eq!(counted.map(|c| c.1), Some(sent as u64));
        }
    }
}
