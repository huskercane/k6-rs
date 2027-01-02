use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use md5::{Digest, Md5};
use serde::Serialize;

use crate::metrics::{GroupSnapshot, MetricsSnapshot};
use crate::selector::MetricSelector;
use crate::thresholds::ThresholdResults;

/// Summary data object passed to handleSummary().
/// Matches the k6 data structure that handleSummary receives.
#[derive(Debug, Serialize)]
pub struct SummaryData {
    pub metrics: HashMap<String, SummaryMetric>,
    pub root_group: SummaryGroup,
    pub state: SummaryState,
}

#[derive(Debug, Serialize)]
pub struct SummaryMetric {
    #[serde(rename = "type")]
    pub metric_type: String,
    pub contains: String,
    pub values: HashMap<String, f64>,
    /// Outcome of each threshold on this metric by expression, as in the data that
    /// k6 passes to handleSummary(). Absent if the metric has no thresholds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thresholds: Option<BTreeMap<String, SummaryThreshold>>,
}

#[derive(Debug, Serialize)]
pub struct SummaryThreshold {
    pub ok: bool,
}

/// Group node in the `root_group` tree. CG-1 schema bump: mirrors upstream
/// k6's `lib.Group` JSON shape — `groups` and `checks` are always present
/// (empty maps if no children), `id` is md5(path). CG-1 routes per-check
/// records to the right group node by walking each check's `group_path`;
/// CG-2 will additionally surface group_duration stats on each node.
#[derive(Debug, Serialize)]
pub struct SummaryGroup {
    pub name: String,
    pub path: String,
    pub id: String,
    pub groups: BTreeMap<String, SummaryGroup>,
    pub checks: BTreeMap<String, SummaryCheck>,
}

/// Per-check entry inside a `SummaryGroup`. Matches upstream's `lib.Check`
/// JSON shape: `path` is `group_path + "::" + name`, `id` is md5(path),
/// and `passes`/`fails` are int counts (not booleans or rates — that's the
/// aggregate `checks` metric's job).
#[derive(Debug, Serialize)]
pub struct SummaryCheck {
    pub name: String,
    pub path: String,
    pub id: String,
    pub passes: u64,
    pub fails: u64,
}

#[derive(Debug, Serialize)]
pub struct SummaryState {
    pub is_std_out_tty: bool,
    pub test_run_duration_ms: f64,
}

fn md5_hex(s: &str) -> String {
    let digest = Md5::digest(s.as_bytes());
    let mut out = String::with_capacity(32);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

/// Convert one `GroupSnapshot` tree node into the corresponding
/// `SummaryGroup` JSON node. CG-2: the engine's snapshot already carries the
/// full tree, so this is a pure structural map — no pre-materialization or
/// path-walking is needed here anymore.
fn convert_group(snap: &GroupSnapshot) -> SummaryGroup {
    let mut groups = BTreeMap::new();
    for (key, child) in &snap.children {
        groups.insert(key.clone(), convert_group(child));
    }
    let mut checks = BTreeMap::new();
    for (name, (passes, fails)) in &snap.checks {
        let check_path = format!("{}::{}", snap.path, name);
        checks.insert(
            name.clone(),
            SummaryCheck {
                name: name.clone(),
                path: check_path.clone(),
                id: md5_hex(&check_path),
                passes: *passes,
                fails: *fails,
            },
        );
    }
    SummaryGroup {
        name: snap.name.clone(),
        path: snap.path.clone(),
        id: md5_hex(&snap.path),
        groups,
        checks,
    }
}

/// Build the data object that gets passed to handleSummary() and emitted via
/// --summary-export. Like upstream, it has every metric's untagged aggregate and
/// the submetrics that thresholds select, which is what the registry tracks.
pub fn build_summary_data(snapshot: &MetricsSnapshot, duration: Duration) -> SummaryData {
    let mut metrics = HashMap::new();

    for (name, value, rate) in &snapshot.counters {
        let mut values = HashMap::new();
        values.insert("count".to_string(), *value);
        values.insert("rate".to_string(), *rate);
        metrics.insert(
            name.clone(),
            SummaryMetric {
                metric_type: "counter".to_string(),
                contains: "default".to_string(),
                values,
                thresholds: None,
            },
        );
    }

    for (name, value, min, max) in &snapshot.gauges {
        let mut values = HashMap::new();
        values.insert("value".to_string(), *value);
        values.insert("min".to_string(), *min);
        values.insert("max".to_string(), *max);
        metrics.insert(
            name.clone(),
            SummaryMetric {
                metric_type: "gauge".to_string(),
                contains: "default".to_string(),
                values,
                thresholds: None,
            },
        );
    }

    for (name, rate, passes, total) in &snapshot.rates {
        let mut values = HashMap::new();
        values.insert("rate".to_string(), *rate);
        values.insert("passes".to_string(), *passes as f64);
        values.insert("fails".to_string(), (*total - *passes) as f64);
        metrics.insert(
            name.clone(),
            SummaryMetric {
                metric_type: "rate".to_string(),
                contains: "default".to_string(),
                values,
                thresholds: None,
            },
        );
    }

    for (name, stats) in &snapshot.trends {
        let mut values = HashMap::new();
        values.insert("avg".to_string(), stats.avg);
        values.insert("min".to_string(), stats.min);
        values.insert("med".to_string(), stats.med);
        values.insert("max".to_string(), stats.max);
        values.insert("p(90)".to_string(), stats.p90);
        values.insert("p(95)".to_string(), stats.p95);
        values.insert("p(99)".to_string(), stats.p99);
        values.insert("count".to_string(), stats.count as f64);

        let contains = if name.starts_with("http_req") || name.contains("duration") {
            "time"
        } else {
            "default"
        };

        metrics.insert(
            name.clone(),
            SummaryMetric {
                metric_type: "trend".to_string(),
                contains: contains.to_string(),
                values,
                thresholds: None,
            },
        );
    }

    // CG-2: the engine's MetricsSnapshot already holds the full group tree
    // as first-class data. The JSON view is a direct one-to-one conversion.
    let root_group = convert_group(&snapshot.group_tree);

    SummaryData {
        metrics,
        root_group,
        state: SummaryState {
            is_std_out_tty: std::io::IsTerminal::is_terminal(&std::io::stdout()),
            test_run_duration_ms: duration.as_secs_f64() * 1000.0,
        },
    }
}

impl SummaryData {
    /// Add the threshold outcomes to the metrics they belong to.
    pub fn with_thresholds(mut self, results: Option<&ThresholdResults>) -> Self {
        for result in results.iter().flat_map(|r| &r.results) {
            let name = MetricSelector::canonical_name(&result.metric);
            if let Some(metric) = self.metrics.get_mut(&name) {
                metric.thresholds.get_or_insert_default().insert(
                    result.expression.clone(),
                    SummaryThreshold { ok: result.passed },
                );
            }
        }
        self
    }
}

/// Format a k6-style end-of-test summary.
///
/// Matches k6 output format:
/// ```text
///      checks.........................: 98.00% ✓ 980  ✗ 20
///      data_received..................: 1.2 MB 120 kB/s
///      http_req_duration..............: avg=150ms min=10ms med=120ms max=2.5s p(90)=350ms p(95)=800ms
///      iterations.....................: 500    50/s
/// ```
pub fn format_summary(
    snapshot: &MetricsSnapshot,
    _duration: Duration,
    thresholds: Option<&ThresholdResults>,
) -> String {
    let mut out = String::new();
    let threshold_map = build_threshold_map(thresholds);

    // Checks (rate metrics named "checks")
    for (name, rate, passes, total) in &snapshot.rates {
        if name == "checks" {
            let pct = rate * 100.0;
            let fails = total - passes;
            let mark = threshold_mark(&threshold_map, name);
            out.push_str(&format!(
                "     {name}{dots} {pct:.2}% ✓ {passes:<6} ✗ {fails}{mark}\n",
                dots = dots(name, 33),
            ));
        }
    }
    if snapshot.rates.iter().any(|(n, _, _, _)| n == "checks") {
        out.push('\n');
    }

    // Data metrics
    for (name, value, rate) in &snapshot.counters {
        if name == "data_received" || name == "data_sent" {
            let mark = threshold_mark(&threshold_map, name);
            out.push_str(&format!(
                "     {name}{dots} {val} {rate_str}/s{mark}\n",
                dots = dots(name, 33),
                val = format_data(*value as u64),
                rate_str = format_data(*rate as u64),
            ));
        }
    }

    // HTTP metrics (trends)
    let http_order = [
        "http_req_blocked",
        "http_req_connecting",
        "http_req_duration",
        "http_req_failed",
        "http_req_receiving",
        "http_req_sending",
        "http_req_tls_handshaking",
        "http_req_waiting",
    ];

    for metric_name in &http_order {
        // Check if it's a trend
        if let Some((_, stats)) = snapshot.trends.iter().find(|(n, _)| n == *metric_name) {
            let mark = threshold_mark(&threshold_map, metric_name);
            out.push_str(&format!(
                "     {metric_name}{dots} avg={avg} min={min} med={med} max={max} p(90)={p90} p(95)={p95}{mark}\n",
                dots = dots(metric_name, 33),
                avg = format_ms(stats.avg),
                min = format_ms(stats.min),
                med = format_ms(stats.med),
                max = format_ms(stats.max),
                p90 = format_ms(stats.p90),
                p95 = format_ms(stats.p95),
            ));
        }
        // Check if it's a rate (http_req_failed)
        if let Some((_, rate, passes, total)) =
            snapshot.rates.iter().find(|(n, _, _, _)| n == *metric_name)
        {
            let pct = rate * 100.0;
            let fails = total - passes;
            let mark = threshold_mark(&threshold_map, metric_name);
            out.push_str(&format!(
                "     {metric_name}{dots} {pct:.2}% ✓ {passes:<6} ✗ {fails}{mark}\n",
                dots = dots(metric_name, 33),
            ));
        }
    }

    // http_reqs counter
    if let Some((_, value, rate)) = snapshot.counters.iter().find(|(n, _, _)| n == "http_reqs") {
        let mark = threshold_mark(&threshold_map, "http_reqs");
        out.push_str(&format!(
            "     http_reqs{dots} {value:<7} {rate:.6}/s{mark}\n",
            dots = dots("http_reqs", 33),
            value = format_number(*value),
        ));
    }

    // Iteration metrics
    if let Some((_, stats)) = snapshot
        .trends
        .iter()
        .find(|(n, _)| n == "iteration_duration")
    {
        let mark = threshold_mark(&threshold_map, "iteration_duration");
        out.push_str(&format!(
            "     iteration_duration{dots} avg={avg} min={min} med={med} max={max} p(90)={p90} p(95)={p95}{mark}\n",
            dots = dots("iteration_duration", 33),
            avg = format_ms(stats.avg),
            min = format_ms(stats.min),
            med = format_ms(stats.med),
            max = format_ms(stats.max),
            p90 = format_ms(stats.p90),
            p95 = format_ms(stats.p95),
        ));
    }

    if let Some((_, value, rate)) = snapshot.counters.iter().find(|(n, _, _)| n == "iterations") {
        let mark = threshold_mark(&threshold_map, "iterations");
        out.push_str(&format!(
            "     iterations{dots} {value:<7} {rate:.6}/s{mark}\n",
            dots = dots("iterations", 33),
            value = format_number(*value),
        ));
    }

    if let Some((_, value, _)) = snapshot
        .counters
        .iter()
        .find(|(n, _, _)| n == "dropped_iterations")
    {
        if *value > 0.0 {
            out.push_str(&format!(
                "     dropped_iterations{dots} {value}\n",
                dots = dots("dropped_iterations", 33),
            ));
        }
    }

    // VU gauges
    for (name, value, min, max) in &snapshot.gauges {
        out.push_str(&format!(
            "     {name}{dots} {val} min={min_v} max={max_v}\n",
            dots = dots(name, 33),
            val = format_number(*value),
            min_v = format_number(*min),
            max_v = format_number(*max),
        ));
    }

    // Custom metrics (anything not already printed)
    let printed: std::collections::HashSet<&str> = [
        "checks",
        "data_received",
        "data_sent",
        "http_req_blocked",
        "http_req_connecting",
        "http_req_duration",
        "http_req_failed",
        "http_req_receiving",
        "http_req_sending",
        "http_req_tls_handshaking",
        "http_req_waiting",
        "http_reqs",
        "iteration_duration",
        "iterations",
        "dropped_iterations",
        "vus",
        "vus_max",
    ]
    .into_iter()
    .collect();

    for (name, stats) in &snapshot.trends {
        if !printed.contains(name.as_str()) {
            let mark = threshold_mark(&threshold_map, name);
            out.push_str(&format!(
                "     {name}{dots} avg={avg} min={min} med={med} max={max} p(90)={p90} p(95)={p95}{mark}\n",
                dots = dots(name, 33),
                avg = format_ms(stats.avg),
                min = format_ms(stats.min),
                med = format_ms(stats.med),
                max = format_ms(stats.max),
                p90 = format_ms(stats.p90),
                p95 = format_ms(stats.p95),
            ));
        }
    }

    for (name, rate, passes, total) in &snapshot.rates {
        if !printed.contains(name.as_str()) {
            let pct = rate * 100.0;
            let fails = total - passes;
            let mark = threshold_mark(&threshold_map, name);
            out.push_str(&format!(
                "     {name}{dots} {pct:.2}% ✓ {passes:<6} ✗ {fails}{mark}\n",
                dots = dots(name, 33),
            ));
        }
    }

    for (name, value, rate) in &snapshot.counters {
        if !printed.contains(name.as_str()) {
            let mark = threshold_mark(&threshold_map, name);
            out.push_str(&format!(
                "     {name}{dots} {value:<7} {rate:.6}/s{mark}\n",
                dots = dots(name, 33),
                value = format_number(*value),
            ));
        }
    }

    out
}

fn dots(name: &str, total_width: usize) -> String {
    let name_len = name.len();
    if name_len >= total_width {
        return ".: ".to_string();
    }
    let dot_count = total_width - name_len;
    format!("{:.<width$}: ", "", width = dot_count)
}

/// Up to six decimals, which hides the rounding errors of sums like 0.1 + 0.2.
fn format_number(value: f64) -> String {
    let text = format!("{value:.6}");
    match text.trim_end_matches('0').trim_end_matches('.') {
        "-0" => "0".into(),
        text if value.is_finite() => text.into(),
        _ => value.to_string(),
    }
}

fn format_ms(ms: f64) -> String {
    let magnitude = ms.abs();
    if magnitude > 0.0 && magnitude < 0.001 {
        format!("{}ns", format_number(ms * 1e6))
    } else if magnitude < 1.0 {
        format!("{:.0}µs", ms * 1000.0)
    } else if magnitude < 1000.0 {
        format!("{:.2}ms", ms)
    } else {
        format!("{:.2}s", ms / 1000.0)
    }
}

fn format_data(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} kB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn build_threshold_map(thresholds: Option<&ThresholdResults>) -> HashMap<String, bool> {
    let mut map = HashMap::new();
    if let Some(results) = thresholds {
        for r in &results.results {
            let entry = map
                .entry(MetricSelector::canonical_name(&r.metric))
                .or_insert(true);
            if !r.passed {
                *entry = false;
            }
        }
    }
    map
}

fn threshold_mark(map: &HashMap<String, bool>, metric: &str) -> &'static str {
    match map.get(metric) {
        Some(true) => " ✓",
        Some(false) => " ✗",
        None => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::TrendStats;

    #[test]
    fn format_ms_ranges() {
        assert_eq!(format_ms(0.5), "500µs");
        assert_eq!(format_ms(150.0), "150.00ms");
        assert_eq!(format_ms(2500.0), "2.50s");
    }

    #[test]
    fn small_negative_and_fractional_values_stay_readable() {
        assert_eq!(format_ms(0.0), "0µs");
        assert_eq!(format_ms(0.0005), "500ns");
        assert_eq!(format_ms(-3.0), "-3.00ms");
        assert_eq!(format_number(0.1 + 0.2), "0.3");
        assert_eq!(format_number(-2.5), "-2.5");
        assert_eq!(format_number(1_000_000.0), "1000000");
        assert_eq!(format_number(f64::INFINITY), "inf");
    }

    #[test]
    fn format_data_ranges() {
        assert_eq!(format_data(512), "512 B");
        assert_eq!(format_data(1536), "1.5 kB");
        assert_eq!(format_data(1_572_864), "1.5 MB");
    }

    #[test]
    fn dots_padding() {
        let d = dots("vus", 33);
        assert!(d.contains(".."));
        assert!(d.ends_with(": "));
    }

    #[test]
    fn summary_contains_key_metrics() {
        let snapshot = MetricsSnapshot {
            trend_histograms: std::collections::HashMap::new(),
            rate_names: Default::default(),
            group_tree: GroupSnapshot::default(),
            tagged: Default::default(),
            counters: vec![
                ("http_reqs".to_string(), 100.0, 10.0),
                ("iterations".to_string(), 50.0, 5.0),
                ("data_received".to_string(), 1_048_576.0, 104857.0),
            ],
            gauges: vec![("vus".to_string(), 10.0, 1.0, 10.0)],
            rates: vec![
                ("checks".to_string(), 0.95, 95, 100),
                ("http_req_failed".to_string(), 0.02, 2, 100),
            ],
            trends: vec![(
                "http_req_duration".to_string(),
                TrendStats {
                    p99: 0.0,
                    avg: 150.0,
                    min: 10.0,
                    med: 120.0,
                    max: 2500.0,
                    p90: 350.0,
                    p95: 800.0,
                    count: 100,
                },
            )],
        };

        let output = format_summary(&snapshot, Duration::from_secs(10), None);

        assert!(output.contains("checks"), "missing checks line");
        assert!(output.contains("95.00%"), "missing check rate");
        assert!(output.contains("http_req_duration"), "missing duration");
        assert!(output.contains("avg=150.00ms"), "missing avg");
        assert!(output.contains("p(95)=800.00ms"), "missing p95");
        assert!(output.contains("http_reqs"), "missing http_reqs");
        assert!(output.contains("data_received"), "missing data_received");
    }

    #[test]
    fn summary_with_thresholds() {
        let snapshot = MetricsSnapshot {
            trend_histograms: std::collections::HashMap::new(),
            rate_names: Default::default(),
            group_tree: GroupSnapshot::default(),
            tagged: Default::default(),
            counters: vec![("http_reqs".to_string(), 100.0, 10.0)],
            gauges: vec![],
            rates: vec![("http_req_failed".to_string(), 0.02, 2, 100)],
            trends: vec![(
                "http_req_duration".to_string(),
                TrendStats {
                    p99: 0.0,
                    avg: 150.0,
                    min: 10.0,
                    med: 120.0,
                    max: 2500.0,
                    p90: 350.0,
                    p95: 800.0,
                    count: 100,
                },
            )],
        };

        let thresholds = ThresholdResults {
            results: vec![
                crate::thresholds::ThresholdResult {
                    metric: "http_req_duration".to_string(),
                    expression: "p(95)<2000".to_string(),
                    passed: true,
                    actual_value: 800.0,
                },
                crate::thresholds::ThresholdResult {
                    metric: "http_req_failed".to_string(),
                    expression: "rate<0.01".to_string(),
                    passed: false,
                    actual_value: 0.02,
                },
            ],
        };

        let output = format_summary(&snapshot, Duration::from_secs(10), Some(&thresholds));

        assert!(output.contains("http_req_duration") && output.contains("✓"));
        assert!(output.contains("http_req_failed") && output.contains("✗"));
    }

    #[test]
    fn summary_reports_declared_submetrics_and_no_others() {
        use crate::metrics::MetricsRegistry;
        // Thresholds may list tags in any order; reports use the canonical one.
        let reg = MetricsRegistry::with_series(["http_reqs{status:200,name:get}"], 100);
        let tags = [("method", "GET"), ("name", "get"), ("status", "200")]
            .map(|(k, v)| (k.to_string(), v.to_string()));
        for _ in 0..100 {
            reg.counter_add_tagged("http_reqs", 1.0, &tags);
        }
        let summary = build_summary_data(
            &reg.snapshot_with_tagged_series(1.0),
            Duration::from_secs(1),
        );
        let mut names: Vec<_> = summary.metrics.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(names, ["http_reqs", "http_reqs{name:get,status:200}"]);
        for metric in summary.metrics.values() {
            assert_eq!(metric.values["count"], 100.0);
        }
    }

    #[test]
    fn build_summary_data_includes_p99_for_trends() {
        // P0.3 regression: --summary-export JSON must carry p(99) so the
        // conformance harness can diff that percentile against upstream.
        // Before this change, only p(90) and p(95) were exported and any
        // tool reading the JSON had no view into the right-tail latency.
        use crate::metrics::MetricsRegistry;
        let reg = MetricsRegistry::new();
        for i in 1..=1000 {
            reg.trend_add("http_req_duration", i as f64);
        }
        let snapshot = reg.snapshot(1.0);
        let summary = build_summary_data(&snapshot, Duration::from_secs(1));
        let trend = summary
            .metrics
            .get("http_req_duration")
            .expect("trend metric present in summary");
        assert!(
            trend.values.contains_key("p(99)"),
            "p(99) key must be exported"
        );
        let p99 = trend.values["p(99)"];
        assert!(
            (p99 - 990.0).abs() < 5.0,
            "p(99) ~= 990 for 1..1000, got {p99}"
        );
        // Companion: p(95) still present (don't accidentally drop existing keys).
        assert!(trend.values.contains_key("p(95)"));
        assert!(trend.values.contains_key("count"));
    }

    #[test]
    fn root_group_carries_per_check_counts_under_correct_paths() {
        // CG-1 regression: per-check pass/fail counts must land in the
        // root_group tree at the path indicated by their group_path.
        //   - "" (root) → root_group.checks[NAME]
        //   - "::api" → root_group.groups["api"].checks[NAME]
        //   - "::api::v2" → root_group.groups["api"].groups["v2"].checks[NAME]
        // Each new node has its `id` = md5(path) so the conformance harness
        // can diff identity without re-deriving paths from names.
        use crate::metrics::MetricsRegistry;
        let reg = MetricsRegistry::new();
        reg.check_add("", "is healthy", true);
        reg.check_add("", "is healthy", false);
        reg.check_add("::api", "v1 ok", true);
        reg.check_add("::api::v2", "post ok", true);
        reg.check_add("::api::v2", "post ok", true);
        reg.check_add("::api::v2", "post ok", false);

        let snap = reg.snapshot(1.0);
        let summary = build_summary_data(&snap, Duration::from_secs(1));

        // Root-level check.
        let root_chk = summary
            .root_group
            .checks
            .get("is healthy")
            .expect("root-level check present");
        assert_eq!(root_chk.passes, 1);
        assert_eq!(root_chk.fails, 1);
        assert_eq!(root_chk.path, "::is healthy");
        assert_eq!(root_chk.id, md5_hex("::is healthy"));

        // Nested under ::api.
        let api = summary
            .root_group
            .groups
            .get("api")
            .expect("api subgroup present");
        assert_eq!(api.path, "::api");
        assert_eq!(api.id, md5_hex("::api"));
        let v1 = api.checks.get("v1 ok").expect("v1 ok check present");
        assert_eq!(v1.passes, 1);
        assert_eq!(v1.fails, 0);

        // Nested under ::api::v2.
        let v2 = api.groups.get("v2").expect("v2 subgroup present");
        assert_eq!(v2.path, "::api::v2");
        let post = v2.checks.get("post ok").expect("post ok check present");
        assert_eq!(post.passes, 2);
        assert_eq!(post.fails, 1);
        assert_eq!(post.path, "::api::v2::post ok");

        // Schema invariant: every group node always carries groups{}
        // and checks{} maps. A consumer that grew up expecting them not to
        // exist would misread the JSON — we're declaring them always present.
        assert!(summary.root_group.groups.contains_key("api"));
        let leaf = api.groups.get("v2").unwrap();
        // v2 has no further subgroups; the map exists and is empty.
        assert!(leaf.groups.is_empty());
    }

    #[test]
    fn root_group_materializes_group_only_paths() {
        // CG-1 follow-up regression: `group('x', fn)` with no check inside
        // must still appear in `root_group.groups["x"]` (empty checks{} +
        // groups{} maps). Without this, the upstream-shape schema would be
        // structurally wrong for group-only scripts.
        use crate::metrics::MetricsRegistry;
        let reg = MetricsRegistry::new();
        // Two paths registered but no checks recorded.
        reg.group_register("::outer");
        reg.group_register("::outer::inner");
        // Plus one path that DOES have a check inside, to confirm both
        // sources of group materialization compose correctly.
        reg.group_register("::api");
        reg.check_add("::api", "ok", true);

        let snap = reg.snapshot(1.0);
        let summary = build_summary_data(&snap, Duration::from_secs(1));

        // Empty group nodes present.
        let outer = summary
            .root_group
            .groups
            .get("outer")
            .expect("outer group materialized from group_register, even with no checks");
        assert_eq!(outer.path, "::outer");
        assert_eq!(outer.id, md5_hex("::outer"));
        assert!(outer.checks.is_empty(), "outer has no checks recorded");

        let inner = outer
            .groups
            .get("inner")
            .expect("nested inner group also materialized");
        assert_eq!(inner.path, "::outer::inner");
        assert!(inner.checks.is_empty());
        assert!(inner.groups.is_empty());

        // Group with a check inside still works.
        let api = summary
            .root_group
            .groups
            .get("api")
            .expect("api group present");
        assert!(api.checks.contains_key("ok"));
    }

    /// Mirrors upstream `internal/metrics/engine/engine.go:147-153`, which always
    /// registers the `:true` submetric, and only that one.
    #[test]
    fn summary_always_includes_expected_response_true() {
        let reg = crate::metrics::MetricsRegistry::new();
        for expected in ["true", "false"] {
            reg.trend_add_tagged(
                "http_req_duration",
                5.0,
                &[("expected_response".to_string(), expected.to_string())],
            );
        }
        let summary = build_summary_data(&reg.snapshot(1.0), Duration::from_secs(1));
        let count = |name: &str| summary.metrics.get(name).map(|m| m.values["count"]);
        assert_eq!(count("http_req_duration"), Some(2.0));
        assert_eq!(
            count("http_req_duration{expected_response:true}"),
            Some(1.0)
        );
        assert_eq!(count("http_req_duration{expected_response:false}"), None);
    }

    #[test]
    fn summary_shows_custom_metrics() {
        let snapshot = MetricsSnapshot {
            trend_histograms: std::collections::HashMap::new(),
            rate_names: Default::default(),
            group_tree: GroupSnapshot::default(),
            tagged: Default::default(),
            counters: vec![],
            gauges: vec![],
            rates: vec![("my_custom_rate".to_string(), 0.75, 75, 100)],
            trends: vec![(
                "my_custom_trend".to_string(),
                TrendStats {
                    p99: 0.0,
                    avg: 42.0,
                    min: 1.0,
                    med: 40.0,
                    max: 100.0,
                    p90: 80.0,
                    p95: 90.0,
                    count: 100,
                },
            )],
        };

        let output = format_summary(&snapshot, Duration::from_secs(10), None);
        assert!(output.contains("my_custom_trend"), "missing custom trend");
        assert!(output.contains("my_custom_rate"), "missing custom rate");
    }
}
