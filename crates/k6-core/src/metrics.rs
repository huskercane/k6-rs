use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use parking_lot::RwLock;

use crate::histogram::Histogram;
use crate::output::event_stream::{EventSink, MetricKind, SinkEvent};
use crate::selector::MetricSelector;
use crate::traits::HttpExchange;

/// Upstream k6 tracks this submetric whether or not a threshold names it (see
/// `internal/metrics/engine/engine.go`).
const ALWAYS_SELECTED: &str = "http_req_duration{expected_response:true}";

/// What [`BuiltinMetrics`] records.
const BUILTIN_KINDS: [(MetricKind, &[&str]); 4] = [
    (
        MetricKind::Counter,
        &[
            "data_received",
            "data_sent",
            "dropped_iterations",
            "grpc_reqs",
            "http_reqs",
            "iterations",
            "ws_msgs_received",
            "ws_msgs_sent",
            "ws_sessions",
        ],
    ),
    (MetricKind::Gauge, &["vus", "vus_max"]),
    (MetricKind::Rate, &["checks", "http_req_failed"]),
    (
        MetricKind::Trend,
        &[
            "group_duration",
            "grpc_req_duration",
            "http_req_blocked",
            "http_req_connecting",
            "http_req_duration",
            "http_req_receiving",
            "http_req_sending",
            "http_req_tls_handshaking",
            "http_req_waiting",
            "iteration_duration",
            "ws_connecting",
            "ws_ping",
            "ws_session_duration",
        ],
    ),
];

/// Tags a series that stands for all the tag sets past the series limit.
const OVERFLOW_TAG: (&str, &str) = ("k6rs_overflow", "true");

/// A thread-safe metrics registry that collects all built-in and custom metrics.
///
/// For each metric it aggregates every sample into one untagged series, plus one
/// series per declared selector that the sample's tags match. Selectors come
/// from thresholds and are fixed at construction, so memory and snapshot cost
/// depend on the script's metrics and thresholds, not on how many distinct tag
/// values the traffic produces. Full tag sets go to the event sinks.
///
/// Outputs that write snapshots can also ask for one series per full tag set.
/// Those are optional and bounded, and never feed thresholds or summaries: past
/// the limit, samples with a new tag set are aggregated per metric in a series
/// tagged `k6rs_overflow:true`.
///
/// Each thread records into one of several shards, and readers add them up, because a
/// single lock per metric type became a bottleneck with a few loop threads. Gauges
/// are not sharded: they hold the latest value, and few samples go there.
///
/// `group_tree` is the first-class home of per-group and per-check identity
/// (CG-2). It's a tree rooted at `""` (the empty-path root group). Each node
/// holds its child group nodes, its directly-attached check records, and a
/// per-group `TrendMetric` for `group_duration` on that group. Both
/// `group_register` and `check_add` navigate the tree, creating nodes as
/// needed. The aggregate `checks` rate and `group_duration` trend are
/// maintained in parallel for threshold expressions.
pub struct MetricsRegistry {
    metric_contains: Mutex<HashMap<String, String>>,
    /// The type of every metric, with or without samples.
    kinds: Mutex<HashMap<String, MetricKind>>,
    /// Only one if the registry keeps series for full tag sets, as their limit counts
    /// distinct tag sets.
    shards: Box<[Shard]>,
    gauges: Mutex<Families<GaugeMetric>>,
    group_tree: Mutex<GroupNode>,
    selectors: Vec<MetricSelector>,
    tagged_series_limit: usize,
    tagged_series: AtomicUsize,
    overflowed_samples: AtomicU64,
    /// Every metric write is also sent to these. They must be droppable at stop,
    /// so that each writer sees its channel close and performs its final flush.
    event_sinks: RwLock<Vec<EventSink>>,
}

impl Default for MetricsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

type Families<M> = HashMap<String, Family<M>>;

/// Aligned so that threads do not share cache lines through neighbouring shards.
#[derive(Default)]
#[repr(align(128))]
struct Shard {
    counters: Mutex<Families<CounterMetric>>,
    rates: Mutex<Families<RateMetric>>,
    trends: Mutex<Families<TrendMetric>>,
}

/// The samples of all shards. A single shard is not copied, because it can hold many
/// series for full tag sets.
enum Merged<'a, M> {
    InPlace(MutexGuard<'a, Families<M>>),
    Copy(Families<M>),
}

impl<M> Deref for Merged<'_, M> {
    type Target = Families<M>;

    fn deref(&self) -> &Families<M> {
        match self {
            Self::InPlace(families) => families,
            Self::Copy(families) => families,
        }
    }
}

/// Numbers the threads that record samples, so that consecutively started loop
/// threads use different shards.
fn thread_number() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local!(static NUMBER: usize = NEXT.fetch_add(1, Ordering::Relaxed));
    NUMBER.with(|number| *number)
}

/// All series of one metric.
#[derive(Clone)]
struct Family<M> {
    total: M,
    selected: Vec<SelectedSeries<M>>,
    /// By full tag set. Not by a string form of it: tag values may contain any
    /// separator.
    tagged: HashMap<BTreeMap<String, String>, M>,
    overflow: Option<M>,
}

#[derive(Clone)]
struct SelectedSeries<M> {
    selector: MetricSelector,
    /// `None` until a sample matches, so that reports omit the series.
    aggregate: Option<M>,
}

impl<M: Merge> Family<M> {
    /// Both must come from the same registry, so that they have the same selectors.
    /// Series for full tag sets are never sharded, so there are none to merge.
    fn merge(&mut self, other: &Self) {
        self.total.merge(&other.total);
        for (mine, theirs) in self.selected.iter_mut().zip(&other.selected) {
            if let Some(theirs) = &theirs.aggregate {
                mine.aggregate.get_or_insert_with(M::new).merge(theirs);
            }
        }
        debug_assert!(other.tagged.is_empty() && other.overflow.is_none());
    }
}

impl<M: Aggregate> Family<M> {
    /// The series that thresholds and summaries use, by canonical selector.
    fn reported(&self, name: &str) -> impl Iterator<Item = (String, &M)> {
        std::iter::once((name.to_owned(), &self.total)).chain(
            self.selected.iter().filter_map(|series| {
                Some((series.selector.canonical(), series.aggregate.as_ref()?))
            }),
        )
    }

    fn tagged(&self, name: &str) -> impl Iterator<Item = (SeriesId, &M)> {
        let id = |tags| SeriesId {
            name: name.to_owned(),
            tags,
        };
        let overflow = self.overflow.as_ref().map(|aggregate| {
            let (key, value) = OVERFLOW_TAG;
            (id(BTreeMap::from([(key.into(), value.into())])), aggregate)
        });
        self.tagged
            .iter()
            .map(move |(tags, aggregate)| (id(tags.clone()), aggregate))
            .chain(overflow)
    }
}

trait Aggregate {
    type Sample: Copy;
    fn new() -> Self;
    fn record(&mut self, sample: Self::Sample);
}

/// An aggregate that does not depend on the order of its samples, so that shards can
/// record it. A gauge does.
trait Merge: Aggregate + Clone {
    fn merge(&mut self, other: &Self);
}

/// What samples of one measurement have in common.
#[derive(Default)]
struct Context<'a> {
    /// Unsorted, and the last of a repeated key wins.
    tags: &'a [(String, String)],
    /// The full tag set, if the registry keeps a series for it.
    series: Option<BTreeMap<String, String>>,
    /// When the measurement was made. `None` means now.
    time: Option<SystemTime>,
}

impl Context<'_> {
    fn match_selector(&self, selector: &MetricSelector) -> bool {
        selector.tags.iter().all(|(key, value)| {
            self.tags
                .iter()
                .rev()
                .find(|(k, _)| k == key)
                .is_some_and(|(_, v)| v == value)
        })
    }

    fn tag_map(&self) -> BTreeMap<String, String> {
        self.tags.iter().cloned().collect()
    }
}

/// Look up a reported series by metric name or selector.
fn find_series<'a, M>(families: &'a Families<M>, query: &str) -> Option<&'a M> {
    if let Some(family) = families.get(query) {
        return Some(&family.total);
    }
    let query = MetricSelector::parse(query).ok()?;
    let family = families.get(&query.name)?;
    if query.tags.is_empty() {
        return Some(&family.total);
    }
    family
        .selected
        .iter()
        .find(|series| series.selector == query)?
        .aggregate
        .as_ref()
}

/// One node in the run's group tree (CG-2). `children` keys are child group
/// names (the segment after the final `::`), `checks` keys are check names
/// recorded directly under this group. `group_duration` accumulates the
/// `group()` call duration for THIS group only; the aggregate
/// `group_duration` trend (in `MetricsRegistry.trends`) keeps the run-wide
/// view for back-compat with existing thresholds.
///
/// Identity in storage is `(parent_path, child_name)` via tree navigation;
/// `path` and `id` (md5 of path) are denormalized into the node for cheap
/// emission at snapshot time. `name == ""` and `path == ""` for the root.
#[derive(Debug)]
pub struct GroupNode {
    pub name: String,
    pub path: String,
    pub children: BTreeMap<String, GroupNode>,
    pub checks: BTreeMap<String, CheckRecord>,
    pub group_duration: TrendMetric,
}

impl Default for GroupNode {
    fn default() -> Self {
        Self::root()
    }
}

impl GroupNode {
    fn root() -> Self {
        Self {
            name: String::new(),
            path: String::new(),
            children: BTreeMap::new(),
            checks: BTreeMap::new(),
            group_duration: TrendMetric::new(),
        }
    }

    fn child(name: &str, path: &str) -> Self {
        Self {
            name: name.to_string(),
            path: path.to_string(),
            children: BTreeMap::new(),
            checks: BTreeMap::new(),
            group_duration: TrendMetric::new(),
        }
    }

    /// Navigate (or create) the node at `segments` from this node. Idempotent
    /// — calling twice with the same segments returns the same node without
    /// allocating. Returns `&mut self` when `segments` is empty.
    fn navigate_or_create<'a>(&'a mut self, segments: &[&str]) -> &'a mut GroupNode {
        let mut cursor = self;
        let mut acc_path = cursor.path.clone();
        for seg in segments {
            acc_path.push_str("::");
            acc_path.push_str(seg);
            let key = (*seg).to_string();
            let acc_for_child = acc_path.clone();
            cursor = cursor
                .children
                .entry(key)
                .or_insert_with(|| GroupNode::child(seg, &acc_for_child));
        }
        cursor
    }

    /// Snapshot this node and its descendants. DFS, parent before children.
    fn snapshot(&self) -> GroupSnapshot {
        let duration = if self.group_duration.histogram.count() == 0 {
            None
        } else {
            Some(self.group_duration.stats())
        };
        GroupSnapshot {
            name: self.name.clone(),
            path: self.path.clone(),
            children: self
                .children
                .iter()
                .map(|(k, v)| (k.clone(), v.snapshot()))
                .collect(),
            checks: self
                .checks
                .iter()
                .map(|(k, r)| {
                    (
                        k.clone(),
                        (
                            r.passes.load(Ordering::Relaxed),
                            r.fails.load(Ordering::Relaxed),
                        ),
                    )
                })
                .collect(),
            duration,
        }
    }
}

/// Snapshot of one group tree node, parallel to `GroupNode`. Lives in
/// `MetricsSnapshot.group_tree`. `duration` is `None` when no `group(...)`
/// call has completed for this group yet (group-only entries that haven't
/// finished, or pre-materialized intermediate ancestors).
#[derive(Debug, Clone, Default)]
pub struct GroupSnapshot {
    pub name: String,
    pub path: String,
    pub children: BTreeMap<String, GroupSnapshot>,
    pub checks: BTreeMap<String, (u64, u64)>, // name -> (passes, fails)
    pub duration: Option<TrendStats>,
}

/// Split a group_path like `"::A::B"` into ordered segments `["A", "B"]`.
/// Upstream's root path is `""`, which yields an empty segment list. The
/// parser tolerates malformed leading/embedded empties by skipping them.
fn group_path_segments(group_path: &str) -> Vec<&str> {
    if group_path.is_empty() {
        return Vec::new();
    }
    group_path.split("::").filter(|s| !s.is_empty()).collect()
}

/// A monotonically increasing counter (e.g., http_reqs, iterations, data_sent).
#[derive(Debug, Clone)]
struct CounterMetric {
    value: f64,
}

impl Aggregate for CounterMetric {
    type Sample = f64;

    fn new() -> Self {
        Self { value: 0.0 }
    }

    fn record(&mut self, value: f64) {
        self.value += value;
    }
}

impl Merge for CounterMetric {
    fn merge(&mut self, other: &Self) {
        self.value += other.value;
    }
}

impl CounterMetric {
    fn per_second(&self, duration_secs: f64) -> f64 {
        if duration_secs > 0.0 {
            self.value / duration_secs
        } else {
            0.0
        }
    }
}

/// A gauge that holds the latest value (e.g., vus, vus_max).
#[derive(Debug)]
struct GaugeMetric {
    value: f64,
    min: f64,
    max: f64,
}

impl Aggregate for GaugeMetric {
    type Sample = f64;

    fn new() -> Self {
        Self {
            value: 0.0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }

    fn record(&mut self, value: f64) {
        self.value = value;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }
}

/// A rate metric — tracks percentage of non-zero values (e.g., http_req_failed, checks).
#[derive(Debug, Clone)]
struct RateMetric {
    passes: u64,
    total: u64,
}

impl Aggregate for RateMetric {
    type Sample = bool;

    fn new() -> Self {
        Self {
            passes: 0,
            total: 0,
        }
    }

    fn record(&mut self, passed: bool) {
        self.total += 1;
        self.passes += passed as u64;
    }
}

impl Merge for RateMetric {
    fn merge(&mut self, other: &Self) {
        self.total += other.total;
        self.passes += other.passes;
    }
}

impl RateMetric {
    fn rate(&self) -> f64 {
        if self.total > 0 {
            self.passes as f64 / self.total as f64
        } else {
            0.0
        }
    }
}

/// Per-check pass/fail counts. Identity is `(group_path, name)` in the registry
/// map; this struct only holds the counters. ID hashing for upstream parity
/// happens at summary build time, not here.
#[derive(Debug, Default)]
pub struct CheckRecord {
    pub passes: AtomicU64,
    pub fails: AtomicU64,
}

/// A trend metric (e.g., http_req_duration, iteration_duration).
#[derive(Debug, Clone, Default)]
pub struct TrendMetric {
    histogram: Histogram,
    sum: f64,
}

/// The type of data a metric contains (affects display formatting).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MetricContains {
    Time,
    Data,
    Default,
}

/// Snapshot of a trend metric's statistics.
///
/// [`MetricsSnapshot::trend_histograms`] answers other percentiles.
#[derive(Debug, Clone, Default)]
pub struct TrendStats {
    pub avg: f64,
    pub min: f64,
    pub med: f64,
    pub max: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
    pub count: u64,
}

/// Snapshot of all metrics for summary output.
///
/// The metric lists hold each metric's untagged aggregate under its name, and
/// each declared submetric with samples under its canonical selector. These
/// overlap, so consumers must not add them up.
///
/// `trend_histograms` carries cloned histograms keyed by metric (or
/// submetric) name. Threshold evaluation uses it to answer arbitrary `p(x)`
/// queries — without it, the threshold engine would have to round to whatever
/// fixed percentiles `TrendStats` exposes. Cloning is O(buckets) per trend, a
/// one-time cost at snapshot time.
#[derive(Debug, Clone, Default)]
pub struct MetricsSnapshot {
    pub counters: Vec<(String, f64, f64)>, // name, value, rate_per_sec
    pub gauges: Vec<(String, f64, f64, f64)>, // name, value, min, max
    pub rates: Vec<(String, f64, u64, u64)>, // name, rate, passes, total
    pub trends: Vec<(String, TrendStats)>, // name, stats
    pub trend_histograms: HashMap<String, Histogram>,
    /// Every `Rate` metric. Unlike the others, one without samples passes thresholds.
    pub rate_names: HashSet<String>,
    /// First-class snapshot of the run's group tree (CG-2). Replaces the
    /// flat `checks_per` and `groups` fields that used to derive the tree
    /// at summary-build time. Root has `name == ""` and `path == ""`.
    pub group_tree: GroupSnapshot,
    /// One series per full tag set, up to the registry's limit. Only
    /// [`MetricsRegistry::snapshot_with_tagged_series`] fills this in.
    pub tagged: TaggedSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SeriesId {
    pub name: String,
    pub tags: BTreeMap<String, String>,
}

/// Same columns as the fields of [`MetricsSnapshot`].
#[derive(Debug, Clone, Default)]
pub struct TaggedSnapshot {
    pub counters: Vec<(SeriesId, f64, f64)>,
    pub gauges: Vec<(SeriesId, f64, f64, f64)>,
    pub rates: Vec<(SeriesId, f64, u64, u64)>,
    pub trends: Vec<(SeriesId, TrendStats)>,
}

impl MetricsSnapshot {
    /// Add the metrics that thresholds name but that have no samples, with zero values.
    /// Like k6, this lists the parent of a submetric too. `kinds` has the type of each
    /// metric; names it does not know are skipped.
    ///
    /// Only for reports, after the thresholds are evaluated: evaluation distinguishes a
    /// metric without samples from one whose value is zero.
    pub fn add_empty_metrics<'a>(
        &mut self,
        thresholds: impl IntoIterator<Item = &'a String>,
        kinds: &HashMap<String, MetricKind>,
    ) {
        for selector in thresholds {
            let parent = selector.split('{').next().unwrap_or(selector);
            let Some(kind) = kinds.get(parent) else {
                continue;
            };
            for name in [parent.to_owned(), MetricSelector::canonical_name(selector)] {
                match kind {
                    MetricKind::Counter => {
                        insert_missing(&mut self.counters, (name, 0.0, 0.0), |m| &m.0)
                    }
                    MetricKind::Gauge => {
                        insert_missing(&mut self.gauges, (name, 0.0, 0.0, 0.0), |m| &m.0)
                    }
                    MetricKind::Rate => {
                        insert_missing(&mut self.rates, (name, 0.0, 0, 0), |m| &m.0)
                    }
                    MetricKind::Trend => {
                        insert_missing(&mut self.trends, (name, TrendStats::default()), |m| &m.0)
                    }
                }
            }
        }
    }
}

/// Insert into a list sorted by name, unless it has an entry with that name.
fn insert_missing<T>(metrics: &mut Vec<T>, metric: T, name: impl Fn(&T) -> &String) {
    if let Err(index) = metrics.binary_search_by(|other| name(other).cmp(name(&metric))) {
        metrics.insert(index, metric);
    }
}

impl Aggregate for TrendMetric {
    type Sample = f64;

    fn new() -> Self {
        Self::default()
    }

    fn record(&mut self, value: f64) {
        self.histogram.record(value);
        self.sum += value;
    }
}

impl Merge for TrendMetric {
    fn merge(&mut self, other: &Self) {
        self.histogram.merge(&other.histogram);
        self.sum += other.sum;
    }
}

impl TrendMetric {
    fn stats(&self) -> TrendStats {
        let histogram = &self.histogram;
        let count = histogram.count();
        if count == 0 {
            return TrendStats::default();
        }
        TrendStats {
            avg: self.sum / count as f64,
            min: histogram.min(),
            med: histogram.percentile(50.0),
            max: histogram.max(),
            p90: histogram.percentile(90.0),
            p95: histogram.percentile(95.0),
            p99: histogram.percentile(99.0),
            count,
        }
    }
}

/// The value of a trend in a snapshot at a percentile from 0 to 100. `None` if the
/// snapshot has no such trend.
pub fn snapshot_percentile_ms(
    snapshot: &MetricsSnapshot,
    metric: &str,
    percentile: f64,
) -> Option<f64> {
    Some(
        snapshot
            .trend_histograms
            .get(metric)?
            .percentile(percentile),
    )
}

impl MetricsRegistry {
    /// Metadata registered once per JS metric constructor, not per sample.
    pub fn register(&self, name: &str, kind: MetricKind, contains: &str) {
        self.kinds
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_insert(kind);
        self.metric_contains
            .lock()
            .unwrap()
            .entry(name.to_owned())
            .or_insert_with(|| contains.to_owned());
    }

    /// The type of each built-in metric and each one that the script has created.
    pub fn kinds(&self) -> HashMap<String, MetricKind> {
        self.kinds.lock().unwrap().clone()
    }

    pub fn contains(&self, name: &str) -> String {
        let base = name.split('{').next().unwrap_or(name);
        if let Some(value) = self.metric_contains.lock().unwrap().get(base) {
            return value.clone();
        }
        if matches!(base, "data_sent" | "data_received") {
            return "data".into();
        }
        if base.starts_with("http_req_") && base != "http_req_failed"
            || matches!(
                base,
                "iteration_duration"
                    | "group_duration"
                    | "ws_connecting"
                    | "ws_session_duration"
                    | "ws_ping"
                    | "grpc_req_duration"
            )
        {
            return "time".into();
        }
        "default".into()
    }

    pub fn new() -> Self {
        Self::with_series([], 0)
    }

    /// Track the submetrics named by `selectors`, such as `http_reqs{status:200}`.
    /// Names without tags are allowed and need no series of their own. Keep up
    /// to `tagged_series_limit` series for full tag sets; see the type's docs.
    pub fn with_series<'a>(
        selectors: impl IntoIterator<Item = &'a str>,
        tagged_series_limit: usize,
    ) -> Self {
        let mut parsed: Vec<MetricSelector> = Vec::new();
        for selector in selectors.into_iter().chain([ALWAYS_SELECTED]) {
            // A name that is no selector can only refer to an untagged metric.
            if let Ok(selector) = MetricSelector::parse(selector)
                && !selector.tags.is_empty()
                && !parsed.contains(&selector)
            {
                parsed.push(selector);
            }
        }
        let shards = match tagged_series_limit {
            0 => std::thread::available_parallelism().map_or(1, usize::from),
            _ => 1,
        };
        Self {
            metric_contains: Mutex::default(),
            kinds: Mutex::new(
                BUILTIN_KINDS
                    .iter()
                    .flat_map(|(kind, names)| names.iter().map(|name| (name.to_string(), *kind)))
                    .collect(),
            ),
            shards: (0..shards).map(|_| Shard::default()).collect(),
            gauges: Mutex::default(),
            group_tree: Mutex::default(),
            selectors: parsed,
            tagged_series_limit,
            tagged_series: AtomicUsize::new(0),
            overflowed_samples: AtomicU64::new(0),
            event_sinks: RwLock::default(),
        }
    }

    /// Samples that a `k6rs_overflow` series aggregates because their tag set
    /// came after the limit was reached.
    pub fn overflowed_samples(&self) -> u64 {
        self.overflowed_samples.load(Ordering::Relaxed)
    }

    /// Send every later sample to `sink` as well.
    pub fn add_event_sink(&self, sink: EventSink) {
        self.event_sinks.write().push(sink);
    }

    /// CG-6 — drop the registry's sender clones. Must be called at stop
    /// BEFORE awaiting the writer task handles, otherwise their channels
    /// stay open (`rx.recv()` blocks forever) and the run hangs at exit.
    pub fn clear_event_sinks(&self) {
        self.event_sinks.write().clear();
    }

    /// Hot path: one uncontended rwlock read when no sink is installed.
    fn emit_to_sinks(&self, kind: MetricKind, name: &str, value: f64, context: &Context) {
        let sinks = self.event_sinks.read();
        let Some((last, others)) = sinks.split_last() else {
            return;
        };
        let event = SinkEvent {
            metric_name: name.to_owned(),
            metric_kind: kind,
            time: context.time.unwrap_or_else(SystemTime::now).into(),
            value,
            tags: context.tag_map(),
        };
        for sink in others {
            sink.try_record(event.clone());
        }
        last.try_record(event);
    }

    fn tagged<'a>(&self, tags: &'a [(String, String)]) -> Context<'a> {
        let mut context = Context {
            tags,
            ..Default::default()
        };
        if self.tagged_series_limit > 0 && !tags.is_empty() {
            context.series = Some(context.tag_map());
        }
        context
    }

    /// Where the current thread records.
    fn shard(&self) -> &Shard {
        &self.shards[thread_number() % self.shards.len()]
    }

    /// The samples of all shards.
    fn merged<M: Merge>(&self, families: fn(&Shard) -> &Mutex<Families<M>>) -> Merged<'_, M> {
        if let [shard] = &*self.shards {
            return Merged::InPlace(families(shard).lock().unwrap());
        }
        let mut merged = Families::<M>::new();
        for shard in &self.shards {
            for (name, family) in families(shard).lock().unwrap().iter() {
                match merged.get_mut(name) {
                    Some(total) => total.merge(family),
                    None => {
                        merged.insert(name.clone(), family.clone());
                    }
                }
            }
        }
        Merged::Copy(merged)
    }

    fn record<M: Aggregate>(
        &self,
        families: &Mutex<Families<M>>,
        name: &str,
        sample: M::Sample,
        context: &Context,
    ) {
        let mut families = families.lock().unwrap();
        // Look up by &str first: only a metric's first sample pays for an owned key.
        if !families.contains_key(name) {
            let selected = self
                .selectors
                .iter()
                .filter(|selector| selector.name == name)
                .map(|selector| SelectedSeries {
                    selector: selector.clone(),
                    aggregate: None,
                })
                .collect();
            families.insert(
                name.to_owned(),
                Family {
                    total: M::new(),
                    selected,
                    tagged: HashMap::new(),
                    overflow: None,
                },
            );
        }
        let family = families.get_mut(name).expect("just inserted");
        family.total.record(sample);
        for series in &mut family.selected {
            if context.match_selector(&series.selector) {
                series.aggregate.get_or_insert_with(M::new).record(sample);
            }
        }

        let Some(series) = &context.series else {
            return;
        };
        if let Some(aggregate) = family.tagged.get_mut(series) {
            aggregate.record(sample);
            return;
        }
        let limit = self.tagged_series_limit;
        let has_room = self
            .tagged_series
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < limit).then_some(count + 1)
            })
            .is_ok();
        if has_room {
            let mut aggregate = M::new();
            aggregate.record(sample);
            family.tagged.insert(series.clone(), aggregate);
        } else {
            family.overflow.get_or_insert_with(M::new).record(sample);
            self.overflowed_samples.fetch_add(1, Ordering::Relaxed);
        }
    }

    // --- Counter operations ---

    pub fn counter_add(&self, name: &str, value: f64) {
        self.record_counter(name, value, &Context::default());
    }

    pub fn counter_add_tagged(&self, name: &str, value: f64, tags: &[(String, String)]) {
        self.record_counter(name, value, &self.tagged(tags));
    }

    fn record_counter(&self, name: &str, value: f64, context: &Context) {
        self.record(&self.shard().counters, name, value, context);
        self.emit_to_sinks(MetricKind::Counter, name, value, context);
    }

    /// The count of a metric, or of a submetric declared at construction.
    pub fn counter_get(&self, name: &str) -> f64 {
        find_series(&self.merged(|shard| &shard.counters), name).map_or(0.0, |c| c.value)
    }

    // --- Gauge operations ---

    pub fn gauge_set(&self, name: &str, value: f64) {
        self.record_gauge(name, value, &Context::default());
    }

    pub fn gauge_set_tagged(&self, name: &str, value: f64, tags: &[(String, String)]) {
        self.record_gauge(name, value, &self.tagged(tags));
    }

    fn record_gauge(&self, name: &str, value: f64, context: &Context) {
        self.record(&self.gauges, name, value, context);
        self.emit_to_sinks(MetricKind::Gauge, name, value, context);
    }

    pub fn gauge_get(&self, name: &str) -> f64 {
        find_series(&self.gauges.lock().unwrap(), name).map_or(0.0, |g| g.value)
    }

    // --- Rate operations ---

    pub fn rate_add(&self, name: &str, passed: bool) {
        self.record_rate(name, passed, &Context::default());
    }

    pub fn rate_add_tagged(&self, name: &str, passed: bool, tags: &[(String, String)]) {
        self.record_rate(name, passed, &self.tagged(tags));
    }

    /// Any value but 0 counts as passed. Event sinks receive the value itself.
    pub fn rate_add_value_tagged(&self, name: &str, value: f64, tags: &[(String, String)]) {
        self.record_rate_value(name, value, &self.tagged(tags));
    }

    /// For http_req_failed `passed` is actually `failed`, as in k6: the metric is the
    /// rate of failures.
    fn record_rate(&self, name: &str, passed: bool, context: &Context) {
        self.record_rate_value(name, f64::from(passed), context);
    }

    fn record_rate_value(&self, name: &str, value: f64, context: &Context) {
        self.record(&self.shard().rates, name, value != 0.0, context);
        self.emit_to_sinks(MetricKind::Rate, name, value, context);
    }

    /// (rate, passes, total) of a metric, or of a submetric declared at
    /// construction.
    pub fn rate_get(&self, name: &str) -> (f64, u64, u64) {
        find_series(&self.merged(|shard| &shard.rates), name)
            .map_or((0.0, 0, 0), |r| (r.rate(), r.passes, r.total))
    }

    // --- Trend operations ---

    pub fn trend_add(&self, name: &str, value_ms: f64) {
        self.record_trend(name, value_ms, &Context::default());
    }

    pub fn trend_add_tagged(&self, name: &str, value_ms: f64, tags: &[(String, String)]) {
        self.record_trend(name, value_ms, &self.tagged(tags));
    }

    fn record_trend(&self, name: &str, value_ms: f64, context: &Context) {
        self.record(&self.shard().trends, name, value_ms, context);
        self.emit_to_sinks(MetricKind::Trend, name, value_ms, context);
    }

    /// The statistics of a metric, or of a submetric declared at construction.
    /// `None` if it has no samples.
    pub fn trend_stats(&self, name: &str) -> Option<TrendStats> {
        find_series(&self.merged(|shard| &shard.trends), name).map(TrendMetric::stats)
    }

    // --- Group tree (CG-2) ---

    /// Record a single check evaluation under `(group_path, name)`. Navigates
    /// or creates the group node and increments the check's pass/fail
    /// counter. The aggregate `checks` rate metric is intentionally NOT
    /// touched here — callers (`BuiltinMetrics::record_check`) update both
    /// in parallel so the per-check view and the aggregate rate stay
    /// independent across CG-1 / CG-2 / CG-3 evolutions.
    pub fn check_add(&self, group_path: &str, name: &str, passed: bool) {
        let mut tree = self.group_tree.lock().unwrap();
        let segs = group_path_segments(group_path);
        let node = tree.navigate_or_create(&segs);
        let record = node
            .checks
            .entry(name.to_string())
            .or_insert_with(CheckRecord::default);
        if passed {
            record.passes.fetch_add(1, Ordering::Relaxed);
        } else {
            record.fails.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Read the counts for a single check, for tests / inspection.
    pub fn check_get(&self, group_path: &str, name: &str) -> (u64, u64) {
        let tree = self.group_tree.lock().unwrap();
        let segs = group_path_segments(group_path);
        let mut cursor = &*tree;
        for seg in &segs {
            match cursor.children.get(*seg) {
                Some(child) => cursor = child,
                None => return (0, 0),
            }
        }
        cursor
            .checks
            .get(name)
            .map(|r| {
                (
                    r.passes.load(Ordering::Relaxed),
                    r.fails.load(Ordering::Relaxed),
                )
            })
            .unwrap_or((0, 0))
    }

    /// Materialize a group node for `group_path` (and all its ancestors).
    /// Idempotent — calling for an existing path is a cheap navigation
    /// without allocation. Callable independently from `group_duration_add`
    /// so the JS bridge can register on group ENTRY, guaranteeing the node
    /// exists even if the inner function panics before exit or records
    /// nothing.
    pub fn group_register(&self, group_path: &str) {
        if group_path.is_empty() {
            return;
        }
        let mut tree = self.group_tree.lock().unwrap();
        let segs = group_path_segments(group_path);
        let _ = tree.navigate_or_create(&segs);
    }

    /// Record one `group(...)` invocation's duration on the group's tree
    /// node (per-group duration stats). The aggregate `group_duration`
    /// trend is maintained in parallel by `BuiltinMetrics::record_group_duration`.
    pub fn group_duration_add(&self, group_path: &str, duration_ms: f64) {
        let mut tree = self.group_tree.lock().unwrap();
        let segs = group_path_segments(group_path);
        let node = tree.navigate_or_create(&segs);
        node.group_duration.record(duration_ms);
    }

    // --- Snapshot for summary output ---

    /// Metric totals and declared submetrics, for thresholds and summaries.
    pub fn snapshot(&self, duration_secs: f64) -> MetricsSnapshot {
        let mut snapshot = MetricsSnapshot::default();
        for (name, family) in self.merged(|shard| &shard.counters).iter() {
            for (name, c) in family.reported(name) {
                let rate = c.per_second(duration_secs);
                snapshot.counters.push((name, c.value, rate));
            }
        }
        for (name, family) in self.gauges.lock().unwrap().iter() {
            for (name, g) in family.reported(name) {
                snapshot.gauges.push((name, g.value, g.min, g.max));
            }
        }
        for (name, family) in self.merged(|shard| &shard.rates).iter() {
            for (name, r) in family.reported(name) {
                snapshot.rates.push((name, r.rate(), r.passes, r.total));
            }
        }
        for (name, family) in self.merged(|shard| &shard.trends).iter() {
            for (name, t) in family.reported(name) {
                snapshot
                    .trend_histograms
                    .insert(name.clone(), t.histogram.clone());
                snapshot.trends.push((name, t.stats()));
            }
        }
        snapshot.counters.sort_by(|a, b| a.0.cmp(&b.0));
        snapshot.gauges.sort_by(|a, b| a.0.cmp(&b.0));
        snapshot.rates.sort_by(|a, b| a.0.cmp(&b.0));
        snapshot.trends.sort_by(|a, b| a.0.cmp(&b.0));
        snapshot.rate_names = self
            .kinds
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, kind)| **kind == MetricKind::Rate)
            .map(|(name, _)| name.clone())
            .collect();
        snapshot.group_tree = self.group_tree.lock().unwrap().snapshot();
        snapshot
    }

    /// Like [`Self::snapshot`], with the optional series for full tag sets. It
    /// carries their statistics but not their histograms.
    pub fn snapshot_with_tagged_series(&self, duration_secs: f64) -> MetricsSnapshot {
        let mut snapshot = self.snapshot(duration_secs);
        if self.tagged_series_limit == 0 {
            return snapshot;
        }
        let tagged = &mut snapshot.tagged;
        for (name, family) in self.merged(|shard| &shard.counters).iter() {
            for (id, c) in family.tagged(name) {
                let rate = c.per_second(duration_secs);
                tagged.counters.push((id, c.value, rate));
            }
        }
        for (name, family) in self.gauges.lock().unwrap().iter() {
            for (id, g) in family.tagged(name) {
                tagged.gauges.push((id, g.value, g.min, g.max));
            }
        }
        for (name, family) in self.merged(|shard| &shard.rates).iter() {
            for (id, r) in family.tagged(name) {
                tagged.rates.push((id, r.rate(), r.passes, r.total));
            }
        }
        for (name, family) in self.merged(|shard| &shard.trends).iter() {
            for (id, t) in family.tagged(name) {
                tagged.trends.push((id, t.stats()));
            }
        }
        tagged.counters.sort_by(|a, b| a.0.cmp(&b.0));
        tagged.gauges.sort_by(|a, b| a.0.cmp(&b.0));
        tagged.rates.sort_by(|a, b| a.0.cmp(&b.0));
        tagged.trends.sort_by(|a, b| a.0.cmp(&b.0));
        snapshot
    }
}

/// Convenience wrapper that holds an `Arc<MetricsRegistry>` and provides
/// methods matching the k6 built-in metric names.
#[derive(Clone)]
pub struct BuiltinMetrics {
    pub registry: Arc<MetricsRegistry>,
}

impl BuiltinMetrics {
    pub fn new() -> Self {
        Self::with_series([], 0)
    }

    /// See [`MetricsRegistry::with_series`].
    pub fn with_series<'a>(
        selectors: impl IntoIterator<Item = &'a str>,
        tagged_series_limit: usize,
    ) -> Self {
        Self {
            registry: Arc::new(MetricsRegistry::with_series(selectors, tagged_series_limit)),
        }
    }

    // --- Execution metrics ---

    pub fn set_vus(&self, count: u32) {
        self.registry.gauge_set("vus", count as f64);
    }

    pub fn set_vus_max(&self, count: u32) {
        self.registry.gauge_set("vus_max", count as f64);
    }

    pub fn record_iteration(&self, duration_ms: f64) {
        self.registry.counter_add("iterations", 1.0);
        self.registry.trend_add("iteration_duration", duration_ms);
    }

    pub fn record_dropped_iteration(&self) {
        self.registry.counter_add("dropped_iterations", 1.0);
    }

    /// Emit `count` dropped iterations in one sample. Upstream emits a single
    /// `dropped_iterations` metric sample per scenario carrying the total that
    /// never started (shared/per-vu maxDuration cutoff) or could not be
    /// allocated a VU (arrival-rate saturation). We mirror that: the executor
    /// computes the count, the caller emits it here.
    pub fn record_dropped_iterations(&self, count: u64) {
        if count > 0 {
            self.registry
                .counter_add("dropped_iterations", count as f64);
        }
    }

    // --- Check metrics ---

    /// Record a single check evaluation. Updates both the per-check registry
    /// (CG-1) for `root_group.checks` parity and the aggregate `checks` rate
    /// metric used by threshold expressions like `checks: ['rate>0.99']`. The
    /// two storages are independent on purpose — CG-3 can later derive the
    /// aggregate from tagged samples without disturbing per-check identity.
    pub fn record_check(&self, name: &str, group_path: &str, passed: bool) {
        self.registry.check_add(group_path, name, passed);
        self.registry.rate_add("checks", passed);
    }

    /// Register a group node at this path. Called on `group()` ENTRY by the
    /// JS bridge so the node exists in the tree even if the inner function
    /// records no metrics. Idempotent.
    pub fn register_group(&self, group_path: &str) {
        self.registry.group_register(group_path);
    }

    /// Record one `group(name, fn)` invocation's duration. CG-2: writes to
    /// the per-group node's `group_duration` trend AND the aggregate
    /// `group_duration` trend. The aggregate is kept for back-compat with
    /// existing thresholds like `group_duration: ['avg<200']`; the per-group
    /// stats are surfaced in the snapshot's group tree for future tagged
    /// submetric work (CG-3) and for end-of-run reporting.
    pub fn record_group_duration(&self, group_path: &str, duration_ms: f64) {
        self.registry.group_duration_add(group_path, duration_ms);
        self.registry.trend_add("group_duration", duration_ms);
    }

    // --- HTTP metrics ---

    pub fn record_http_request(&self, timings: &crate::traits::Timings, failed: bool) {
        self.record_http_request_tagged(timings, failed, &[]);
    }

    pub fn record_http_request_tagged(
        &self,
        timings: &crate::traits::Timings,
        failed: bool,
        tags: &[(String, String)],
    ) {
        self.record_http_timings(timings, Some(failed), &self.registry.tagged(tags));
    }

    /// Record a request and its traffic as of the time it completed. `failed` is
    /// `None` if nothing decides that, and then `http_req_failed` gets no sample.
    pub fn record_http_exchange(
        &self,
        exchange: &HttpExchange,
        failed: Option<bool>,
        tags: &[(String, String)],
    ) {
        let time = Some(exchange.completed_at);
        let context = Context {
            time,
            ..self.registry.tagged(tags)
        };
        self.record_http_timings(&exchange.timings, failed, &context);

        let untagged = Context {
            time,
            ..Default::default()
        };
        let reg = &self.registry;
        reg.record_counter("data_sent", exchange.data_sent as f64, &untagged);
        reg.record_counter("data_received", exchange.data_received as f64, &untagged);
    }

    fn record_http_timings(
        &self,
        timings: &crate::traits::Timings,
        failed: Option<bool>,
        context: &Context,
    ) {
        let reg = &self.registry;
        reg.record_counter("http_reqs", 1.0, context);
        // Upstream k6 semantic for http_req_failed: record the failure bool
        // directly. `passes` in the summary then = count of failed requests,
        // `fails` = count of non-failed, `rate` = failed/total (the failure
        // rate). Reversing this (recording !failed) inverts the rate and swaps
        // the passes/fails fields in --summary-export, breaking parity.
        if let Some(failed) = failed {
            reg.record_rate("http_req_failed", failed, context);
        }
        reg.record_trend("http_req_duration", timings.duration, context);
        reg.record_trend("http_req_blocked", timings.blocked, context);
        reg.record_trend("http_req_connecting", timings.connecting, context);
        reg.record_trend("http_req_tls_handshaking", timings.tls_handshaking, context);
        reg.record_trend("http_req_sending", timings.sending, context);
        reg.record_trend("http_req_waiting", timings.waiting, context);
        reg.record_trend("http_req_receiving", timings.receiving, context);
    }

    // --- WebSocket metrics ---

    pub fn record_ws_session(&self, duration_ms: f64, tags: &[(String, String)]) {
        self.registry.counter_add_tagged("ws_sessions", 1.0, tags);
        self.registry
            .trend_add_tagged("ws_session_duration", duration_ms, tags);
    }

    pub fn record_ws_connecting(&self, duration_ms: f64, tags: &[(String, String)]) {
        self.registry
            .trend_add_tagged("ws_connecting", duration_ms, tags);
    }

    pub fn record_ws_msg_sent(&self, tags: &[(String, String)]) {
        self.registry.counter_add_tagged("ws_msgs_sent", 1.0, tags);
    }

    pub fn record_ws_msg_received(&self, tags: &[(String, String)]) {
        self.registry
            .counter_add_tagged("ws_msgs_received", 1.0, tags);
    }

    pub fn record_ws_ping(&self, duration_ms: f64, tags: &[(String, String)]) {
        self.registry.trend_add_tagged("ws_ping", duration_ms, tags);
    }

    // --- gRPC metrics ---

    pub fn record_grpc_request(&self, duration_ms: f64, tags: &[(String, String)]) {
        self.registry.counter_add_tagged("grpc_reqs", 1.0, tags);
        self.registry
            .trend_add_tagged("grpc_req_duration", duration_ms, tags);
    }
}

impl Default for BuiltinMetrics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn record_http_feeds_every_declared_submetric() {
        let names = [
            "http_reqs",
            "http_req_failed",
            "http_req_duration",
            "http_req_blocked",
            "http_req_connecting",
            "http_req_tls_handshaking",
            "http_req_sending",
            "http_req_waiting",
            "http_req_receiving",
        ];
        let selectors = names.map(|name| format!("{name}{{status:200,method:GET}}"));
        let m = BuiltinMetrics::with_series(selectors.iter().map(String::as_str), 0);
        let timings = crate::traits::Timings::default();
        for status in ["200", "404"] {
            m.record_http_request_tagged(
                &timings,
                status == "404",
                &tags(&[("status", status), ("method", "GET")]),
            );
        }
        for (name, selector) in names.iter().zip(&selectors) {
            let count = |name: &str| match name.split('{').next().unwrap() {
                "http_reqs" => m.registry.counter_get(name) as u64,
                "http_req_failed" => m.registry.rate_get(name).2,
                _ => m.registry.trend_stats(name).unwrap().count,
            };
            assert_eq!(count(name), 2, "{name}");
            assert_eq!(count(selector), 1, "{selector}");
        }
    }

    /// The registry must not grow with tag values that nothing selects.
    #[test]
    fn unselected_tag_values_create_no_series() {
        let m = BuiltinMetrics::with_series(["http_req_duration{partition:7}"], 0);
        for partition in 0..1_000 {
            m.record_http_request_tagged(
                &crate::traits::Timings {
                    duration: partition as f64,
                    ..Default::default()
                },
                false,
                &tags(&[("partition", &partition.to_string())]),
            );
        }
        let snap = m.registry.snapshot_with_tagged_series(1.0);
        let names: Vec<_> = snap.trends.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names.len(), 8, "{names:?}");
        assert_eq!(snap.trend_histograms.len(), 8);
        assert!(snap.tagged.trends.is_empty());
        assert_eq!(snap.counters, [("http_reqs".to_string(), 1_000.0, 1_000.0)]);
        let selected = m
            .registry
            .trend_stats("http_req_duration{partition:7}")
            .unwrap();
        assert_eq!((selected.count, selected.avg), (1, 7.0));
    }

    #[test]
    fn tagged_series_past_the_limit_are_aggregated_visibly() {
        let reg = MetricsRegistry::with_series(["hits{id:9}"], 3);
        for id in 0..10 {
            reg.counter_add_tagged("hits", 2.0, &tags(&[("id", &id.to_string())]));
        }
        // A series that already exists keeps counting after the limit.
        reg.counter_add_tagged("hits", 2.0, &tags(&[("id", "0")]));

        let snap = reg.snapshot_with_tagged_series(1.0);
        let series: Vec<_> = snap
            .tagged
            .counters
            .iter()
            .map(|(id, value, _)| {
                let (k, v) = id.tags.first_key_value().unwrap();
                (k.as_str(), v.as_str(), *value)
            })
            .collect();
        assert_eq!(
            series,
            [
                ("id", "0", 4.0),
                ("id", "1", 2.0),
                ("id", "2", 2.0),
                ("k6rs_overflow", "true", 14.0)
            ]
        );
        assert_eq!(reg.overflowed_samples(), 7);
        // Thresholds do not depend on the optional series.
        assert_eq!(reg.counter_get("hits"), 22.0);
        assert_eq!(reg.counter_get("hits{id:9}"), 2.0);
        assert!(reg.snapshot(1.0).tagged.counters.is_empty());
    }

    #[test]
    fn tag_values_with_separators_do_not_merge_series() {
        let reg = MetricsRegistry::with_series([], 10);
        reg.counter_add_tagged("hits", 1.0, &tags(&[("a", "1,b:2")]));
        reg.counter_add_tagged("hits", 1.0, &tags(&[("a", "1"), ("b", "2")]));
        // The same tags in another order, and a repeated key, are the same series.
        reg.counter_add_tagged("hits", 1.0, &tags(&[("b", "2"), ("a", "1")]));
        reg.counter_add_tagged("hits", 1.0, &tags(&[("a", "0"), ("b", "2"), ("a", "1")]));
        let series: Vec<_> = reg
            .snapshot_with_tagged_series(1.0)
            .tagged
            .counters
            .into_iter()
            .map(|(id, count, _)| (id.tags.into_iter().collect::<Vec<_>>(), count))
            .collect();
        assert_eq!(
            series,
            [
                (tags(&[("a", "1"), ("b", "2")]), 3.0),
                (tags(&[("a", "1,b:2")]), 1.0),
            ]
        );
    }

    #[test]
    fn gauges_track_negative_extremes() {
        let reg = MetricsRegistry::new();
        for value in [-1.0, -5.0, 3.0] {
            reg.gauge_set("g", value);
        }
        assert_eq!(reg.snapshot(1.0).gauges, [("g".into(), 3.0, -5.0, 3.0)]);
    }

    #[test]
    fn samples_of_all_threads_add_up() {
        const THREADS: usize = 40;
        const SELECTED: &str = "http_req_duration{status:200}";
        let metrics = BuiltinMetrics::with_series([SELECTED], 0);
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let metrics = &metrics;
                scope.spawn(move || {
                    let status = if thread % 4 == 0 { "500" } else { "200" };
                    for ms in 1..=100 {
                        let timings = crate::traits::Timings {
                            duration: f64::from(ms),
                            ..Default::default()
                        };
                        let tags = tags(&[("status", status)]);
                        metrics.record_http_request_tagged(&timings, status == "500", &tags);
                    }
                });
            }
        });

        let registry = &metrics.registry;
        assert_eq!(registry.counter_get("http_reqs"), 4000.0);
        assert_eq!(registry.rate_get("http_req_failed"), (0.25, 1000, 4000));
        let snapshot = registry.snapshot(2.0);
        let reqs = snapshot.counters.iter().find(|c| c.0 == "http_reqs");
        assert_eq!(reqs.unwrap().2, 2000.0);
        for (name, count) in [("http_req_duration", 4000), (SELECTED, 3000)] {
            let matching: Vec<_> = snapshot.trends.iter().filter(|t| t.0 == name).collect();
            let [(_, stats)] = matching[..] else {
                panic!("{name}: {matching:?}");
            };
            assert_eq!((stats.count, stats.min, stats.max), (count, 1.0, 100.0));
            assert_eq!((stats.avg, stats.med), (50.5, 50.5));
            assert_eq!(snapshot.trend_histograms[name].count(), count);
        }
    }

    #[test]
    fn counter_basic() {
        let reg = MetricsRegistry::new();
        reg.counter_add("http_reqs", 1.0);
        reg.counter_add("http_reqs", 1.0);
        reg.counter_add("http_reqs", 5.0);
        assert_eq!(reg.counter_get("http_reqs"), 7.0);
    }

    #[test]
    fn gauge_basic() {
        let reg = MetricsRegistry::new();
        reg.gauge_set("vus", 10.0);
        assert!((reg.gauge_get("vus") - 10.0).abs() < 0.01);
        reg.gauge_set("vus", 5.0);
        assert!((reg.gauge_get("vus") - 5.0).abs() < 0.01);
    }

    #[test]
    fn rate_basic() {
        let reg = MetricsRegistry::new();
        reg.rate_add("checks", true);
        reg.rate_add("checks", true);
        reg.rate_add("checks", false);

        let (rate, passes, total) = reg.rate_get("checks");
        assert_eq!(passes, 2);
        assert_eq!(total, 3);
        assert!((rate - 0.6667).abs() < 0.01);
    }

    #[test]
    fn trend_basic() {
        let reg = MetricsRegistry::new();
        reg.trend_add("http_req_duration", 100.0);
        reg.trend_add("http_req_duration", 200.0);
        reg.trend_add("http_req_duration", 300.0);

        let stats = reg.trend_stats("http_req_duration").unwrap();
        assert_eq!(stats.count, 3);
        assert!((stats.avg - 200.0).abs() < 0.01);
        assert!((stats.min - 100.0).abs() < 0.01);
        assert!((stats.max - 300.0).abs() < 0.01);
    }

    #[test]
    fn trend_percentiles() {
        let reg = MetricsRegistry::new();
        // Add 100 values from 1 to 100
        for i in 1..=100 {
            reg.trend_add("latency", i as f64);
        }

        let stats = reg.trend_stats("latency").unwrap();
        assert_eq!(stats.count, 100);
        assert!((stats.avg - 50.5).abs() < 0.1);
        assert!((stats.min - 1.0).abs() < 0.01);
        assert!((stats.max - 100.0).abs() < 0.01);
        // p50 ≈ 50, p90 ≈ 90, p95 ≈ 95, p99 ≈ 99
        assert!((stats.med - 50.0).abs() < 2.0);
        assert!((stats.p90 - 90.0).abs() < 2.0);
        assert!((stats.p95 - 95.0).abs() < 2.0);
        assert!((stats.p99 - 99.0).abs() < 2.0);
    }

    #[test]
    fn snapshot_resolves_arbitrary_percentile_via_histogram() {
        // P0.1 regression: before this change, only p90/p95 were precomputed;
        // any other percentile snapped to p95 in threshold evaluation. The
        // snapshot now carries the cloned histogram so arbitrary p(x)
        // queries return the real value.
        let reg = MetricsRegistry::new();
        for i in 1..=1000 {
            reg.trend_add("latency", i as f64);
        }
        let snap = reg.snapshot(1.0);

        // Direct query through the new snapshot_percentile_ms helper.
        let p33 = super::snapshot_percentile_ms(&snap, "latency", 33.0).unwrap();
        let p99 = super::snapshot_percentile_ms(&snap, "latency", 99.0).unwrap();
        let p999 = super::snapshot_percentile_ms(&snap, "latency", 99.9).unwrap();

        assert!((p33 - 330.0).abs() < 5.0, "p(33) ≈ 330, got {p33}");
        assert!((p99 - 990.0).abs() < 5.0, "p(99) ≈ 990, got {p99}");
        assert!((p999 - 999.0).abs() < 5.0, "p(99.9) ≈ 999, got {p999}");

        // Sanity: querying an unknown metric returns None (caller can decide
        // how to handle missing trends — current threshold code falls back
        // to 0.0 for any unknown metric).
        assert!(super::snapshot_percentile_ms(&snap, "missing", 50.0).is_none());
    }

    #[test]
    fn snapshot_percentile_on_empty_histogram_is_zero() {
        // All-zero recording leaves the histogram empty (after the (c) fix
        // — sub-µs samples are excluded). The snapshot helper must report
        // 0.0 rather than panicking or returning a phantom 1µs.
        let reg = MetricsRegistry::new();
        for _ in 0..10 {
            reg.trend_add("phase_zero", 0.0);
        }
        let snap = reg.snapshot(1.0);
        let p99 = super::snapshot_percentile_ms(&snap, "phase_zero", 99.0).unwrap();
        assert_eq!(p99, 0.0);
    }

    #[test]
    fn snapshot_sorted() {
        let reg = MetricsRegistry::new();
        reg.counter_add("z_counter", 1.0);
        reg.counter_add("a_counter", 2.0);
        reg.trend_add("z_trend", 10.0);
        reg.trend_add("a_trend", 20.0);

        let snap = reg.snapshot(1.0);
        assert_eq!(snap.counters[0].0, "a_counter");
        assert_eq!(snap.counters[1].0, "z_counter");
        assert_eq!(snap.trends[0].0, "a_trend");
        assert_eq!(snap.trends[1].0, "z_trend");
    }

    #[test]
    fn builtin_metrics_http() {
        let m = BuiltinMetrics::new();
        let timings = crate::traits::Timings {
            duration: 150.0,
            waiting: 120.0,
            receiving: 25.0,
            sending: 5.0,
            ..Default::default()
        };

        m.record_http_request(&timings, false);
        m.record_http_request(&timings, false);
        m.record_http_request(&timings, true); // failed

        assert_eq!(m.registry.counter_get("http_reqs"), 3.0);

        // Upstream-compatible: 1 failed out of 3 → failure rate = 1/3.
        let (fail_rate, passes, total) = m.registry.rate_get("http_req_failed");
        assert!(
            (fail_rate - 0.3333).abs() < 0.01,
            "fail rate should be 1/3, got {fail_rate}"
        );
        assert_eq!(passes, 1, "passes = number of failed requests");
        assert_eq!(total, 3);

        let stats = m.registry.trend_stats("http_req_duration").unwrap();
        assert_eq!(stats.count, 3);
        assert!((stats.avg - 150.0).abs() < 0.01);
    }

    #[test]
    fn trend_record_zero_does_not_pollute_percentiles() {
        // Regression for bug (c): TrendMetric.record() used to do
        //     let micros = (value_ms * 1000.0).max(1.0) as u64;
        // which mapped legitimate zero samples to 1µs in the histogram. A
        // phase that was never measured (e.g. http_req_blocked when reqwest
        // can't see it) recorded a stream of zeros that came out as
        // p50=p90=p95 = 0.001ms, flagged as drift against upstream's real
        // numbers. After the fix, zero samples are excluded from the
        // histogram entirely; aggregates remain honest.
        let mut t = TrendMetric::new();
        for _ in 0..100 {
            t.record(0.0);
        }
        let s = t.stats();
        assert_eq!(s.count, 100);
        assert_eq!(s.avg, 0.0);
        assert_eq!(s.min, 0.0);
        assert_eq!(s.max, 0.0);
        assert_eq!(s.med, 0.0, "previously was 0.001 (1µs floor)");
        assert_eq!(s.p90, 0.0, "previously was 0.001 (1µs floor)");
        assert_eq!(s.p95, 0.0, "previously was 0.001 (1µs floor)");
    }

    #[test]
    fn trend_records_real_values_in_percentiles() {
        // Companion check: non-zero recording still produces correct percentiles.
        let mut t = TrendMetric::new();
        for ms in 1..=100 {
            t.record(ms as f64);
        }
        let s = t.stats();
        assert_eq!(s.count, 100);
        assert!((s.avg - 50.5).abs() < 0.5);
        assert!((s.med - 50.0).abs() < 2.0);
        assert!((s.p90 - 90.0).abs() < 2.0);
        assert!((s.p95 - 95.0).abs() < 2.0);
    }

    #[test]
    fn zero_samples_count_in_percentiles() {
        let mut t = TrendMetric::new();
        for _ in 0..90 {
            t.record(0.0);
        }
        for _ in 0..10 {
            t.record(100.0);
        }
        let s = t.stats();
        assert_eq!(s.count, 100);
        assert!((s.avg - 10.0).abs() < 0.1, "avg = 1000/100 = 10ms");
        assert_eq!(s.med, 0.0);
        assert_eq!(s.p95, 100.0);
    }

    #[test]
    fn check_registry_keys_by_group_and_name() {
        // CG-1/CG-2 regression: per-check identity is `(group_path, name)`.
        // Two checks with the same name in different groups must remain
        // separate. CG-2 moves storage from a flat map onto the group tree
        // — the test now reads through the tree snapshot directly.
        let reg = MetricsRegistry::new();
        reg.check_add("", "status is 200", true);
        reg.check_add("::api", "status is 200", false);
        reg.check_add("::api", "status is 200", false);

        assert_eq!(reg.check_get("", "status is 200"), (1, 0));
        assert_eq!(reg.check_get("::api", "status is 200"), (0, 2));

        let snap = reg.snapshot(1.0);
        // Root holds the first check.
        assert_eq!(snap.group_tree.checks["status is 200"], (1, 0));
        // The api child holds the second one with the same name.
        let api = snap
            .group_tree
            .children
            .get("api")
            .expect("api group materialized by check_add navigation");
        assert_eq!(api.path, "::api");
        assert_eq!(api.checks["status is 200"], (0, 2));
    }

    #[test]
    fn check_registry_counts_passes_and_fails() {
        // CG-1 regression: passes and fails accumulate correctly under a
        // single key, and the aggregate `checks` rate metric (touched only
        // by BuiltinMetrics::record_check, not check_add) stays independent.
        let reg = MetricsRegistry::new();
        reg.check_add("", "ok", true);
        reg.check_add("", "ok", true);
        reg.check_add("", "ok", false);
        assert_eq!(reg.check_get("", "ok"), (2, 1));

        // check_add intentionally does NOT update the aggregate `checks` rate;
        // BuiltinMetrics::record_check owns parallel updates.
        let (_rate, _passes, total) = reg.rate_get("checks");
        assert_eq!(total, 0, "check_add must not touch the aggregate rate");
    }

    #[test]
    fn group_tree_navigates_to_nested_paths_on_check_add() {
        // CG-2 regression: check_add navigates the tree, creating
        // intermediate group nodes as it descends. The result is a real
        // tree, not a flat (path, name) → record map.
        let reg = MetricsRegistry::new();
        reg.check_add("::api::v2", "post ok", true);
        let snap = reg.snapshot(1.0);
        let api = snap
            .group_tree
            .children
            .get("api")
            .expect("api node created");
        assert_eq!(api.path, "::api");
        assert!(api.checks.is_empty(), "api group has no direct check");
        let v2 = api.children.get("v2").expect("v2 child created");
        assert_eq!(v2.path, "::api::v2");
        assert_eq!(v2.checks["post ok"], (1, 0));
    }

    #[test]
    fn group_register_is_idempotent_and_materializes_without_checks() {
        // CG-2 invariant: group_register can be called on every group()
        // entry — repeatedly, even for paths that already exist — and the
        // tree converges to the same shape. A group-only call (no inner
        // check) must still produce a snapshot node.
        let reg = MetricsRegistry::new();
        reg.group_register("::audit");
        reg.group_register("::audit"); // idempotent
        reg.group_register("::audit::sub");
        reg.group_register(""); // empty path → no-op, must not panic

        let snap = reg.snapshot(1.0);
        let audit = snap
            .group_tree
            .children
            .get("audit")
            .expect("audit present");
        assert_eq!(audit.path, "::audit");
        assert!(audit.checks.is_empty());
        let sub = audit.children.get("sub").expect("nested sub present");
        assert_eq!(sub.path, "::audit::sub");
        // Root holds no checks and no children other than what we registered.
        assert!(snap.group_tree.checks.is_empty());
        assert_eq!(snap.group_tree.children.len(), 1);
    }

    #[test]
    fn group_duration_writes_per_node_and_aggregate() {
        // CG-2 regression: record_group_duration writes the per-group
        // TrendMetric on the tree node AND keeps updating the aggregate
        // `group_duration` trend in `trends` so existing thresholds keep
        // working. The two views are kept parallel.
        let m = BuiltinMetrics::new();
        m.record_group_duration("::api", 100.0);
        m.record_group_duration("::api", 200.0);
        m.record_group_duration("::audit", 50.0);

        let snap = m.registry.snapshot(1.0);

        // Per-node duration on api: avg 150ms, two samples.
        let api = snap.group_tree.children.get("api").unwrap();
        let api_dur = api.duration.as_ref().expect("api group_duration populated");
        assert_eq!(api_dur.count, 2);
        assert!((api_dur.avg - 150.0).abs() < 0.01);

        // Per-node duration on audit: 50ms, one sample.
        let audit = snap.group_tree.children.get("audit").unwrap();
        let audit_dur = audit.duration.as_ref().unwrap();
        assert_eq!(audit_dur.count, 1);
        assert!((audit_dur.avg - 50.0).abs() < 0.01);

        // Aggregate group_duration trend: 3 samples (api×2 + audit×1).
        let agg = snap
            .trends
            .iter()
            .find(|(n, _)| n == "group_duration")
            .map(|(_, s)| s.clone())
            .expect("aggregate group_duration present");
        assert_eq!(agg.count, 3);
        assert!((agg.avg - (100.0 + 200.0 + 50.0) / 3.0).abs() < 0.01);
    }

    #[test]
    fn group_with_no_duration_has_none_duration_field() {
        // CG-2: a group that was register_group'd but never had a duration
        // recorded (e.g. group entered but inner fn panicked before exit)
        // must surface as `duration: None`, not a phantom zero-trend stats.
        let reg = MetricsRegistry::new();
        reg.group_register("::pending");
        let snap = reg.snapshot(1.0);
        let pending = snap.group_tree.children.get("pending").unwrap();
        assert!(pending.duration.is_none());
    }

    #[test]
    fn builtin_record_check_updates_per_check_and_aggregate() {
        // CG-1: BuiltinMetrics::record_check is the single hot-path entry —
        // it must update both per-check storage and the aggregate `checks`
        // rate so threshold expressions on `checks: ['rate>X']` keep working
        // alongside the new per-check tree.
        let m = BuiltinMetrics::new();
        m.record_check("a", "", true);
        m.record_check("a", "", false);
        m.record_check("b", "", true);

        assert_eq!(m.registry.check_get("", "a"), (1, 1));
        assert_eq!(m.registry.check_get("", "b"), (1, 0));
        let (rate, passes, total) = m.registry.rate_get("checks");
        assert_eq!(total, 3);
        assert_eq!(passes, 2);
        assert!((rate - 2.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn http_req_failed_matches_upstream_semantics() {
        // Regression for bug (d): record_http_request_tagged previously
        // recorded `!failed`, inverting the rate and swapping the
        // passes/fails fields in --summary-export. After fix, passes
        // counts FAILED requests (per upstream's convention), fails counts
        // non-failed, rate is the failure rate.
        let m = BuiltinMetrics::new();
        let t = crate::traits::Timings::default();

        // All 10 succeed → 0% failure rate, 0 passes (= 0 failures), 10 fails.
        for _ in 0..10 {
            m.record_http_request(&t, false);
        }
        let (rate, passes, total) = m.registry.rate_get("http_req_failed");
        assert_eq!(rate, 0.0);
        assert_eq!(passes, 0);
        assert_eq!(total, 10);

        // 5 more, all fail → 5/15 = 33.3% failure rate.
        for _ in 0..5 {
            m.record_http_request(&t, true);
        }
        let (rate, passes, total) = m.registry.rate_get("http_req_failed");
        assert!((rate - 5.0 / 15.0).abs() < 1e-9);
        assert_eq!(passes, 5);
        assert_eq!(total, 15);
    }

    #[test]
    fn builtin_metrics_iterations() {
        let m = BuiltinMetrics::new();
        m.record_iteration(100.0);
        m.record_iteration(200.0);
        m.record_dropped_iteration();

        assert_eq!(m.registry.counter_get("iterations"), 2.0);
        assert_eq!(m.registry.counter_get("dropped_iterations"), 1.0);

        let stats = m.registry.trend_stats("iteration_duration").unwrap();
        assert_eq!(stats.count, 2);
        assert!((stats.avg - 150.0).abs() < 0.01);
    }

    #[test]
    fn concurrent_metric_access() {
        let reg = Arc::new(MetricsRegistry::new());
        let mut handles = vec![];

        for _ in 0..20 {
            let reg = Arc::clone(&reg);
            handles.push(std::thread::spawn(move || {
                for i in 0..100 {
                    reg.counter_add("http_reqs", 1.0);
                    reg.trend_add("http_req_duration", i as f64);
                    reg.rate_add("checks", i % 2 == 0);
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(reg.counter_get("http_reqs"), 2000.0);

        let stats = reg.trend_stats("http_req_duration").unwrap();
        assert_eq!(stats.count, 2000);

        let (_, passes, total) = reg.rate_get("checks");
        assert_eq!(total, 2000);
        assert_eq!(passes, 1000);
    }

    #[test]
    fn snapshot_with_rate() {
        let reg = MetricsRegistry::new();
        reg.counter_add("http_reqs", 100.0);

        let snap = reg.snapshot(10.0); // 10 seconds
        assert_eq!(snap.counters[0].1, 100.0); // value
        assert!((snap.counters[0].2 - 10.0).abs() < 0.01); // rate = 100/10
    }

    #[test]
    fn a_sample_feeds_each_selector_its_tags_satisfy() {
        let reg = MetricsRegistry::with_series(
            [
                "http_reqs{method:GET}",
                "http_reqs{status:200}",
                // Declared in a different order than samples and queries use.
                "http_reqs{status:500, method:GET}",
                "http_reqs{status:404}",
            ],
            0,
        );
        for (status, count) in [("200", 3.0), ("500", 7.0)] {
            reg.counter_add_tagged(
                "http_reqs",
                count,
                &tags(&[("status", status), ("method", "GET")]),
            );
        }
        assert_eq!(reg.counter_get("http_reqs"), 10.0);
        assert_eq!(reg.counter_get("http_reqs{method:GET}"), 10.0);
        assert_eq!(reg.counter_get("http_reqs{status:200}"), 3.0);
        assert_eq!(reg.counter_get("http_reqs{method:GET,status:500}"), 7.0);

        let snap = reg.snapshot(1.0);
        let names: Vec<_> = snap.counters.iter().map(|c| c.0.as_str()).collect();
        assert_eq!(
            names,
            [
                "http_reqs",
                "http_reqs{method:GET,status:500}",
                "http_reqs{method:GET}",
                "http_reqs{status:200}"
            ],
            "one series each, and none for a selector without samples"
        );
    }

    #[test]
    fn selectors_support_url_like_tag_values() {
        // Port of upstream ParseMetricName URL-ish tag value cases through the
        // actual registry path, not just parsing.
        let selectors = [
            "http_reqs{name:http://${}.com}",
            "http_reqs{url:ssh://github.com:grafana/k6}",
            "http_reqs{name:http://${}.com,url:ssh://github.com:grafana/k6}",
        ];
        let reg = MetricsRegistry::with_series(selectors, 0);
        reg.counter_add_tagged(
            "http_reqs",
            3.0,
            &tags(&[
                ("name", "http://${}.com"),
                ("url", "ssh://github.com:grafana/k6"),
            ]),
        );
        for selector in selectors {
            assert_eq!(reg.counter_get(selector), 3.0, "{selector}");
        }
    }

    #[test]
    fn dropped_iterations_metric_accumulates_bulk_count() {
        // The dropped_iterations metric must actually be emittable in bulk —
        // upstream emits the per-scenario total as one sample. Before the fix
        // record_dropped_iterations had no production path and the metric was
        // never emitted at all.
        let m = BuiltinMetrics::new();
        m.record_dropped_iterations(7);
        m.record_dropped_iterations(0); // no-op, must not add a phantom sample
        m.record_dropped_iterations(3);
        assert_eq!(m.registry.counter_get("dropped_iterations"), 10.0);
    }
}
