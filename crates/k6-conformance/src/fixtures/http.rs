//! HTTP fixture: deterministic local server scripts hit via `K6_TEST_URL`.
//!
//! Spike scope: `/get` (returns 200 + JSON), `/status/:code`, `/delay/:ms`.
//! Fresh state per binary invocation — the runner calls `start()` once per
//! script-side, never sharing an instance between the two runners.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::get;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// What the server saw. It is counted here, not by the engine under test, so it
/// shows requests that an engine claims but never sent, and the reverse.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct ServerTotals {
    /// Requests that arrived, by method and path (`GET /get`).
    pub arrivals: BTreeMap<String, u64>,
    /// Responses, by method and status (`GET 200`).
    pub responses: BTreeMap<String, u64>,
}

type SharedTotals = Arc<Mutex<ServerTotals>>;

async fn record(State(totals): State<SharedTotals>, request: Request, next: Next) -> Response {
    let method = request.method().to_string();
    let arrival = format!("{method} {}", request.uri().path());
    *totals.lock().unwrap().arrivals.entry(arrival).or_default() += 1;
    let response = next.run(request).await;
    let key = format!("{method} {}", response.status().as_u16());
    *totals.lock().unwrap().responses.entry(key).or_default() += 1;
    response
}

pub struct HttpFixture {
    pub base_url: String,
    totals: SharedTotals,
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

impl HttpFixture {
    pub async fn start() -> Result<Self> {
        let totals = SharedTotals::default();
        let app = Router::new()
            .route("/get", get(get_handler))
            .route("/status/{code}", get(status_handler))
            .route("/delay/{ms}", get(delay_handler))
            .layer(axum::middleware::from_fn_with_state(totals.clone(), record));

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let cancel = CancellationToken::new();
        let cancel_child = cancel.clone();
        let handle = tokio::spawn(async move {
            let shutdown = async move { cancel_child.cancelled().await };
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(shutdown)
                .await;
        });

        // Tiny settle so the listener is accept()-ready before scripts hit it.
        tokio::time::sleep(Duration::from_millis(20)).await;

        Ok(Self {
            base_url,
            totals,
            cancel,
            handle,
        })
    }

    /// Stop the server and return what it saw.
    pub async fn stop(self) -> ServerTotals {
        self.cancel.cancel();
        let _ = self.handle.await;
        std::mem::take(&mut *self.totals.lock().unwrap())
    }
}

async fn get_handler() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({ "status": "ok" }))
}

async fn status_handler(Path(code): Path<u16>) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_REQUEST)
}

async fn delay_handler(Path(ms): Path<u64>) -> &'static str {
    tokio::time::sleep(Duration::from_millis(ms)).await;
    "ok"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fixture_serves_get_with_json_body() {
        let f = HttpFixture::start().await.unwrap();
        let resp = reqwest::get(format!("{}/get", f.base_url))
            .await
            .expect("GET /get");
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers()["content-type"], "application/json");
        assert_eq!(resp.bytes().await.unwrap().as_ref(), br#"{"status":"ok"}"#);
        f.stop().await;
    }

    #[tokio::test]
    async fn fixture_returns_requested_status() {
        let f = HttpFixture::start().await.unwrap();
        for code in [200u16, 204, 404, 500] {
            let resp = reqwest::get(format!("{}/status/{code}", f.base_url))
                .await
                .expect("GET /status");
            assert_eq!(resp.status().as_u16(), code);
        }
        reqwest::Client::new()
            .post(format!("{}/unknown", f.base_url))
            .send()
            .await
            .unwrap();
        let totals = f.stop().await;
        assert_eq!(totals.arrivals["GET /status/204"], 1);
        assert_eq!(totals.arrivals["POST /unknown"], 1);
        assert_eq!(totals.responses["GET 500"], 1);
        assert_eq!(totals.responses["POST 404"], 1);
    }

    #[tokio::test]
    async fn fixture_delay_returns_after_sleep() {
        let f = HttpFixture::start().await.unwrap();
        let start = std::time::Instant::now();
        let resp = reqwest::get(format!("{}/delay/50", f.base_url))
            .await
            .expect("GET /delay");
        assert_eq!(resp.status(), 200);
        assert!(start.elapsed() >= Duration::from_millis(45));
        f.stop().await;
    }

    #[tokio::test]
    async fn each_start_yields_independent_instance() {
        let a = HttpFixture::start().await.unwrap();
        let b = HttpFixture::start().await.unwrap();
        assert_ne!(a.base_url, b.base_url, "ports must differ");
        // Both serve concurrently.
        let ra = reqwest::get(format!("{}/get", a.base_url)).await.unwrap();
        let rb = reqwest::get(format!("{}/get", b.base_url)).await.unwrap();
        assert_eq!(ra.status(), 200);
        assert_eq!(rb.status(), 200);
        a.stop().await;
        b.stop().await;
    }
}
