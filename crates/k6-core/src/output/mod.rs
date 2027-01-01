//! Output plugins for streaming metrics to external systems.
//!
//! Each plugin implements the `Output` trait. Plugins are instantiated via `--out` CLI flag:
//! - `--out json=results.json`
//! - `--out csv=results.csv`
//! - `--out influxdb=http://localhost:8086/k6`
//! - `--out duckdb=results.duckdb`

pub mod csv;
pub mod duckdb;
pub mod event_stream;
pub mod influxdb;
pub mod json;

use crate::metrics::{MetricsSnapshot, SeriesId};

/// A metric sample emitted during test execution.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MetricSample {
    /// Metric name (e.g., "http_req_duration")
    pub metric: String,
    /// Metric type: "counter", "gauge", "rate", "trend"
    pub metric_type: MetricType,
    /// Timestamp (milliseconds since test start)
    pub timestamp: f64,
    /// The metric value(s)
    pub value: MetricValue,
    /// Tags attached to this sample
    pub tags: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum MetricType {
    Counter,
    Gauge,
    Rate,
    Trend,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(untagged)]
pub enum MetricValue {
    Counter {
        count: f64,
        rate: f64,
    },
    Gauge {
        value: f64,
        min: f64,
        max: f64,
    },
    Rate {
        rate: f64,
        passes: u64,
        total: u64,
    },
    Trend {
        avg: f64,
        min: f64,
        med: f64,
        max: f64,
        p90: f64,
        p95: f64,
        count: u64,
    },
}

/// How many series for full tag sets a registry keeps for outputs that write
/// snapshots. At up to roughly 100 KiB for a trend, this bounds them to
/// 100 MiB.
pub const SNAPSHOT_SERIES_LIMIT: usize = 1_000;

/// An output plugin takes either metric snapshots or the stream of samples.
pub trait Output: Send {
    /// Called once before the test starts. Initialize connections, open files, etc.
    fn start(&mut self) -> anyhow::Result<()>;

    /// Whether this output needs `add_snapshot`, including its tagged series.
    fn uses_snapshots(&self) -> bool {
        true
    }

    /// Called after each scenario with a snapshot of all metrics.
    fn add_snapshot(&mut self, snapshot: &MetricsSnapshot, elapsed_secs: f64)
    -> anyhow::Result<()>;

    /// Called once after the test ends. Flush buffers, close connections.
    fn stop(&mut self) -> anyhow::Result<()>;

    /// Human-readable description for banner output (e.g., "json (results.json)")
    fn description(&self) -> String;

    /// CG-6 — the sink for this output's sample stream, if it takes one. The
    /// caller installs it on the `MetricsRegistry`.
    fn event_sink(&self) -> Option<event_stream::EventSink> {
        None
    }

    /// CG-6 — companion to `event_sink`: the task that drains the stream, on
    /// first call. The runner awaits it at stop, after dropping all sinks. An
    /// error means the output is incomplete, and fails the run.
    fn take_writer_handle(&mut self) -> Option<tokio::task::JoinHandle<anyhow::Result<()>>> {
        None
    }
}

/// Parse `--out` flag value into (plugin_name, arg).
/// Format: `name=arg` or just `name`.
pub fn parse_out_flag(value: &str) -> (&str, Option<&str>) {
    if let Some(idx) = value.find('=') {
        (&value[..idx], Some(&value[idx + 1..]))
    } else {
        (value, None)
    }
}

/// Create an output plugin from a parsed `--out` flag.
pub fn create_output(name: &str, arg: Option<&str>) -> anyhow::Result<Box<dyn Output>> {
    create_output_with_buffer_size(name, arg, None)
}

/// CG-6 variant: like `create_output` but threads `buffer_size` to outputs
/// that use a bounded event sink. Snapshot-only outputs ignore the value.
pub fn create_output_with_buffer_size(
    name: &str,
    arg: Option<&str>,
    buffer_size: Option<usize>,
) -> anyhow::Result<Box<dyn Output>> {
    let cap = buffer_size.unwrap_or(event_stream::DEFAULT_CHANNEL_CAPACITY);
    anyhow::ensure!(cap > 0, "--out-buffer-size must be at least 1");
    match name {
        "json" => {
            let path = arg.unwrap_or("results.json");
            Ok(Box::new(json::JsonOutput::with_capacity(path, cap)))
        }
        "csv" => {
            let path = arg.unwrap_or("results.csv");
            Ok(Box::new(csv::CsvOutput::new(path)))
        }
        "influxdb" => {
            let url = arg.ok_or_else(|| {
                anyhow::anyhow!(
                    "influxdb output requires a URL: --out influxdb=http://host:8086/dbname"
                )
            })?;
            Ok(Box::new(influxdb::InfluxDbOutput::new(url, cap)?))
        }
        "prometheus" | "prometheus-rw" | "experimental-prometheus-rw" => anyhow::bail!(
            "output {name} is not supported: k6-rs cannot send metrics to Prometheus yet. \
             Use influxdb=http://host:8086/dbname for live metrics, or json=file.json"
        ),
        "duckdb" => {
            let path = arg.unwrap_or("results.duckdb");
            Ok(Box::new(duckdb::DuckDbOutput::new(path)))
        }
        _ => anyhow::bail!("unknown output plugin: {name}. Available: json, csv, influxdb, duckdb"),
    }
}

/// Convert a MetricsSnapshot into a flat list of MetricSamples: the total of each
/// metric, then its series by full tag set. Submetrics selected by thresholds are
/// left out, because they overlap with both.
pub fn snapshot_to_samples(snapshot: &MetricsSnapshot, elapsed_secs: f64) -> Vec<MetricSample> {
    let timestamp = elapsed_secs * 1000.0;
    let mut samples = Vec::new();
    let mut push = |id: &SeriesId, metric_type, value| {
        samples.push(MetricSample {
            metric: id.name.clone(),
            metric_type,
            timestamp,
            value,
            tags: id.tags.clone(),
        });
    };
    let total = |name: &String| {
        (!name.contains('{')).then(|| SeriesId {
            name: name.clone(),
            tags: Default::default(),
        })
    };
    let tagged = &snapshot.tagged;

    let counter = |count: &f64, rate: &f64| MetricValue::Counter {
        count: *count,
        rate: *rate,
    };
    for (name, count, rate) in &snapshot.counters {
        if let Some(id) = total(name) {
            push(&id, MetricType::Counter, counter(count, rate));
        }
    }
    for (id, count, rate) in &tagged.counters {
        push(id, MetricType::Counter, counter(count, rate));
    }

    let gauge = |value: &f64, min: &f64, max: &f64| MetricValue::Gauge {
        value: *value,
        min: *min,
        max: *max,
    };
    for (name, value, min, max) in &snapshot.gauges {
        if let Some(id) = total(name) {
            push(&id, MetricType::Gauge, gauge(value, min, max));
        }
    }
    for (id, value, min, max) in &tagged.gauges {
        push(id, MetricType::Gauge, gauge(value, min, max));
    }

    let rate_value = |rate: &f64, passes: &u64, total: &u64| MetricValue::Rate {
        rate: *rate,
        passes: *passes,
        total: *total,
    };
    for (name, rate, passes, count) in &snapshot.rates {
        if let Some(id) = total(name) {
            push(&id, MetricType::Rate, rate_value(rate, passes, count));
        }
    }
    for (id, rate, passes, count) in &tagged.rates {
        push(id, MetricType::Rate, rate_value(rate, passes, count));
    }

    let trend = |stats: &crate::metrics::TrendStats| MetricValue::Trend {
        avg: stats.avg,
        min: stats.min,
        med: stats.med,
        max: stats.max,
        p90: stats.p90,
        p95: stats.p95,
        count: stats.count,
    };
    for (name, stats) in &snapshot.trends {
        if let Some(id) = total(name) {
            push(&id, MetricType::Trend, trend(stats));
        }
    }
    for (id, stats) in &tagged.trends {
        push(id, MetricType::Trend, trend(stats));
    }

    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_out_flag_with_arg() {
        let (name, arg) = parse_out_flag("json=results.json");
        assert_eq!(name, "json");
        assert_eq!(arg, Some("results.json"));
    }

    #[test]
    fn parse_out_flag_without_arg() {
        let (name, arg) = parse_out_flag("json");
        assert_eq!(name, "json");
        assert_eq!(arg, None);
    }

    #[test]
    fn unsupported_outputs_are_rejected_with_an_alternative() {
        for name in ["prometheus", "experimental-prometheus-rw"] {
            let error = create_output(name, Some("http://localhost:9090/api/v1/write"))
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("not supported"), "{error}");
            assert!(error.contains("influxdb="), "{error}");
        }
    }

    #[test]
    fn samples_hold_totals_and_full_tag_sets_but_no_selected_submetrics() {
        let registry = crate::metrics::MetricsRegistry::with_series(["hits{a:1}"], 10);
        let tags =
            [("a", "1"), ("url", "http://x/?q={1,2}")].map(|(k, v)| (k.to_string(), v.to_string()));
        registry.counter_add_tagged("hits", 3.0, &tags);
        let samples = snapshot_to_samples(&registry.snapshot_with_tagged_series(1.0), 1.0);
        let tag_sets: Vec<_> = samples.iter().map(|s| s.tags.clone()).collect();
        assert_eq!(tag_sets, [Default::default(), tags.into_iter().collect()]);
    }

    #[test]
    fn create_json_output() {
        let output = create_output("json", Some("/tmp/test.json"));
        assert!(output.is_ok());
        assert!(output.unwrap().description().contains("json"));
    }

    #[test]
    fn create_csv_output() {
        let output = create_output("csv", Some("/tmp/test.csv"));
        assert!(output.is_ok());
    }

    #[test]
    fn create_unknown_output_fails() {
        let output = create_output("unknown", None);
        assert!(output.is_err());
    }

    #[test]
    fn snapshot_to_samples_converts() {
        use crate::metrics::{MetricsSnapshot, TrendStats};

        let snapshot = MetricsSnapshot {
            trend_histograms: std::collections::HashMap::new(),
            rate_names: Default::default(),
            group_tree: crate::metrics::GroupSnapshot::default(),
            tagged: Default::default(),
            counters: vec![("http_reqs".to_string(), 100.0, 10.0)],
            gauges: vec![("vus".to_string(), 5.0, 1.0, 10.0)],
            rates: vec![("checks".to_string(), 0.95, 95, 100)],
            trends: vec![(
                "http_req_duration".to_string(),
                TrendStats {
                    p99: 0.0,
                    avg: 100.0,
                    min: 10.0,
                    med: 90.0,
                    max: 500.0,
                    p90: 200.0,
                    p95: 300.0,
                    count: 100,
                },
            )],
        };

        let samples = snapshot_to_samples(&snapshot, 10.0);
        assert_eq!(samples.len(), 4);
        assert_eq!(samples[0].metric, "http_reqs");
        assert_eq!(samples[1].metric, "vus");
        assert_eq!(samples[2].metric, "checks");
        assert_eq!(samples[3].metric, "http_req_duration");
    }
}
