//! InfluxDB output plugin: streams every sample to the InfluxDB 1.x `/write`
//! endpoint while the test runs.
//!
//! Usage: `--out influxdb=http://[user:password@]host:8086/database`
//!
//! Each sample becomes one point, as in upstream k6: the metric name is the
//! measurement, the sample's tags are its tags, and `value` is its only field.
//!
//! Delivery is bounded in both memory and time. Samples wait in a fixed-size
//! queue and are dropped when it is full, a failing batch is retried a limited
//! number of times, and shutdown has a deadline. Every lost sample is counted,
//! and a run that lost any fails.

use std::collections::HashSet;
use std::fmt::Write;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::Output;
use super::event_stream::{EventSink, SinkEvent};
use crate::metrics::MetricsSnapshot;

#[derive(Clone, Copy)]
struct Limits {
    /// How long a sample may wait for its batch to fill up.
    flush_interval: Duration,
    batch_size: usize,
    request_timeout: Duration,
    /// Attempts per batch, including the first.
    attempts: u32,
    /// Delay before the first retry. Doubles with each further one.
    backoff: Duration,
    /// Time to deliver what is left once the test is over. Leaves room for all
    /// attempts of one batch.
    shutdown: Duration,
}

const LIMITS: Limits = Limits {
    flush_interval: Duration::from_secs(1),
    batch_size: 10_000,
    request_timeout: Duration::from_secs(5),
    attempts: 4,
    backoff: Duration::from_millis(250),
    shutdown: Duration::from_secs(30),
};

pub struct InfluxDbOutput {
    write_url: url::Url,
    credentials: Option<(String, String)>,
    /// Destination without credentials, for messages.
    destination: String,
    capacity: usize,
    limits: Limits,
    sink: Option<EventSink>,
    stop: CancellationToken,
    writer: Option<JoinHandle<Result<()>>>,
}

impl InfluxDbOutput {
    pub fn new(url: &str, capacity: usize) -> Result<Self> {
        // Do not put the URL in errors: it may hold a password.
        let mut url = url::Url::parse(url).context("invalid InfluxDB URL")?;
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https") && url.has_host(),
            "the InfluxDB URL must look like http://host:8086/database"
        );
        anyhow::ensure!(
            url.query().is_none() && url.fragment().is_none(),
            "the InfluxDB URL takes no options: use http://host:8086/database"
        );
        let decode = |part: &str| -> Result<String> {
            // A query string decoder would turn `+` into a space.
            let encoded = part.replace('+', "%2B");
            let pairs = format!("v={encoded}");
            Ok(url::form_urlencoded::parse(pairs.as_bytes())
                .next()
                .context("invalid InfluxDB URL")?
                .1
                .into_owned())
        };
        let database = decode(url.path().trim_matches('/'))?;
        anyhow::ensure!(
            !database.is_empty(),
            "the InfluxDB URL must name a database: http://host:8086/database"
        );
        let credentials = if url.username().is_empty() {
            None
        } else {
            Some((
                decode(url.username())?,
                decode(url.password().unwrap_or_default())?,
            ))
        };
        // These only fail for URLs without a host.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        let destination = url.to_string();
        url.set_path("/write");
        url.query_pairs_mut()
            .append_pair("db", &database)
            .append_pair("precision", "ns");
        Ok(Self {
            write_url: url,
            credentials,
            destination,
            capacity,
            limits: LIMITS,
            sink: None,
            stop: CancellationToken::new(),
            writer: None,
        })
    }
}

impl Output for InfluxDbOutput {
    fn start(&mut self) -> Result<()> {
        let client = reqwest::Client::builder()
            .timeout(self.limits.request_timeout)
            // Following a redirect can turn the POST into a GET and lose the batch.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("creating the InfluxDB client")?;
        let (sink, queue) = EventSink::channel(self.capacity);
        let writer = Writer {
            client,
            write_url: self.write_url.clone(),
            credentials: self.credentials.clone(),
            destination: self.destination.clone(),
            limits: self.limits,
            batch: Batch::default(),
            failing: false,
            delivered: 0,
            undelivered: 0,
            last_error: None,
        };
        // The writer must not hold a sender, or the queue would never close.
        let drops = sink.drop_counter();
        self.writer = Some(tokio::spawn(writer.run(queue, self.stop.clone(), drops)));
        self.sink = Some(sink);
        Ok(())
    }

    fn uses_snapshots(&self) -> bool {
        false
    }

    fn add_snapshot(&mut self, _snapshot: &MetricsSnapshot, _elapsed_secs: f64) -> Result<()> {
        Ok(())
    }

    fn stop(&mut self) -> Result<()> {
        self.sink = None;
        self.stop.cancel();
        Ok(())
    }

    fn description(&self) -> String {
        format!("influxdb ({})", self.destination)
    }

    fn event_sink(&self) -> Option<EventSink> {
        self.sink.clone()
    }

    fn take_writer_handle(&mut self) -> Option<JoinHandle<Result<()>>> {
        self.writer.take()
    }
}

/// Samples in line protocol.
#[derive(Default)]
struct Batch {
    lines: String,
    samples: u64,
    /// Timestamps of this batch and the one before it. VUs may queue samples
    /// slightly out of order, so the last one alone is not enough.
    timestamps: HashSet<i128>,
    previous_timestamps: HashSet<i128>,
}

impl Batch {
    /// Returns false if line protocol cannot represent the sample.
    fn push(&mut self, sample: &SinkEvent) -> bool {
        if !sample.value.is_finite() || sample.metric_name.is_empty() {
            return false;
        }
        // InfluxDB replaces a point that has the same series and timestamp, so
        // simultaneous samples must differ by at least a nanosecond.
        let mut timestamp = sample.time.unix_timestamp_nanos();
        while self.previous_timestamps.contains(&timestamp) || !self.timestamps.insert(timestamp) {
            timestamp += 1;
        }

        escape(&mut self.lines, &sample.metric_name, &[',', ' ']);
        for (key, value) in &sample.tags {
            // Line protocol has no empty tags.
            if key.is_empty() || value.is_empty() {
                continue;
            }
            self.lines.push(',');
            escape(&mut self.lines, key, &[',', '=', ' ']);
            self.lines.push('=');
            escape(&mut self.lines, value, &[',', '=', ' ']);
        }
        let _ = writeln!(self.lines, " value={} {timestamp}", sample.value);
        self.samples += 1;
        true
    }

    fn clear(&mut self) -> u64 {
        self.lines.clear();
        std::mem::swap(&mut self.timestamps, &mut self.previous_timestamps);
        self.timestamps.clear();
        std::mem::take(&mut self.samples)
    }
}

fn escape(out: &mut String, text: &str, special: &[char]) {
    for c in text.chars() {
        match c {
            // A line break would end the point, and there is no escape for it.
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c => {
                if special.contains(&c) {
                    out.push('\\');
                }
                out.push(c);
            }
        }
    }
    // A backslash is literal unless it precedes a special character, and the
    // delimiter that follows is one. It cannot be escaped either.
    if out.ends_with('\\') {
        out.push('_');
    }
}

enum Rejection {
    Permanent(String),
    Transient(String),
}

struct Writer {
    client: reqwest::Client,
    write_url: url::Url,
    credentials: Option<(String, String)>,
    destination: String,
    limits: Limits,
    batch: Batch,
    failing: bool,
    delivered: u64,
    undelivered: u64,
    last_error: Option<String>,
}

impl Writer {
    async fn run(
        mut self,
        mut queue: mpsc::Receiver<SinkEvent>,
        stop: CancellationToken,
        dropped: impl Fn() -> u64,
    ) -> Result<()> {
        let shutdown = self.limits.shutdown;
        let finished = tokio::select! {
            _ = self.deliver_all(&mut queue) => true,
            _ = async {
                stop.cancelled().await;
                tokio::time::sleep(shutdown).await;
            } => false,
        };
        if !finished {
            queue.close();
            self.undelivered += self.batch.clear() + queue.len() as u64;
            self.last_error
                .get_or_insert_with(|| format!("not finished {shutdown:?} after the test"));
        }

        let dropped = dropped();
        if dropped == 0 && self.undelivered == 0 {
            return Ok(());
        }
        let reason = self
            .last_error
            .map(|error| format!(" (last error: {error})"))
            .unwrap_or_default();
        anyhow::bail!(
            "influxdb ({}) is missing samples: {} delivered, {} undelivered{reason}, \
             {dropped} dropped because the queue was full",
            self.destination,
            self.delivered,
            self.undelivered,
        )
    }

    /// Runs until the queue is closed and empty.
    async fn deliver_all(&mut self, queue: &mut mpsc::Receiver<SinkEvent>) {
        // The interval starts with a batch's first sample, so an idle test does
        // not wake this task.
        while let Some(sample) = queue.recv().await {
            self.add(&sample);
            let flush_at = Instant::now() + self.limits.flush_interval;
            while self.batch.samples < self.limits.batch_size as u64 {
                match tokio::time::timeout_at(flush_at, queue.recv()).await {
                    Ok(Some(sample)) => self.add(&sample),
                    Ok(None) | Err(_) => break,
                }
            }
            if self.batch.samples > 0 {
                self.deliver_batch().await;
            }
        }
    }

    fn add(&mut self, sample: &SinkEvent) {
        if !self.batch.push(sample) {
            self.undelivered += 1;
            self.last_error = Some(format!(
                "InfluxDB cannot store {} = {}",
                sample.metric_name, sample.value
            ));
        }
    }

    async fn deliver_batch(&mut self) {
        // Cheap to clone for each attempt.
        let body = bytes::Bytes::copy_from_slice(self.batch.lines.as_bytes());
        let mut backoff = self.limits.backoff;
        let mut attempt = 1;
        loop {
            let error = match self.post(body.clone()).await {
                Ok(()) => {
                    self.delivered += self.batch.clear();
                    if std::mem::take(&mut self.failing) {
                        eprintln!("  influxdb: delivery recovered");
                    }
                    return;
                }
                Err(Rejection::Transient(_)) if attempt < self.limits.attempts => {
                    attempt += 1;
                    tokio::time::sleep(backoff).await;
                    backoff *= 2;
                    continue;
                }
                Err(Rejection::Transient(error) | Rejection::Permanent(error)) => error,
            };
            // Report an outage when it starts, not once per batch.
            if !std::mem::replace(&mut self.failing, true) {
                eprintln!("  warning: influxdb: losing samples: {error}");
            }
            self.undelivered += self.batch.clear();
            self.last_error = Some(error);
            return;
        }
    }

    async fn post(&self, body: bytes::Bytes) -> Result<(), Rejection> {
        let mut request = self.client.post(self.write_url.clone()).body(body);
        if let Some((user, password)) = &self.credentials {
            request = request.basic_auth(user, Some(password));
        }
        let response = request
            .send()
            .await
            .map_err(|error| Rejection::Transient(format!("{:#}", anyhow::Error::from(error))))?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        // InfluxDB explains rejections in the body, for example a missing database.
        let detail: String = response
            .text()
            .await
            .unwrap_or_default()
            .trim()
            .chars()
            .take(200)
            .collect();
        let error = format!("HTTP {status} {detail}").trim_end().to_owned();
        if status.is_server_error() || matches!(status.as_u16(), 408 | 429) {
            Err(Rejection::Transient(error))
        } else {
            Err(Rejection::Permanent(error))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::{Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;

    use crate::metrics::MetricsRegistry;

    const TEST_LIMITS: Limits = Limits {
        flush_interval: Duration::from_millis(20),
        batch_size: 100,
        request_timeout: Duration::from_millis(200),
        attempts: 3,
        backoff: Duration::from_millis(5),
        shutdown: Duration::from_millis(300),
    };

    #[derive(Default)]
    struct Receiver {
        /// Answers for the next requests. Once empty, requests succeed.
        script: Vec<StatusCode>,
        always: Option<StatusCode>,
        delay: Duration,
        requests: usize,
        accepted: Vec<String>,
        authorization: Option<String>,
        query: BTreeMap<String, String>,
    }

    async fn receive(
        State(state): State<Arc<Mutex<Receiver>>>,
        Query(query): Query<BTreeMap<String, String>>,
        headers: HeaderMap,
        body: String,
    ) -> (StatusCode, &'static str) {
        let delay = state.lock().unwrap().delay;
        tokio::time::sleep(delay).await;
        let mut state = state.lock().unwrap();
        state.requests += 1;
        state.query = query;
        state.authorization = headers
            .get("authorization")
            .map(|v| v.to_str().unwrap().to_owned());
        let status = match state.always {
            Some(status) => status,
            None if state.script.is_empty() => StatusCode::NO_CONTENT,
            None => state.script.remove(0),
        };
        if status.is_success() {
            state.accepted.extend(body.lines().map(str::to_owned));
        }
        (
            status,
            if status.is_success() {
                ""
            } else {
                "the reason"
            },
        )
    }

    async fn start(receiver: Receiver) -> (String, Arc<Mutex<Receiver>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(receiver));
        let app = Router::new()
            .route("/write", post(receive))
            .with_state(state.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        (address.to_string(), state)
    }

    /// Send `samples` counter samples through a registry, then shut down in the
    /// order the CLI does.
    async fn export(url: &str, capacity: usize, samples: u64) -> Result<()> {
        let mut output = InfluxDbOutput::new(url, capacity)?;
        output.limits = TEST_LIMITS;
        output.start()?;
        let registry = MetricsRegistry::new();
        registry.add_event_sink(output.event_sink().unwrap());
        for i in 0..samples {
            registry.counter_add_tagged("hits", 1, &[("i".into(), i.to_string())]);
        }
        output.stop()?;
        registry.clear_event_sinks();
        output.take_writer_handle().unwrap().await?
    }

    #[tokio::test]
    async fn delivers_every_sample_with_credentials() {
        let (address, state) = start(Receiver::default()).await;
        export(&format!("http://me:p%40ss+1@{address}/my%20db"), 1000, 250)
            .await
            .unwrap();
        let state = state.lock().unwrap();
        assert_eq!(state.accepted.len(), 250);
        assert!(state.requests >= 3, "batches hold at most 100 samples");
        assert_eq!(state.query["db"], "my db");
        assert_eq!(state.query["precision"], "ns");
        // me:p@ss+1
        assert_eq!(state.authorization.as_deref(), Some("Basic bWU6cEBzcysx"));
    }

    #[tokio::test]
    async fn retries_transient_failures_without_losing_samples() {
        let (address, state) = start(Receiver {
            script: vec![
                StatusCode::SERVICE_UNAVAILABLE,
                StatusCode::TOO_MANY_REQUESTS,
            ],
            ..Default::default()
        })
        .await;
        export(&format!("http://{address}/k6"), 1000, 5)
            .await
            .unwrap();
        let state = state.lock().unwrap();
        assert_eq!((state.requests, state.accepted.len()), (3, 5));
    }

    #[tokio::test]
    async fn rejected_batches_fail_the_output_without_retries() {
        let (address, state) = start(Receiver {
            always: Some(StatusCode::NOT_FOUND),
            ..Default::default()
        })
        .await;
        let error = export(&format!("http://me:secret@{address}/k6"), 1000, 5)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("0 delivered, 5 undelivered"), "{error}");
        assert!(error.contains("404 Not Found the reason"), "{error}");
        assert!(!error.contains("secret"), "{error}");
        assert_eq!(state.lock().unwrap().requests, 1);
    }

    #[tokio::test]
    async fn an_unavailable_receiver_exhausts_the_retry_budget() {
        // Bind and drop a listener to get a port that refuses connections.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let error = export(&format!("http://{address}/k6"), 1000, 5)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("0 delivered, 5 undelivered"), "{error}");
    }

    #[tokio::test]
    async fn a_slow_receiver_cannot_delay_shutdown_past_the_deadline() {
        let (address, _) = start(Receiver {
            delay: Duration::from_millis(150),
            ..Default::default()
        })
        .await;
        let started = std::time::Instant::now();
        let error = export(&format!("http://{address}/k6"), 1000, 1000)
            .await
            .unwrap_err()
            .to_string();
        assert!(started.elapsed() < Duration::from_secs(2));
        // Every sample is accounted for.
        let count = |label: &str| -> u64 {
            let end = error.find(label).unwrap();
            error[..end]
                .trim_end()
                .rsplit([' ', ','])
                .next()
                .unwrap()
                .parse()
                .unwrap()
        };
        assert!(count("delivered,") > 0, "{error}");
        assert_eq!(count("delivered,") + count("undelivered"), 1000, "{error}");
    }

    #[tokio::test]
    async fn a_full_queue_drops_samples_visibly() {
        let (address, state) = start(Receiver::default()).await;
        // This test's single thread queues all samples before the writer runs.
        let error = export(&format!("http://{address}/k6"), 10, 25)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("10 delivered, 0 undelivered"), "{error}");
        assert!(error.contains("15 dropped"), "{error}");
        assert_eq!(state.lock().unwrap().accepted.len(), 10);
    }

    #[test]
    fn line_protocol_escapes_and_keeps_points_distinct() {
        let time = time::OffsetDateTime::from_unix_timestamp_nanos(1_000).unwrap();
        let sample = |name: &str, tags: &[(&str, &str)], value| SinkEvent {
            metric_name: name.into(),
            metric_kind: crate::output::event_stream::MetricKind::Trend,
            time,
            value,
            tags: tags
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };
        let mut batch = Batch::default();
        assert!(batch.push(&sample(
            "http req,x",
            &[
                ("a b", "x,y=z"),
                ("dir", r"C:\tmp\"),
                ("empty", ""),
                ("text", "one\ntwo"),
            ],
            1.5,
        )));
        assert!(batch.push(&sample("m", &[], 2.0)));
        assert!(!batch.push(&sample("m", &[], f64::NAN)));
        assert_eq!(
            batch.lines,
            concat!(
                r"http\ req\,x,a\ b=x\,y\=z,dir=C:\tmp\_,text=one\ntwo value=1.5 1000",
                "\n",
                "m value=2 1001\n",
            )
        );
        assert_eq!(batch.clear(), 2);

        // A late sample keeps its time, and batches do not collide either.
        let mut late = sample("m", &[], 3.0);
        late.time -= Duration::from_nanos(500);
        assert!(batch.push(&late));
        assert!(batch.push(&sample("m", &[], 4.0)));
        assert_eq!(batch.lines, "m value=3 500\nm value=4 1002\n");
    }

    #[test]
    fn rejects_urls_it_cannot_honor() {
        for url in [
            "localhost:8086/k6",
            "http://localhost:8086/",
            "udp://localhost:8089/k6",
            "http://localhost:8086/k6?retention=week",
        ] {
            assert!(InfluxDbOutput::new(url, 1).is_err(), "{url}");
        }
        let output = InfluxDbOutput::new("http://me:secret@localhost:8086/k6", 1).unwrap();
        assert_eq!(output.description(), "influxdb (http://localhost:8086/k6)");
    }
}
