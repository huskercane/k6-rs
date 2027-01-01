use std::collections::HashMap;
use std::time::{Duration, Instant};

use crate::go_float;
use crate::metrics::MetricsSnapshot;
use crate::output::event_stream::MetricKind;
use crate::selector::MetricSelector;

/// CG-4: a single threshold's configuration, parsed from either the legacy
/// string form (`'p(95)<2000'`) or the object form
/// (`{ threshold: 'p(95)<2000', abortOnFail: true, delayAbortEval: '500ms' }`).
/// `abort_on_fail` + `delay_abort_eval` together gate the periodic
/// evaluator's decision to cancel the run mid-flight.
#[derive(Debug, Clone, PartialEq)]
pub struct Threshold {
    pub expression: String,
    pub abort_on_fail: bool,
    /// Grace period — the threshold must be continuously failing for at
    /// least this long before `abort_on_fail` actually triggers cancel.
    /// Matches upstream's `delayAbortEval`. Default is zero (immediate).
    pub delay_abort_eval: Duration,
}

impl Threshold {
    /// Construct from the legacy string form. `abort_on_fail = false`,
    /// `delay_abort_eval = 0`.
    pub fn from_expression(expression: impl Into<String>) -> Self {
        Self {
            expression: expression.into(),
            abort_on_fail: false,
            delay_abort_eval: Duration::ZERO,
        }
    }
}

/// CG-4: per-threshold lifetime state, tracked across periodic
/// evaluations. `failing_since` is the wall-clock instant at which the
/// threshold first observed a failing evaluation; it clears the moment
/// the threshold passes again, so the grace period only fires after
/// CONTINUOUS failure.
///
/// NOT serialized: keeping this internal avoids creating a conformance
/// asymmetry with upstream, whose `--summary-export` only emits the
/// final pass/fail. If/when a real consumer needs the timeline we can
/// surface it via a separate API.
#[derive(Debug, Default, Clone)]
pub struct ThresholdState {
    pub last_failed: bool,
    pub failing_since: Option<Instant>,
}

/// CG-4: outcome of one periodic update_states tick. The evaluator
/// computes this for ALL thresholds before reporting it back — the
/// caller never sees a half-updated state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickDecision {
    /// No abort-on-fail threshold has crossed its grace window. Run continues.
    Continue,
    /// At least one abort-on-fail threshold has been failing for at
    /// least its `delay_abort_eval`. Caller should cancel the run.
    Abort,
}

/// Result of evaluating all thresholds.
#[derive(Debug)]
pub struct ThresholdResults {
    pub results: Vec<ThresholdResult>,
}

/// Result of a single threshold evaluation.
#[derive(Debug)]
pub struct ThresholdResult {
    pub metric: String,
    pub expression: String,
    pub passed: bool,
    pub actual_value: f64,
}

impl ThresholdResults {
    pub fn all_passed(&self) -> bool {
        self.results.iter().all(|r| r.passed)
    }
}

/// A parsed threshold condition.
#[derive(Debug, Clone)]
struct ThresholdCondition {
    stat: ThresholdStat,
    op: ThresholdOp,
    value: f64,
}

#[derive(Debug, Clone)]
enum ThresholdStat {
    /// Counter value
    Count,
    /// Counter rate per second
    Rate,
    /// Trend: avg, min, max, med
    Avg,
    Min,
    Max,
    Med,
    /// Trend percentile: p(90), p(95), p(99)
    Percentile(f64),
    /// Rate metric: the pass rate (0.0 to 1.0)
    Value,
}

#[derive(Debug, Clone)]
enum ThresholdOp {
    Lt,
    Lte,
    Gt,
    Gte,
    Eq,
    Neq,
}

/// A threshold that can never be evaluated. k6 exits 104 before the run for these.
#[derive(Debug)]
pub struct InvalidThreshold(pub String);

impl std::fmt::Display for InvalidThreshold {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid threshold: {}", self.0)
    }
}

impl std::error::Error for InvalidThreshold {}

/// Check that each threshold names a metric in `kinds` and has an expression that the
/// metric's type supports. Otherwise it would evaluate as 0, and might pass.
pub fn validate(
    thresholds: &HashMap<String, Vec<Threshold>>,
    kinds: &HashMap<String, MetricKind>,
) -> Result<(), InvalidThreshold> {
    let mut metrics: Vec<_> = thresholds.iter().collect();
    metrics.sort_by_key(|(metric, _)| *metric);
    for (metric, conditions) in metrics {
        // Look the name up as written. The selector parser ignores spaces around it.
        let name = metric.split('{').next().unwrap_or(metric);
        let Some(kind) = kinds.get(name) else {
            return Err(InvalidThreshold(format!("no metric named {name:?}")));
        };
        MetricSelector::parse(metric)
            .map_err(|error| InvalidThreshold(format!("{metric:?}: {error}")))?;
        // The parser ignores spaces after the braces. k6 does not.
        if metric.contains('{') && !metric.ends_with('}') {
            return Err(InvalidThreshold(format!("{metric:?} must end with '}}'")));
        }
        if has_empty_tag(metric) {
            return Err(InvalidThreshold(format!(
                "{metric:?}: a tag needs a name and a value, and an empty value needs quotes"
            )));
        }
        for Threshold { expression, .. } in conditions {
            let Some(condition) = parse_condition(expression) else {
                return Err(InvalidThreshold(format!(
                    "{expression:?} on {metric:?}: expected an aggregation method, an \
                     operator and a number, such as {:?}",
                    example(*kind)
                )));
            };
            if !condition.stat.applies_to(*kind) {
                return Err(InvalidThreshold(format!(
                    "{expression:?} on {metric:?}: a {} metric supports {}",
                    kind.as_str(),
                    supported(*kind)
                )));
            }
        }
    }
    Ok(())
}

/// Whether a selector that parses has no tags in its braces, or a value with nothing
/// after the colon. The parser allows both, because it also reads the names of stored
/// series, which have no quotes around an empty value.
fn has_empty_tag(metric: &str) -> bool {
    let Some((_, tags)) = metric.split_once('{') else {
        return false;
    };
    tags.strip_suffix('}')
        .unwrap_or(tags)
        .split(',')
        .any(|tag| {
            tag.split_once(':')
                .is_none_or(|(_, value)| value.is_empty())
        })
}

fn supported(kind: MetricKind) -> &'static str {
    match kind {
        MetricKind::Counter => "count and rate",
        MetricKind::Gauge => "value",
        MetricKind::Rate => "rate",
        MetricKind::Trend => "avg, min, max, med and p(N)",
    }
}

fn example(kind: MetricKind) -> &'static str {
    match kind {
        MetricKind::Counter => "count<100",
        MetricKind::Gauge => "value<100",
        MetricKind::Rate => "rate<0.01",
        MetricKind::Trend => "p(95)<200",
    }
}

impl ThresholdStat {
    fn applies_to(&self, kind: MetricKind) -> bool {
        use ThresholdStat::*;
        match kind {
            MetricKind::Counter => matches!(self, Count | Rate),
            MetricKind::Gauge => matches!(self, Value),
            MetricKind::Rate => matches!(self, Rate),
            MetricKind::Trend => matches!(self, Avg | Min | Max | Med | Percentile(_)),
        }
    }
}

/// Evaluate all thresholds against a metrics snapshot.
///
/// `thresholds` maps metric name → list of `Threshold` configs. The
/// returned `ThresholdResults` carries one entry per (metric, expression)
/// pair, sorted by metric name for deterministic order.
pub fn evaluate(
    thresholds: &HashMap<String, Vec<Threshold>>,
    snapshot: &MetricsSnapshot,
) -> ThresholdResults {
    let mut results = Vec::new();

    for (metric, conditions) in thresholds {
        for t in conditions {
            results.push(evaluate_one(metric, &t.expression, snapshot).0);
        }
    }

    results.sort_by(|a, b| a.metric.cmp(&b.metric));

    ThresholdResults { results }
}

/// CG-4: one tick of the periodic threshold evaluator. Updates `states`
/// in place AND returns a `TickDecision` indicating whether at least one
/// `abort_on_fail` threshold has been failing long enough to trigger
/// cancel.
///
/// Two phases, deterministic order:
///   1. Update every threshold's `(last_failed, failing_since)` from the
///      snapshot. No early-exit — every threshold sees the same snapshot.
///   2. Decide cancel by scanning the now-updated states. The decision
///      is independent of map iteration order.
///
/// Caller is responsible for keeping `states` in lockstep with
/// `thresholds`: the same (metric, expression) key shape across ticks.
/// The map key is `format!("{metric}::{expression}")` — colon-separated
/// to avoid colliding with metric names that contain other punctuation.
pub fn update_states(
    thresholds: &HashMap<String, Vec<Threshold>>,
    snapshot: &MetricsSnapshot,
    states: &mut HashMap<String, ThresholdState>,
    now: Instant,
) -> TickDecision {
    // Phase 1: update every state from the same snapshot.
    for (metric, configs) in thresholds {
        for t in configs {
            let (result, observed) = evaluate_one(metric, &t.expression, snapshot);
            let key = state_key(metric, &t.expression);
            let state = states.entry(key).or_default();
            // As in k6, a metric cannot fail the run before its first sample.
            state.last_failed = observed && !result.passed;
            if state.last_failed {
                if state.failing_since.is_none() {
                    state.failing_since = Some(now);
                }
            } else {
                state.failing_since = None;
            }
        }
    }

    // Phase 2: decide cancel. Scan AFTER all updates so the decision
    // doesn't depend on map iteration order or short-circuit on the
    // first failing threshold seen.
    let mut should_abort = false;
    for (metric, configs) in thresholds {
        for t in configs {
            if !t.abort_on_fail {
                continue;
            }
            let key = state_key(metric, &t.expression);
            let Some(state) = states.get(&key) else {
                continue;
            };
            let Some(failing_since) = state.failing_since else {
                continue;
            };
            if now.saturating_duration_since(failing_since) >= t.delay_abort_eval {
                should_abort = true;
                // No early break — keep scanning so downstream telemetry /
                // logging can observe every threshold that would have
                // triggered abort, not just the first one.
            }
        }
    }
    if should_abort {
        TickDecision::Abort
    } else {
        TickDecision::Continue
    }
}

fn state_key(metric: &str, expression: &str) -> String {
    format!("{metric}::{expression}")
}

/// Also returns whether the metric has samples. The final evaluation takes one without
/// samples as 0, except that a `Rate` has no value and passes.
fn evaluate_one(metric: &str, expr: &str, snapshot: &MetricsSnapshot) -> (ThresholdResult, bool) {
    let parsed = match parse_condition(expr) {
        Some(c) => c,
        None => {
            let result = ThresholdResult {
                metric: metric.to_string(),
                expression: expr.to_string(),
                passed: false,
                actual_value: 0.0,
            };
            return (result, true);
        }
    };

    let observed = resolve_stat(metric, &parsed.stat, snapshot);
    let actual = observed.unwrap_or(0.0);
    let passed = observed.is_none() && is_rate(metric, snapshot)
        || compare(actual, &parsed.op, parsed.value);

    let result = ThresholdResult {
        metric: metric.to_string(),
        expression: expr.to_string(),
        passed,
        actual_value: actual,
    };
    (result, observed.is_some())
}

fn is_rate(metric: &str, snapshot: &MetricsSnapshot) -> bool {
    let name = metric.split('{').next().unwrap_or(metric).trim();
    snapshot.rate_names.contains(name)
}

/// `None` if no sample matches.
fn resolve_stat(metric: &str, stat: &ThresholdStat, snapshot: &MetricsSnapshot) -> Option<f64> {
    // Snapshots name series canonically. Do not parse those names again, nor compare
    // `metric` as written: canonical names have no quotes, so `m{a:" b "}` is stored as
    // `m{a: b }`, which as a threshold key means `m{a:b}`.
    let metric = &MetricSelector::canonical_name(metric);

    // The registry aggregates a series for every threshold key, so exactly one
    // entry answers. Entries overlap (`m` contains `m{a:1}`): never add them up.

    // Check if it's a trend metric.
    if let Some((stored_name, stats)) = snapshot.trends.iter().find(|(n, _)| n == metric) {
        return Some(match stat {
            ThresholdStat::Avg => stats.avg,
            ThresholdStat::Min => stats.min,
            ThresholdStat::Max => stats.max,
            ThresholdStat::Med => stats.med,
            ThresholdStat::Percentile(p) => {
                // Real arbitrary-percentile lookup against the snapshot's
                // cloned histogram. Falls back to the fixed snapshot
                // stats only when the histogram is missing (e.g. legacy
                // tests constructing TrendStats by hand without a backing
                // registry); in production every trend has a histogram.
                if let Some(v) = crate::metrics::snapshot_percentile_ms(snapshot, stored_name, *p) {
                    return Some(v);
                }
                if (*p - 90.0).abs() < 0.5 {
                    stats.p90
                } else if (*p - 95.0).abs() < 0.5 {
                    stats.p95
                } else if (*p - 99.0).abs() < 0.5 {
                    stats.p99
                } else {
                    stats.p95
                }
            }
            ThresholdStat::Count => stats.count as f64,
            ThresholdStat::Value => stats.avg, // fallback
            _ => stats.avg,
        });
    }

    // Check counter metrics
    if let Some((_, value, rate)) = snapshot.counters.iter().find(|(n, _, _)| n == metric) {
        return Some(match stat {
            ThresholdStat::Count | ThresholdStat::Value => *value,
            ThresholdStat::Rate => *rate,
            _ => *value,
        });
    }

    // Check rate metrics (like http_req_failed, checks)
    if let Some((_, rate, _passes, total)) = snapshot.rates.iter().find(|(n, _, _, _)| n == metric)
    {
        return Some(match stat {
            ThresholdStat::Rate | ThresholdStat::Value => *rate,
            ThresholdStat::Count => *total as f64,
            _ => *rate,
        });
    }

    // Check gauge metrics
    if let Some((_, value, min, max)) = snapshot.gauges.iter().find(|(n, _, _, _)| n == metric) {
        return Some(match stat {
            ThresholdStat::Min => *min,
            ThresholdStat::Max => *max,
            ThresholdStat::Value => *value,
            _ => *value,
        });
    }

    None
}

fn compare(actual: f64, op: &ThresholdOp, expected: f64) -> bool {
    match op {
        ThresholdOp::Lt => actual < expected,
        ThresholdOp::Lte => actual <= expected,
        ThresholdOp::Gt => actual > expected,
        ThresholdOp::Gte => actual >= expected,
        ThresholdOp::Eq => actual == expected,
        ThresholdOp::Neq => actual != expected,
    }
}

/// Parse a threshold expression like "p(95)<2000", "rate<0.01", "avg<500".
fn parse_condition(expr: &str) -> Option<ThresholdCondition> {
    let expr = expr.trim();

    // Find the operator position
    let (stat_str, op, value_str) = parse_op(expr)?;

    let stat = parse_stat(stat_str.trim())?;
    let value = go_float::parse(value_str.trim())?;

    Some(ThresholdCondition { stat, op, value })
}

fn parse_op(expr: &str) -> Option<(&str, ThresholdOp, &str)> {
    // Order matters: check two-char ops first
    for (pattern, op) in [
        ("===", ThresholdOp::Eq),
        ("<=", ThresholdOp::Lte),
        (">=", ThresholdOp::Gte),
        ("!=", ThresholdOp::Neq),
        ("==", ThresholdOp::Eq),
        ("<", ThresholdOp::Lt),
        (">", ThresholdOp::Gt),
    ] {
        if let Some(pos) = expr.find(pattern) {
            let left = &expr[..pos];
            let right = &expr[pos + pattern.len()..];
            return Some((left, op, right));
        }
    }
    None
}

fn parse_stat(s: &str) -> Option<ThresholdStat> {
    let s = s.trim();
    match s {
        "avg" => Some(ThresholdStat::Avg),
        "min" => Some(ThresholdStat::Min),
        "max" => Some(ThresholdStat::Max),
        "med" => Some(ThresholdStat::Med),
        "count" => Some(ThresholdStat::Count),
        "rate" => Some(ThresholdStat::Rate),
        "value" => Some(ThresholdStat::Value),
        _ if s.starts_with("p(") && s.ends_with(')') => {
            let inner = &s[2..s.len() - 1];
            let p = go_float::parse(inner)?;
            (0.0..=100.0)
                .contains(&p)
                .then_some(ThresholdStat::Percentile(p))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::TrendStats;

    fn sample_snapshot() -> MetricsSnapshot {
        MetricsSnapshot {
            trend_histograms: std::collections::HashMap::new(),
            rate_names: Default::default(),
            group_tree: crate::metrics::GroupSnapshot::default(),
            tagged: Default::default(),
            counters: vec![
                ("http_reqs".to_string(), 1000.0, 100.0),
                ("iterations".to_string(), 500.0, 50.0),
            ],
            gauges: vec![("vus".to_string(), 10.0, 1.0, 10.0)],
            rates: vec![
                ("checks".to_string(), 0.98, 980, 1000),
                ("http_req_failed".to_string(), 0.005, 5, 1000),
            ],
            trends: vec![
                (
                    "http_req_duration".to_string(),
                    TrendStats {
                        p99: 0.0,
                        avg: 150.0,
                        min: 10.0,
                        med: 120.0,
                        max: 2500.0,
                        p90: 350.0,
                        p95: 800.0,
                        count: 1000,
                    },
                ),
                (
                    "iteration_duration".to_string(),
                    TrendStats {
                        p99: 0.0,
                        avg: 200.0,
                        min: 50.0,
                        med: 180.0,
                        max: 3000.0,
                        p90: 500.0,
                        p95: 1200.0,
                        count: 500,
                    },
                ),
            ],
        }
    }

    #[test]
    fn parse_p95_less_than() {
        let cond = parse_condition("p(95)<2000").unwrap();
        assert!(matches!(cond.stat, ThresholdStat::Percentile(p) if (p - 95.0).abs() < 0.01));
        assert!(matches!(cond.op, ThresholdOp::Lt));
        assert!((cond.value - 2000.0).abs() < 0.01);
    }

    #[test]
    fn parse_rate_less_than() {
        let cond = parse_condition("rate<0.01").unwrap();
        assert!(matches!(cond.stat, ThresholdStat::Rate));
        assert!((cond.value - 0.01).abs() < 0.001);
    }

    #[test]
    fn parse_avg_less_equal() {
        let cond = parse_condition("avg<=500").unwrap();
        assert!(matches!(cond.stat, ThresholdStat::Avg));
        assert!(matches!(cond.op, ThresholdOp::Lte));
    }

    #[test]
    fn parse_count_greater_than() {
        let cond = parse_condition("count>100").unwrap();
        assert!(matches!(cond.stat, ThresholdStat::Count));
        assert!(matches!(cond.op, ThresholdOp::Gt));
    }

    #[test]
    fn parse_strict_equality_like_upstream() {
        // Upstream accepts both `==` and `===` threshold equality operators.
        // They are numerically equivalent here because threshold operands are
        // already parsed as f64.
        let cond = parse_condition("count===20").unwrap();
        assert!(matches!(cond.stat, ThresholdStat::Count));
        assert!(matches!(cond.op, ThresholdOp::Eq));
        assert!((cond.value - 20.0).abs() < 0.01);

        let cond = parse_condition("rate == 0.5").unwrap();
        assert!(matches!(cond.stat, ThresholdStat::Rate));
        assert!(matches!(cond.op, ThresholdOp::Eq));
        assert!((cond.value - 0.5).abs() < 0.01);
    }

    #[test]
    fn parse_invalid_threshold_expressions_fail() {
        // Port of upstream thresholds_parser invalid syntax cases.
        assert!(parse_condition("count!20").is_none());
        assert!(parse_condition("foo>20").is_none());
        assert!(parse_condition("count>abc").is_none());
        assert!(parse_condition("p() < 10").is_none());
        assert!(parse_condition("p(foo)<10").is_none());
        assert!(parse_condition("p(99<10").is_none());
    }

    #[test]
    fn threshold_p95_passes() {
        let snap = sample_snapshot();
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "http_req_duration".to_string(),
            vec![Threshold::from_expression("p(95)<2000")],
        );

        let results = evaluate(&thresholds, &snap);
        assert!(results.all_passed());
        assert_eq!(results.results.len(), 1);
        assert!((results.results[0].actual_value - 800.0).abs() < 1.0);
    }

    #[test]
    fn threshold_p95_fails() {
        let snap = sample_snapshot();
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "http_req_duration".to_string(),
            vec![Threshold::from_expression("p(95)<500")],
        );

        let results = evaluate(&thresholds, &snap);
        assert!(!results.all_passed());
    }

    #[test]
    fn threshold_rate_metric() {
        let snap = sample_snapshot();
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "http_req_failed".to_string(),
            vec![Threshold::from_expression("rate<0.01")],
        );

        let results = evaluate(&thresholds, &snap);
        assert!(results.all_passed());
        assert!((results.results[0].actual_value - 0.005).abs() < 0.001);
    }

    #[test]
    fn threshold_rate_metric_fails() {
        let snap = sample_snapshot();
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "http_req_failed".to_string(),
            vec![Threshold::from_expression("rate<0.001")],
        );

        let results = evaluate(&thresholds, &snap);
        assert!(!results.all_passed());
    }

    #[test]
    fn threshold_checks_rate() {
        let snap = sample_snapshot();
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "checks".to_string(),
            vec![Threshold::from_expression("rate>0.95")],
        );

        let results = evaluate(&thresholds, &snap);
        assert!(results.all_passed());
    }

    #[test]
    fn threshold_counter_count() {
        let snap = sample_snapshot();
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "http_reqs".to_string(),
            vec![Threshold::from_expression("count>500")],
        );

        let results = evaluate(&thresholds, &snap);
        assert!(results.all_passed());
    }

    #[test]
    fn threshold_avg_and_max() {
        let snap = sample_snapshot();
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "http_req_duration".to_string(),
            vec![
                Threshold::from_expression("avg<200"),
                Threshold::from_expression("max<5000"),
            ],
        );

        let results = evaluate(&thresholds, &snap);
        assert!(results.all_passed());
        assert_eq!(results.results.len(), 2);
    }

    #[test]
    fn multiple_thresholds_partial_fail() {
        let snap = sample_snapshot();
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "http_req_duration".to_string(),
            vec![
                Threshold::from_expression("p(95)<2000"),
                Threshold::from_expression("avg<100"),
            ], // avg=150 > 100
        );

        let results = evaluate(&thresholds, &snap);
        assert!(!results.all_passed());

        let passed_count = results.results.iter().filter(|r| r.passed).count();
        assert_eq!(passed_count, 1);
    }

    #[test]
    fn threshold_arbitrary_percentile_against_real_histogram() {
        // P0.2 regression: a threshold like `p(99)<950` must evaluate the
        // ACTUAL p99 from the underlying histogram, not snap to p95. Before
        // this fix, p(99) silently took stats.p95 as a fallback — so a test
        // for "p(99)<X" could pass spuriously when p99 was actually above X
        // (or vice versa) just because p95 happened to be on the right side.
        use crate::metrics::MetricsRegistry;
        let reg = MetricsRegistry::new();
        for i in 1..=1000 {
            reg.trend_add("latency", i as f64);
        }
        let snapshot = reg.snapshot(1.0);

        // p95 ≈ 950, p99 ≈ 990. A threshold of "p(99)<950" must FAIL
        // (because real p99 is ~990) — under the old code it would PASS
        // because p99 fell back to p95 (~950, just under 950).
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "latency".to_string(),
            vec![Threshold::from_expression("p(99)<950")],
        );
        let results = evaluate(&thresholds, &snapshot);
        assert!(
            !results.all_passed(),
            "p(99)<950 must fail when real p99 is ~990; got actual_value={}",
            results.results[0].actual_value
        );
        assert!(
            (results.results[0].actual_value - 990.0).abs() < 5.0,
            "p(99) should be ~990, got {}",
            results.results[0].actual_value
        );

        // Companion: a non-round percentile like p(33) used to silently
        // snap to p95 (~950). Now it should report ~330.
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "latency".to_string(),
            vec![Threshold::from_expression("p(33)<400")],
        );
        let results = evaluate(&thresholds, &snapshot);
        assert!(results.all_passed(), "p(33)<400 should pass; p33 ≈ 330");
        assert!(
            (results.results[0].actual_value - 330.0).abs() < 5.0,
            "p(33) should be ~330, got {}",
            results.results[0].actual_value
        );
    }

    #[test]
    fn threshold_matches_storage_with_different_tag_order() {
        // CG-5 bug fix: threshold key and storage key carrying the same tag
        // set in different orders (or with whitespace) used to silently
        // miss each other — `n == metric` is byte-comparison. With the
        // selector-aware lookup, both canonicalize to `name{a:1,b:2}` and
        // match. Before CG-5 this test would have returned 0.0 (unknown
        // metric falls through to default).
        use crate::metrics::TrendStats;
        let snapshot = MetricsSnapshot {
            trend_histograms: std::collections::HashMap::new(),
            rate_names: Default::default(),
            group_tree: crate::metrics::GroupSnapshot::default(),
            tagged: Default::default(),
            counters: vec![],
            gauges: vec![],
            rates: vec![],
            trends: vec![(
                // Storage keys tags in alphabetical order (matches CG-5
                // canonical form).
                "http_req_duration{a:1,b:2}".to_string(),
                TrendStats {
                    avg: 500.0,
                    min: 10.0,
                    med: 400.0,
                    max: 5000.0,
                    p90: 1000.0,
                    p95: 2000.0,
                    p99: 0.0,
                    count: 1000,
                },
            )],
        };

        // Threshold key carries tags in (b,a) order — different from storage.
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "http_req_duration{b:2,a:1}".to_string(),
            vec![Threshold::from_expression("p(95)<2500")],
        );
        let results = evaluate(&thresholds, &snapshot);
        assert!(
            results.all_passed(),
            "selector-aware match must find the stored metric despite tag order"
        );
        assert!(
            (results.results[0].actual_value - 2000.0).abs() < 1.0,
            "actual value should come from the stored submetric, got {}",
            results.results[0].actual_value
        );

        // Companion: same threshold but with extra whitespace around
        // separators. Canonical normalization strips it; lookup still
        // succeeds.
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "http_req_duration{ b : 2 , a : 1 }".to_string(),
            vec![Threshold::from_expression("p(95)<2500")],
        );
        let results = evaluate(&thresholds, &snapshot);
        assert!(results.all_passed(), "whitespace tolerance must work too");
    }

    /// An untagged threshold used to add the metric's total to its tagged
    /// series, which doubled every count and per-second rate.
    #[test]
    fn overlapping_series_are_not_added_up() {
        use crate::metrics::MetricsRegistry;
        let thresholds: HashMap<_, _> = [
            ("name", "count==8"),
            ("name", "rate==4"),
            ("name{a:1}", "count==7"),
            ("name{b:2, a:1}", "count==3"),
            ("name{c:3}", "count==0"),
        ]
        .into_iter()
        .fold(HashMap::new(), |mut map, (metric, expression)| {
            map.entry(metric.to_string())
                .or_insert_with(Vec::new)
                .push(Threshold::from_expression(expression));
            map
        });
        // The result must not depend on whether an output wants tagged series.
        for tagged_series_limit in [0, 1, 100] {
            let reg = MetricsRegistry::with_series(
                thresholds.keys().map(String::as_str),
                tagged_series_limit,
            );
            let tag = |k: &str, v: &str| (k.to_string(), v.to_string());
            reg.counter_add_tagged("name", 4.0, &[tag("a", "1")]);
            reg.counter_add_tagged("name", 3.0, &[tag("a", "1"), tag("b", "2")]);
            reg.counter_add("name", 1.0);
            for snapshot in [reg.snapshot(2.0), reg.snapshot_with_tagged_series(2.0)] {
                let results = evaluate(&thresholds, &snapshot);
                assert!(results.all_passed(), "{results:?}");
            }
        }
    }

    #[test]
    fn threshold_parse_failure_falls_back_to_literal_equality() {
        // CG-5 defensive: if a stored name doesn't parse as a selector
        // (e.g. some future encoding the parser doesn't recognize yet),
        // the literal-equality fast path still finds it. Without this,
        // changes to storage shape could silently regress threshold
        // lookup.
        use crate::metrics::TrendStats;
        let snapshot = MetricsSnapshot {
            trend_histograms: std::collections::HashMap::new(),
            rate_names: Default::default(),
            group_tree: crate::metrics::GroupSnapshot::default(),
            tagged: Default::default(),
            counters: vec![],
            gauges: vec![],
            rates: vec![],
            trends: vec![(
                // A storage key with content the selector parser would
                // reject (stray `}` makes parsing fail). Both sides are
                // byte-equal, so literal equality still matches.
                "weird}name".to_string(),
                TrendStats {
                    avg: 42.0,
                    min: 1.0,
                    med: 40.0,
                    max: 100.0,
                    p90: 80.0,
                    p95: 90.0,
                    p99: 0.0,
                    count: 10,
                },
            )],
        };
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "weird}name".to_string(),
            vec![Threshold::from_expression("avg<50")],
        );
        let results = evaluate(&thresholds, &snapshot);
        assert!(results.all_passed());
        assert!((results.results[0].actual_value - 42.0).abs() < 0.01);
    }

    // --- CG-4: threshold lifecycle ---

    /// Build a one-entry thresholds map keyed by `metric` carrying one
    /// `Threshold` config — minor test ergonomic.
    fn one_threshold(
        metric: &str,
        expression: &str,
        abort_on_fail: bool,
        delay_abort_eval: Duration,
    ) -> HashMap<String, Vec<Threshold>> {
        let mut m = HashMap::new();
        m.insert(
            metric.to_string(),
            vec![Threshold {
                expression: expression.to_string(),
                abort_on_fail,
                delay_abort_eval,
            }],
        );
        m
    }

    fn snapshot_with_counter(name: &str, value: u64) -> MetricsSnapshot {
        use crate::metrics::MetricsRegistry;
        let reg = MetricsRegistry::new();
        reg.counter_add(name, value as f64);
        reg.snapshot(1.0)
    }

    #[test]
    fn state_marks_failing_since_on_first_failure() {
        // CG-4 regression: the first time `update_states` observes a
        // failing threshold, it records `failing_since = now`. Until the
        // grace period elapses, `update_states` returns Continue even
        // though the threshold is failing.
        let thresholds = one_threshold(
            "http_reqs",
            "count==999",
            true,                       // abort_on_fail
            Duration::from_millis(500), // grace
        );
        let snap = snapshot_with_counter("http_reqs", 10); // count==999 fails
        let mut states = HashMap::new();
        let t0 = Instant::now();

        let decision = update_states(&thresholds, &snap, &mut states, t0);
        // failing_since just set, grace not elapsed → no abort yet.
        assert_eq!(decision, TickDecision::Continue);
        let state = states
            .get("http_reqs::count==999")
            .expect("state recorded under composite key");
        assert!(state.last_failed);
        assert!(state.failing_since.is_some());
        assert_eq!(state.failing_since.unwrap(), t0);
    }

    #[test]
    fn state_clears_failing_since_when_recovers() {
        // CG-4 regression: the grace period must restart if a threshold
        // ever passes again. Continuous failure is required for abort.
        let thresholds = one_threshold("http_reqs", "count<100", true, Duration::from_secs(1));
        let mut states = HashMap::new();
        let t0 = Instant::now();

        // Tick 1: count=500 → fails (500 < 100 is false).
        let snap_fail = snapshot_with_counter("http_reqs", 500);
        update_states(&thresholds, &snap_fail, &mut states, t0);
        assert!(states["http_reqs::count<100"].last_failed);
        assert!(states["http_reqs::count<100"].failing_since.is_some());

        // Tick 2: count=10 → passes (10 < 100). failing_since clears.
        let snap_pass = snapshot_with_counter("http_reqs", 10);
        update_states(
            &thresholds,
            &snap_pass,
            &mut states,
            t0 + Duration::from_millis(200),
        );
        assert!(!states["http_reqs::count<100"].last_failed);
        assert!(states["http_reqs::count<100"].failing_since.is_none());
    }

    #[test]
    fn abort_triggers_only_after_grace_period() {
        // CG-4 bug fix regression: with `delay_abort_eval = 500ms`, the
        // first failing tick records `failing_since` but returns
        // `Continue`. A later tick AFTER the grace window has elapsed
        // returns `Abort`. Without this gating, abortOnFail would fire
        // on the very first failing eval — defeating the purpose of
        // `delayAbortEval`.
        let thresholds = one_threshold("http_reqs", "count<10", true, Duration::from_millis(500));
        let snap = snapshot_with_counter("http_reqs", 100); // 100 < 10 → fail
        let mut states = HashMap::new();
        let t0 = Instant::now();

        // First failing tick: state recorded, NO abort yet.
        let d1 = update_states(&thresholds, &snap, &mut states, t0);
        assert_eq!(d1, TickDecision::Continue);

        // 200ms later: still failing, still inside grace.
        let d2 = update_states(
            &thresholds,
            &snap,
            &mut states,
            t0 + Duration::from_millis(200),
        );
        assert_eq!(d2, TickDecision::Continue);

        // 600ms later: outside grace window — abort fires.
        let d3 = update_states(
            &thresholds,
            &snap,
            &mut states,
            t0 + Duration::from_millis(600),
        );
        assert_eq!(d3, TickDecision::Abort);
    }

    #[test]
    fn abort_only_triggers_for_thresholds_with_abort_on_fail() {
        // CG-4: a failing threshold WITHOUT abort_on_fail must NEVER
        // cause cancel — it just records its state for end-of-run eval.
        let thresholds = one_threshold(
            "http_reqs",
            "count<10",
            false, // abort_on_fail OFF
            Duration::from_millis(0),
        );
        let snap = snapshot_with_counter("http_reqs", 100);
        let mut states = HashMap::new();
        let t0 = Instant::now();

        let d = update_states(
            &thresholds,
            &snap,
            &mut states,
            t0 + Duration::from_secs(60), // even way after grace window
        );
        assert_eq!(d, TickDecision::Continue);
        assert!(states["http_reqs::count<10"].last_failed);
    }

    #[test]
    fn periodic_eval_requires_real_elapsed_for_rate_thresholds() {
        // CG-4 follow-up regression: counter-rate thresholds depend on the
        // snapshot's `duration_secs` (rate = value / duration_secs). When
        // a caller takes a periodic snapshot with `duration_secs == 0.0`,
        // every counter's rate field collapses to 0.0 and a `rate<X` /
        // `rate>X` threshold sees the wrong value mid-run. The fix in
        // main.rs is to pass elapsed wall-clock time; this test guards
        // the underlying contract by demonstrating both behaviors.
        use crate::metrics::MetricsRegistry;
        let reg = MetricsRegistry::new();
        for _ in 0..100 {
            reg.counter_add("http_reqs", 1.0);
        }

        // Threshold: aborts if rate is below 10/s. With 100 events over
        // 5s the real rate is 20/s — should pass. With duration=0 the
        // snapshot reports rate=0 → threshold fails → abort would fire.
        let thresholds = one_threshold("http_reqs", "rate>10", true, Duration::ZERO);

        // Wrong: snapshot with zero duration (the bug).
        let snap_zero = reg.snapshot(0.0);
        let mut states_zero = HashMap::new();
        let d_zero = update_states(&thresholds, &snap_zero, &mut states_zero, Instant::now());
        assert_eq!(
            d_zero,
            TickDecision::Abort,
            "with duration=0 the rate collapses to 0, threshold rate>10 fails, abort fires — this is the bug the fix avoids"
        );

        // Correct: snapshot with real elapsed time. 100 reqs / 5s = 20/s.
        let snap_real = reg.snapshot(5.0);
        let mut states_real = HashMap::new();
        let d_real = update_states(&thresholds, &snap_real, &mut states_real, Instant::now());
        assert_eq!(
            d_real,
            TickDecision::Continue,
            "with elapsed duration the rate is 20/s, threshold rate>10 passes, no abort"
        );
    }

    #[test]
    fn update_states_evaluates_all_before_deciding_cancel() {
        // CG-4 design invariant: phase 1 (state updates) completes for
        // every threshold before phase 2 (cancel decision) runs. This
        // ensures the decision doesn't depend on map iteration order
        // — if any abort_on_fail threshold has crossed its grace
        // window, abort fires regardless of where it sits in the map.
        let mut thresholds: HashMap<String, Vec<Threshold>> = HashMap::new();
        // First (in insertion order): a NON-aborting threshold that's failing.
        thresholds.insert(
            "iterations".to_string(),
            vec![Threshold {
                expression: "count>9999".to_string(),
                abort_on_fail: false,
                delay_abort_eval: Duration::ZERO,
            }],
        );
        // Second: an aborting threshold that's failing (zero grace).
        thresholds.insert(
            "http_reqs".to_string(),
            vec![Threshold {
                expression: "count<5".to_string(),
                abort_on_fail: true,
                delay_abort_eval: Duration::ZERO,
            }],
        );

        use crate::metrics::MetricsRegistry;
        let reg = MetricsRegistry::new();
        reg.counter_add("http_reqs", 100.0); // 100 < 5 → fail
        reg.counter_add("iterations", 50.0); // 50 > 9999 → fail
        let snap = reg.snapshot(1.0);

        let mut states = HashMap::new();
        let d = update_states(&thresholds, &snap, &mut states, Instant::now());
        // The aborting threshold is failing AND past zero grace → abort.
        assert_eq!(d, TickDecision::Abort);
        // BOTH states updated, regardless of which one drove the abort decision.
        assert!(states["http_reqs::count<5"].last_failed);
        assert!(states["iterations::count>9999"].last_failed);
    }

    #[test]
    fn invalid_expression_fails() {
        let snap = sample_snapshot();
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "http_req_duration".to_string(),
            vec![Threshold::from_expression("invalid_expr")],
        );

        let results = evaluate(&thresholds, &snap);
        assert!(!results.all_passed());
    }

    #[test]
    fn unknown_metric_returns_zero() {
        let snap = sample_snapshot();
        let mut thresholds = HashMap::new();
        thresholds.insert(
            "nonexistent_metric".to_string(),
            vec![Threshold::from_expression("avg<100")],
        );

        let results = evaluate(&thresholds, &snap);
        // 0.0 < 100 → passes
        assert!(results.all_passed());
        assert!((results.results[0].actual_value - 0.0).abs() < 0.01);
    }

    #[test]
    fn threshold_with_tag_filter() {
        // Simulate tagged metrics in snapshot
        let snapshot = MetricsSnapshot {
            trend_histograms: std::collections::HashMap::new(),
            rate_names: Default::default(),
            group_tree: crate::metrics::GroupSnapshot::default(),
            tagged: Default::default(),
            counters: vec![],
            gauges: vec![],
            rates: vec![],
            trends: vec![
                (
                    "http_req_duration".to_string(),
                    TrendStats {
                        p99: 0.0,
                        avg: 500.0,
                        min: 10.0,
                        med: 400.0,
                        max: 5000.0,
                        p90: 1000.0,
                        p95: 2000.0,
                        count: 1000,
                    },
                ),
                (
                    "http_req_duration{scenario:light}".to_string(),
                    TrendStats {
                        p99: 0.0,
                        avg: 100.0,
                        min: 5.0,
                        med: 80.0,
                        max: 500.0,
                        p90: 200.0,
                        p95: 300.0,
                        count: 500,
                    },
                ),
                (
                    "http_req_duration{scenario:heavy}".to_string(),
                    TrendStats {
                        p99: 0.0,
                        avg: 900.0,
                        min: 100.0,
                        med: 800.0,
                        max: 5000.0,
                        p90: 2000.0,
                        p95: 3000.0,
                        count: 500,
                    },
                ),
            ],
        };

        let mut thresholds = HashMap::new();
        // Light scenario should pass p(95)<500
        thresholds.insert(
            "http_req_duration{scenario:light}".to_string(),
            vec![Threshold::from_expression("p(95)<500")],
        );
        // Heavy scenario should fail p(95)<500
        thresholds.insert(
            "http_req_duration{scenario:heavy}".to_string(),
            vec![Threshold::from_expression("p(95)<500")],
        );

        let results = evaluate(&thresholds, &snapshot);
        assert!(!results.all_passed()); // heavy fails

        let light = results
            .results
            .iter()
            .find(|r| r.metric.contains("light"))
            .unwrap();
        assert!(light.passed);
        assert!((light.actual_value - 300.0).abs() < 1.0);

        let heavy = results
            .results
            .iter()
            .find(|r| r.metric.contains("heavy"))
            .unwrap();
        assert!(!heavy.passed);
        assert!((heavy.actual_value - 3000.0).abs() < 1.0);
    }

    #[test]
    fn invalid_thresholds_are_reported_with_the_reason() {
        let registry = crate::metrics::MetricsRegistry::new();
        registry.register("orders", MetricKind::Counter, "default");
        let check = |metric: &str, expression: &str| {
            let threshold = Threshold::from_expression(expression);
            let thresholds = HashMap::from([(metric.to_owned(), vec![threshold])]);
            validate(&thresholds, &registry.kinds())
                .err()
                .map(|e| e.to_string())
        };
        for (metric, expression, reason) in [
            ("nosuch", "count<1", r#"no metric named "nosuch""#),
            (" orders", "count<1", r#"no metric named " orders""#),
            ("orders", "count<<1", r#"such as "count<100""#),
            (
                "orders",
                "p(95)<1",
                "a counter metric supports count and rate",
            ),
            ("vus", "max<1", "a gauge metric supports value"),
            ("checks", "value<1", "a rate metric supports rate"),
            ("http_req_duration", "p(101)<1", r#"such as "p(95)<200""#),
            (
                "http_req_duration",
                "count<1",
                "supports avg, min, max, med and p(N)",
            ),
            ("orders{}", "count<1", "a tag needs a name and a value"),
            ("orders{w:}", "count<1", "a tag needs a name and a value"),
            ("orders{w:a", "count<1", "unbalanced braces"),
            ("orders{w:a} ", "count<1", "must end with '}'"),
        ] {
            let error = check(metric, expression).unwrap_or_default();
            assert!(error.contains(reason), "{metric} {expression}: {error}");
        }
        assert_eq!(check(r#"orders{w:"",v:a:b}"#, " count <= 1e3 "), None);
        // A space is a value, if an empty one.
        assert_eq!(check("orders{w: }", "count<1"), None);
    }

    /// A built-in metric that is missing here could not have thresholds.
    #[test]
    fn every_recorded_builtin_has_a_kind() {
        let m = crate::metrics::BuiltinMetrics::new();
        m.set_vus(1);
        m.set_vus_max(1);
        m.record_iteration(1.0);
        m.record_dropped_iteration();
        m.record_check("c", "", true);
        m.record_group_duration("::g", 1.0);
        m.record_http_request(&Default::default(), false);
        m.record_ws_session(1.0, &[]);
        m.record_ws_connecting(1.0, &[]);
        m.record_ws_msg_sent(&[]);
        m.record_ws_msg_received(&[]);
        m.record_ws_ping(1.0, &[]);
        m.record_grpc_request(1.0, &[]);
        let snapshot = m.registry.snapshot(1.0);
        let kinds = m.registry.kinds();
        let recorded = |names: Vec<&String>, kind| {
            for name in names {
                assert_eq!(kinds.get(name), Some(&kind), "{name}");
            }
        };
        recorded(
            snapshot.counters.iter().map(|c| &c.0).collect(),
            MetricKind::Counter,
        );
        recorded(
            snapshot.gauges.iter().map(|g| &g.0).collect(),
            MetricKind::Gauge,
        );
        recorded(
            snapshot.rates.iter().map(|r| &r.0).collect(),
            MetricKind::Rate,
        );
        recorded(
            snapshot.trends.iter().map(|t| &t.0).collect(),
            MetricKind::Trend,
        );
    }
}
