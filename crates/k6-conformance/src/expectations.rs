//! Per-script `expectations.toml` parsing.
//!
//! ```toml
//! [run]
//! expected_exit_code = 0
//! # Optional workload overrides. If set, forwarded as -u/-i/-d to BOTH binaries,
//! # superseding the script's inline `options`. Used to pin a workload independent
//! # of script intent — e.g. to isolate engine bugs from option-parsing bugs.
//! vus = 1
//! iterations = 10
//! duration = "10s"
//! # Requests the run may cut off: answered by the server, unreported by the client.
//! interrupted_requests = 0
//!
//! # Required. What the server must see, on each side. Nothing else may arrive.
//! [requests]
//! "GET /get" = 10                       # or { min = 148, max = 152 }
//!
//! # Required for scripts with thresholds: whether each one passes.
//! [thresholds."http_reqs"]
//! "count<5" = false
//!
//! [tolerances]
//! default_counter = "exact"      # or "relative:0.02" or "ignore"
//! default_trend   = "relative:0.05" # or "ignore"
//!
//! # `count` covers counters and rates, and sample counts unless `samples` is set.
//! # `rate` and `trend` are timings: they are reported but do not fail the run.
//! [tolerances.overrides]
//! "http_reqs"             = { count = "exact", rate = "relative:0.05" }
//! "data_sent"             = { count = "relative:0.10", samples = "ignore" }
//! "http_req_duration"     = { trend = "relative:0.05" }
//!
//! # Metrics that one side may lack. If both have them, they are compared.
//! [optional]
//! # metric = "reason"
//!
//! # Metrics that are not compared at all.
//! [known_drift]
//! # selector = "reason"
//! ```

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone)]
pub enum Tolerance {
    Exact,
    Relative(f64),
    Ignore,
}

impl Tolerance {
    fn parse(s: &str) -> Result<Self> {
        if s == "exact" {
            return Ok(Self::Exact);
        }
        if s == "ignore" {
            return Ok(Self::Ignore);
        }
        if let Some(rest) = s.strip_prefix("relative:") {
            let v: f64 = rest
                .parse()
                .context("relative tolerance must be a number")?;
            return Ok(Self::Relative(v));
        }
        anyhow::bail!("invalid tolerance: {s}")
    }
}

#[derive(Debug, Clone)]
pub struct ToleranceProfile {
    pub count: Tolerance,
    pub rate: Tolerance,
    pub trend: Tolerance,
    /// How many samples the metric has.
    pub samples: Tolerance,
}

/// An exact number or a range, both ends included.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Count {
    Exact(u64),
    Range { min: u64, max: u64 },
}

impl Count {
    pub fn contains(self, n: u64) -> bool {
        match self {
            Self::Exact(expected) => n == expected,
            Self::Range { min, max } => (min..=max).contains(&n),
        }
    }
}

impl std::fmt::Display for Count {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exact(n) => write!(f, "{n}"),
            Self::Range { min, max } => write!(f, "{min} to {max}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Expectations {
    pub expected_exit_code: i32,
    /// Override `options.vus` from the script. Forwarded as `-u N` to both binaries.
    pub vus: Option<u32>,
    /// Override `options.iterations`. Forwarded as `-i N` to both binaries.
    pub iterations: Option<u64>,
    /// Override duration. Forwarded as `-d D` to both binaries.
    pub duration: Option<String>,
    /// How many requests the end of the run may cut off.
    pub interrupted_requests: u64,
    /// Requests that the server must see, by method and path.
    pub requests: BTreeMap<String, Count>,
    /// Whether each threshold passes, by canonical metric selector and expression.
    pub thresholds: BTreeMap<String, BTreeMap<String, bool>>,
    default_counter: Tolerance,
    default_trend: Tolerance,
    overrides: BTreeMap<String, RawOverride>,
    optional: BTreeMap<String, String>,
    known_drift: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawOverride {
    count: Option<String>,
    rate: Option<String>,
    trend: Option<String>,
    samples: Option<String>,
}

impl Expectations {
    pub fn load(path: &Path) -> Result<Self> {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let parsed: RawExpectations = toml::from_str(&raw).context("parsing expectations.toml")?;

        let default_counter = Tolerance::parse(
            parsed
                .tolerances
                .default_counter
                .as_deref()
                .unwrap_or("exact"),
        )?;
        let default_trend = Tolerance::parse(
            parsed
                .tolerances
                .default_trend
                .as_deref()
                .unwrap_or("relative:0.05"),
        )?;

        // tolerance_for() falls back to the defaults, which must not hide a typo.
        let overrides = parsed.tolerances.overrides.unwrap_or_default();
        for (selector, o) in &overrides {
            for tolerance in [&o.count, &o.rate, &o.trend, &o.samples]
                .into_iter()
                .flatten()
            {
                Tolerance::parse(tolerance).with_context(|| format!("override of {selector}"))?;
            }
        }

        Ok(Self {
            expected_exit_code: parsed.run.expected_exit_code.unwrap_or(0),
            vus: parsed.run.vus,
            iterations: parsed.run.iterations,
            duration: parsed.run.duration,
            interrupted_requests: parsed.run.interrupted_requests,
            requests: parsed.requests,
            thresholds: parsed.thresholds,
            default_counter,
            default_trend,
            overrides,
            optional: parsed.optional,
            known_drift: parsed.known_drift.unwrap_or_default(),
        })
    }

    pub fn tolerance_for(&self, selector: &str) -> ToleranceProfile {
        let o = self.overrides.get(selector);
        let count = o
            .and_then(|o| o.count.as_deref())
            .and_then(|s| Tolerance::parse(s).ok())
            .unwrap_or_else(|| self.default_counter.clone());
        let rate = o
            .and_then(|o| o.rate.as_deref())
            .and_then(|s| Tolerance::parse(s).ok())
            .unwrap_or_else(|| self.default_trend.clone());
        let trend = o
            .and_then(|o| o.trend.as_deref())
            .and_then(|s| Tolerance::parse(s).ok())
            .unwrap_or_else(|| self.default_trend.clone());
        let samples = o
            .and_then(|o| o.samples.as_deref())
            .and_then(|s| Tolerance::parse(s).ok())
            .unwrap_or_else(|| count.clone());
        ToleranceProfile {
            count,
            rate,
            trend,
            samples,
        }
    }

    pub fn may_be_absent(&self, selector: &str) -> bool {
        self.optional.contains_key(selector)
    }

    pub fn is_known_drift(&self, selector: &str) -> bool {
        self.known_drift.contains_key(selector)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExpectations {
    requests: BTreeMap<String, Count>,
    #[serde(default)]
    thresholds: BTreeMap<String, BTreeMap<String, bool>>,
    #[serde(default)]
    optional: BTreeMap<String, String>,
    #[serde(default)]
    run: RawRun,
    #[serde(default)]
    tolerances: RawTolerances,
    #[serde(default)]
    known_drift: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawRun {
    expected_exit_code: Option<i32>,
    vus: Option<u32>,
    iterations: Option<u64>,
    duration: Option<String>,
    #[serde(default)]
    interrupted_requests: u64,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct RawTolerances {
    default_counter: Option<String>,
    default_trend: Option<String>,
    overrides: Option<BTreeMap<String, RawOverride>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_run_overrides() {
        let toml_text = r#"
            [run]
            expected_exit_code = 0
            vus = 5
            iterations = 50
            duration = "30s"

            [requests]
            "GET /get" = { min = 1, max = 2 }

            [tolerances]
            default_counter = "exact"
        "#;
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), toml_text).unwrap();
        let exp = Expectations::load(tmp.path()).unwrap();
        assert_eq!(exp.vus, Some(5));
        assert_eq!(exp.iterations, Some(50));
        assert_eq!(exp.duration.as_deref(), Some("30s"));
    }

    #[test]
    fn parses_basic_expectations() {
        let toml_text = r#"
            [run]
            expected_exit_code = 0

            [requests]
            "GET /get" = 10

            [tolerances]
            default_counter = "exact"
            default_trend = "ignore"

            [tolerances.overrides]
            "http_reqs" = { count = "exact", rate = "relative:0.10" }

            [known_drift]
            "summary.tag_breakdown" = "schema not yet expanded"
        "#;
        let tmp = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(tmp.path(), toml_text).unwrap();
        let exp = Expectations::load(tmp.path()).unwrap();
        assert_eq!(exp.expected_exit_code, 0);
        assert_eq!(exp.vus, None);
        assert_eq!(exp.iterations, None);
        assert!(exp.is_known_drift("summary.tag_breakdown"));
        assert!(matches!(exp.default_trend, Tolerance::Ignore));
        let tol = exp.tolerance_for("http_reqs");
        assert!(matches!(tol.count, Tolerance::Exact));
        assert!(matches!(tol.rate, Tolerance::Relative(v) if (v - 0.10).abs() < 1e-9));
        assert!(matches!(tol.samples, Tolerance::Exact));
    }

    /// A mistake in the file must not weaken the gate.
    #[test]
    fn rejects_incomplete_or_mistyped_files() {
        let load = |text: &str| {
            let tmp = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(tmp.path(), text).unwrap();
            Expectations::load(tmp.path())
        };
        assert!(load("[requests]\n").is_ok());
        for text in [
            "[run]\nexpected_exit_code = 0",
            "[requests]\n[threshold]\n",
            "[requests]\n[tolerances.overrides]\nx = { count = \"exactly\" }",
            "[requests]\n[tolerances.overrides]\nx = { counts = \"exact\" }",
            "[requests]\n\"GET /get\" = { min = 1 }",
        ] {
            assert!(load(text).is_err(), "{text}");
        }
    }
}
