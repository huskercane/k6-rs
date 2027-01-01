//! Request accounting and redirect rules shared by both HTTP clients.
//!
//! One script-level request can put several requests on the wire. A [`Trace`]
//! records each of them as an [`HttpExchange`]. It lives outside the future that
//! sends the request, so a timeout that drops that future keeps the phases and
//! bytes measured so far.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result};
use hyper::Method;
use hyper::body::Bytes;
use hyper::header::LOCATION;

use k6_core::traits::{
    HttpExchange, HttpFailure, HttpMethod, HttpRequest, HttpResponse, ResponseBody, Timings,
};

/// Wire-level observations of one connection, written by its IO wrapper.
#[derive(Clone, Default)]
pub(crate) struct WireMetrics {
    pub(crate) bytes_written: Arc<AtomicU64>,
    pub(crate) bytes_read: Arc<AtomicU64>,
    pub(crate) last_write_at: Arc<Mutex<Option<Instant>>>,
}

#[derive(Clone, Copy)]
pub(crate) enum Phase {
    /// Before a connection attempt starts, including DNS.
    Blocked,
    Connecting,
    TlsHandshaking,
    /// From the first request byte to the response headers. The last write
    /// splits this into `sending` and `waiting`.
    AwaitingResponse,
    Receiving,
}

/// A connection's counters, with their values when this exchange got it.
struct Wire {
    metrics: WireMetrics,
    written_before: u64,
    read_before: u64,
}

pub(crate) struct ExchangeTrace {
    exchange: HttpExchange,
    started: Instant,
    phase: Option<(Phase, Instant)>,
    wire: Option<Wire>,
}

impl ExchangeTrace {
    pub(crate) fn enter(&mut self, phase: Phase) {
        let now = Instant::now();
        self.leave(now);
        self.phase = Some((phase, now));
    }

    /// Enter `Blocked`, unless a retry already did.
    pub(crate) fn begin_connection(&mut self) {
        if self.phase.is_none() {
            self.enter(Phase::Blocked);
        }
    }

    fn leave(&mut self, now: Instant) {
        let Some((phase, since)) = self.phase.take() else {
            return;
        };
        let ms = |from: Instant, to: Instant| to.duration_since(from).as_secs_f64() * 1000.0;
        let timings = &mut self.exchange.timings;
        match phase {
            Phase::Blocked => timings.blocked = ms(since, now),
            Phase::Connecting => timings.connecting = ms(since, now),
            Phase::TlsHandshaking => timings.tls_handshaking = ms(since, now),
            Phase::Receiving => timings.receiving = ms(since, now),
            Phase::AwaitingResponse => {
                // Without an IO wrapper, `sending` cannot be observed and the
                // whole interval counts as waiting. With one, no write means
                // the request is still being sent.
                let sent = match &self.wire {
                    None => since,
                    Some(wire) => wire
                        .metrics
                        .last_write_at
                        .lock()
                        .unwrap()
                        .map_or(now, |at| at.clamp(since, now)),
                };
                timings.sending = ms(since, sent);
                timings.waiting = ms(sent, now);
            }
        }
    }

    /// Start counting the bytes of `metrics` toward this exchange.
    pub(crate) fn attach(&mut self, metrics: &WireMetrics) {
        *metrics.last_write_at.lock().unwrap() = None;
        self.wire = Some(Wire {
            written_before: metrics.bytes_written.load(Ordering::Relaxed),
            read_before: metrics.bytes_read.load(Ordering::Relaxed),
            metrics: metrics.clone(),
        });
    }

    fn detach(&mut self) {
        if let Some(wire) = self.wire.take() {
            self.exchange.data_sent +=
                wire.metrics.bytes_written.load(Ordering::Relaxed) - wire.written_before;
            self.exchange.data_received +=
                wire.metrics.bytes_read.load(Ordering::Relaxed) - wire.read_before;
        }
    }

    /// A reused connection was already dead. Keep its bytes, and count the time
    /// lost on it as blocked: the request that gets measured is the retry.
    pub(crate) fn retry(&mut self) {
        self.detach();
        self.exchange.timings = Timings::default();
        self.phase = Some((Phase::Blocked, self.started));
    }

    /// Bytes estimated by a client that cannot observe the wire.
    pub(crate) fn add_bytes(&mut self, sent: u64, received: u64) {
        self.exchange.data_sent += sent;
        self.exchange.data_received += received;
    }

    pub(crate) fn complete(&mut self, status: u16) {
        self.finish();
        self.exchange.status = status;
    }

    fn finish(&mut self) {
        self.leave(Instant::now());
        self.detach();
        self.exchange.completed_at = SystemTime::now();
        let timings = &mut self.exchange.timings;
        timings.duration = timings.sending + timings.waiting + timings.receiving;
    }
}

/// Headers and body of the final response. The rest comes from the trace.
pub(crate) struct Reply {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: ResponseBody,
}

#[derive(Default)]
pub(crate) struct Trace {
    redirects: Vec<HttpExchange>,
    current: Option<ExchangeTrace>,
}

impl Trace {
    pub(crate) fn begin(&mut self, request: &OutgoingRequest) -> &mut ExchangeTrace {
        self.current.insert(ExchangeTrace {
            exchange: HttpExchange {
                method: request.method.clone(),
                url: request.url.clone(),
                status: 0,
                timings: Timings::default(),
                completed_at: SystemTime::now(),
                data_sent: 0,
                data_received: 0,
            },
            started: Instant::now(),
            phase: None,
            wire: None,
        })
    }

    /// The current exchange completed, and its response was not the final one.
    pub(crate) fn redirected(&mut self) {
        self.redirects
            .extend(self.current.take().map(|current| current.exchange));
    }

    pub(crate) fn conclude(mut self, result: Result<Reply>) -> Result<HttpResponse> {
        match (result, self.current) {
            (Ok(reply), Some(current)) => Ok(HttpResponse {
                method: current.exchange.method,
                redirects: self.redirects,
                status: reply.status,
                headers: reply.headers,
                body: reply.body,
                timings: current.exchange.timings,
                completed_at: current.exchange.completed_at,
                url: current.exchange.url,
                data_sent: current.exchange.data_sent,
                data_received: current.exchange.data_received,
            }),
            (Ok(_), None) => unreachable!("a reply always belongs to an exchange"),
            (Err(error), current) => {
                let failed = current.and_then(|mut current| {
                    if current.exchange.status != 0 {
                        // This hop got its response; following it failed.
                        self.redirects.push(current.exchange);
                        return None;
                    }
                    current.finish();
                    Some(current.exchange)
                });
                Err(HttpFailure {
                    redirects: self.redirects,
                    failed,
                    error,
                }
                .into())
            }
        }
    }
}

pub(crate) struct OutgoingRequest {
    pub(crate) method: HttpMethod,
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Option<Bytes>,
}

impl From<HttpRequest> for OutgoingRequest {
    fn from(req: HttpRequest) -> Self {
        Self {
            method: req.method,
            url: req.url,
            headers: req.headers,
            body: req.body.map(Bytes::from),
        }
    }
}

/// Convert a script's method, or reject it. Call this before connecting.
pub(crate) fn wire_method(method: &HttpMethod) -> Result<Method> {
    let name = method.as_str();
    let method =
        Method::from_bytes(name.as_bytes()).with_context(|| format!("invalid method {name:?}"))?;
    // CONNECT turns the connection into a tunnel instead of returning a response.
    anyhow::ensure!(
        method != Method::CONNECT,
        "method CONNECT is not supported by http.request"
    );
    Ok(method)
}

/// Follows redirects the way Go's HTTP client does, so that servers see the
/// same requests from k6-rs as from k6.
pub(crate) struct Redirector {
    remaining: u32,
    original_host: Option<url::Host<String>>,
}

impl Redirector {
    pub(crate) fn new(max_redirects: u32) -> Self {
        Self {
            remaining: max_redirects,
            original_host: None,
        }
    }

    /// Turn `req` into the next hop. Returns false if `reply` is final, which
    /// includes a redirect past the limit: the script then sees the redirect.
    pub(crate) fn follow(&mut self, reply: &Reply, req: &mut OutgoingRequest) -> Result<bool> {
        if self.remaining == 0 || !matches!(reply.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(false);
        }
        let Some(location) = header_value(&reply.headers, LOCATION.as_str()) else {
            return Ok(false);
        };
        let base = url::Url::parse(&req.url).context("parsing redirect base URL")?;
        let next = base.join(location).context("invalid redirect Location")?;
        // Compare against the initial hostname throughout the chain. Once
        // removed, credentials cannot reappear on a later hop back to that host.
        let host = base.host().context("redirect base missing host")?;
        let original = self.original_host.get_or_insert_with(|| host.to_owned());
        let trusted =
            trusted_redirect_host(original, next.host().context("redirect missing host")?);
        if base.origin() != next.origin() {
            req.headers.retain(|(name, _)| {
                if name.eq_ignore_ascii_case("host")
                    || name.eq_ignore_ascii_case("proxy-authorization")
                {
                    return false;
                }
                trusted
                    || !["authorization", "cookie", "cookie2", "www-authenticate"]
                        .iter()
                        .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
            });
        }
        // 307 and 308 repeat the request. The others drop the body, and every
        // method except GET and HEAD becomes GET.
        if matches!(reply.status, 301..=303) {
            if !matches!(req.method, HttpMethod::Get | HttpMethod::Head) {
                req.method = HttpMethod::Get;
            }
            req.body = None;
            req.headers.retain(|(k, _)| {
                !k.eq_ignore_ascii_case("content-length") && !k.eq_ignore_ascii_case("content-type")
            });
        }
        req.url = next.to_string();
        self.remaining -= 1;
        Ok(true)
    }
}

fn trusted_redirect_host(original: &url::Host<String>, next: url::Host<&str>) -> bool {
    match (original, next) {
        (url::Host::Domain(root), url::Host::Domain(host)) => {
            host == root
                || host
                    .strip_suffix(root.as_str())
                    .is_some_and(|prefix| prefix.ends_with('.'))
        }
        (url::Host::Ipv4(a), url::Host::Ipv4(b)) => *a == b,
        (url::Host::Ipv6(a), url::Host::Ipv6(b)) => *a == b,
        _ => false,
    }
}

pub(crate) fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redirect(status: u16, location: &str) -> Reply {
        Reply {
            status,
            headers: vec![("location".into(), location.into())],
            body: ResponseBody::Discarded,
        }
    }

    #[test]
    fn credentials_follow_the_initial_domain_until_the_first_untrusted_hop() {
        let mut request = OutgoingRequest {
            url: "http://Example.test/start".into(),
            method: HttpMethod::Get,
            headers: vec![
                ("Authorization".into(), "secret".into()),
                ("Cookie".into(), "key=value".into()),
            ],
            body: None,
        };
        let mut redirector = Redirector::new(10);
        for (location, count) in [
            ("https://example.test/", 2),
            ("https://a.example.test/", 2),
            ("https://b.example.test:8080/", 2),
            ("https://badexample.test/", 0),
            ("https://example.test/", 0),
        ] {
            assert!(
                redirector
                    .follow(&redirect(302, location), &mut request)
                    .unwrap()
            );
            assert_eq!(request.headers.len(), count, "{location}");
        }
        let ip = url::Host::parse("127.0.0.1").unwrap();
        assert!(!trusted_redirect_host(
            &ip,
            url::Host::Domain("a.127.0.0.1")
        ));
    }

    /// Expected methods were recorded from k6 v2.4.0 against a local server.
    #[test]
    fn redirect_methods_and_bodies_match_upstream() {
        for (status, method, expected, keeps_body) in [
            (301, "POST", "GET", false),
            (302, "PUT", "GET", false),
            (303, "PROPFIND", "GET", false),
            (302, "HEAD", "HEAD", false),
            (307, "POST", "POST", true),
            (308, "PROPFIND", "PROPFIND", true),
        ] {
            let mut request = OutgoingRequest {
                url: "http://example.test/".into(),
                method: method.into(),
                headers: vec![("Content-Type".into(), "text/plain".into())],
                body: Some(Bytes::from_static(b"body")),
            };
            assert!(
                Redirector::new(1)
                    .follow(&redirect(status, "/next"), &mut request)
                    .unwrap()
            );
            assert_eq!(request.method.as_str(), expected, "{status} {method}");
            assert_eq!(request.body.is_some(), keeps_body, "{status} {method}");
            assert_eq!(
                request.headers.len(),
                keeps_body as usize,
                "{status} {method}"
            );
        }
    }

    #[test]
    fn methods_keep_their_spelling_and_invalid_ones_are_rejected() {
        for method in ["GET", "PROPFIND", "pRopfind", "M-SEARCH"] {
            assert_eq!(wire_method(&method.into()).unwrap().as_str(), method);
        }
        for method in ["BAD METHOD", "GET\r\nX: y", "CONNECT"] {
            assert!(wire_method(&method.into()).is_err(), "{method:?}");
        }
    }
}
