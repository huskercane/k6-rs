use std::time::{Duration, SystemTime};

use anyhow::Result;

/// Summary returned when an executor finishes.
///
/// The four iteration lanes are conserved against the arrival integral for the
/// arrival-rate executors: `completed + dropped + errored + interrupted` equals
/// the number of scheduled arrivals. They are load-test-distinct signals:
/// - `completed` — ran to a clean finish.
/// - `dropped` — never dispatched (no idle VU at the arrival instant): a *capacity*
///   signal, the whole point of the arrival-rate model.
/// - `errored` — dispatched and ran, but the iteration threw: an *app-health*
///   signal under load. Distinct from `dropped` (kept up but failing) and from
///   `completed` (does not count toward it, matching the sync path).
/// - `interrupted` — force-unwound at a hard shutdown deadline before finishing:
///   a *shutdown artifact*, deliberately NOT `errored` so a graceful stop can't
///   trip an error threshold in the run's final moments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunSummary {
    pub iterations_completed: u64,
    pub iterations_dropped: u64,
    pub iterations_errored: u64,
    pub iterations_interrupted: u64,
    pub duration: Duration,
    /// VUs that FAILED to initialize (coroutine-stack OOM at scale) or panicked
    /// mid-run and were isolated — a *degraded* run. Non-zero means the run
    /// executed with FEWER effective VUs than requested and its iteration counts
    /// are undercounted; a soak that sheds VUs under memory pressure surfaces here
    /// instead of looking clean.
    pub vus_degraded: u64,
}

/// Abstraction over HTTP clients for testability.
pub trait HttpClient: Send + Sync {
    /// Create a VU-local client for transports whose connections belong to
    /// the VU's runtime. Returning None keeps the shared client.
    fn for_vu(&self) -> Option<Self>
    where
        Self: Sized,
    {
        None
    }

    /// Called after all operations from this iteration have drained.
    fn on_iteration_end(&self) {}

    fn send(&self, req: HttpRequest) -> impl Future<Output = Result<HttpResponse>> + Send;
}

/// An HTTP request to be sent.
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub timeout: Option<Duration>,
}

/// An HTTP request method. Methods are case-sensitive tokens, so `Other` keeps
/// the script's spelling. It may hold an invalid token; clients must reject
/// those before they open a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Options,
    Other(Box<str>),
}

impl HttpMethod {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
            Self::Other(method) => method,
        }
    }
}

impl From<&str> for HttpMethod {
    fn from(method: &str) -> Self {
        match method {
            // An empty method means GET, as in upstream k6.
            "GET" | "" => Self::Get,
            "POST" => Self::Post,
            "PUT" => Self::Put,
            "PATCH" => Self::Patch,
            "DELETE" => Self::Delete,
            "HEAD" => Self::Head,
            "OPTIONS" => Self::Options,
            other => Self::Other(other.into()),
        }
    }
}

/// Timing breakdown for an HTTP request (all in milliseconds).
///
/// `duration` is `sending + waiting + receiving`. Connection setup (`blocked`,
/// `connecting`, `tls_handshaking`) is not part of it.
#[derive(Debug, Clone, Default)]
pub struct Timings {
    pub blocked: f64,
    pub connecting: f64,
    pub tls_handshaking: f64,
    pub sending: f64,
    pub waiting: f64,
    pub receiving: f64,
    pub duration: f64,
}

/// One request on the wire and what came of it. A script-level request makes
/// one exchange per redirect hop, and each is measured as its own request.
#[derive(Debug, Clone)]
pub struct HttpExchange {
    pub method: HttpMethod,
    pub url: String,
    /// Zero if the exchange failed.
    pub status: u16,
    pub timings: Timings,
    /// When the response was complete or the exchange failed. Samples carry this
    /// time, because a hop is only recorded after the redirects that follow it.
    pub completed_at: SystemTime,
    pub data_sent: u64,
    pub data_received: u64,
}

/// A request that got no final response, with the traffic it still caused.
/// Clients return this inside `anyhow::Error`; callers downcast to account for it.
#[derive(Debug)]
pub struct HttpFailure {
    /// Redirect hops that completed before the failure.
    pub redirects: Vec<HttpExchange>,
    /// The exchange that failed. `None` if the last hop completed and could
    /// not be followed.
    pub failed: Option<HttpExchange>,
    pub error: anyhow::Error,
}

impl std::fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

impl std::error::Error for HttpFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

/// An HTTP response returned to the JS layer. All fields except `redirects`
/// describe the final exchange.
pub struct HttpResponse {
    /// The method of the final request, which a redirect may have changed.
    pub method: HttpMethod,
    /// Earlier hops, in the order they were sent.
    pub redirects: Vec<HttpExchange>,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: ResponseBody,
    pub timings: Timings,
    pub completed_at: SystemTime,
    pub url: String,
    /// Total bytes of the HTTP REQUEST as it appears on the wire:
    /// request line + all request headers + blank line + body. Matches the
    /// `data_sent` semantics upstream k6 uses (full HTTP message, not body only).
    pub data_sent: u64,
    /// Total bytes of the HTTP RESPONSE as it appears on the wire:
    /// status line + all response headers + blank line + body. Matches the
    /// `data_received` semantics upstream k6 uses.
    pub data_received: u64,
}

/// Response body with memory controls.
pub enum ResponseBody {
    /// Body was read and buffered (up to size cap).
    Buffered(Vec<u8>),
    /// Body was drained without storing (discardResponseBodies=true).
    Discarded,
}

/// Tags attached to metrics samples.
pub type Tags = Vec<(String, String)>;

/// Collects metrics from VU execution.
///
/// Implementations can aggregate in-memory (for summary output)
/// or stream to external systems (JSON, InfluxDB, etc.).
///
/// `record_check` carries `group_path` so per-check identity (CG-1 in
/// [`crate::metrics::MetricsRegistry`]) is preserved regardless of which
/// collector backs the runtime. A collector that drops the path will
/// silently collapse all checks of the same name across different groups
/// into a single record — exactly the bug CG-1 closed for the
/// `BuiltinMetrics` path. This trait has no implementors today; the
/// signature is kept faithful so the next implementor can't accidentally
/// regress.
pub trait MetricsCollector: Send + Sync {
    fn record_http(&self, timings: &Timings, tags: &Tags);
    fn record_check(&self, passed: bool, name: &str, group_path: &str, tags: &Tags);
    fn record_iteration(&self, duration: Duration, tags: &Tags);
    fn record_dropped(&self);
    fn record_data_sent(&self, bytes: u64, tags: &Tags);
    fn record_data_received(&self, bytes: u64, tags: &Tags);
}
