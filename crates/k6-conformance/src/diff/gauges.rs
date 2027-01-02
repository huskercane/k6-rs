//! What can be compared about a gauge.
//!
//! A gauge that the script sets has the same samples in every run, so its last, lowest
//! and highest values must all agree. `vus` and `vus_max` are different: the engine
//! samples them on its own schedule (one engine once per second, another on every
//! change). Their sample counts are never comparable. The pool size that `vus_max`
//! reports is constant, so all its values are. For `vus` only the peak is: whether
//! the ramps and the idle end are sampled depends on that schedule.

use super::{DiffFinding, FindingKind, check_tolerance};
use crate::expectations::Tolerance;

/// Whether the engine, and not the script, decides when to sample the metric.
pub fn sampled_by_engine(name: &str) -> bool {
    matches!(name, "vus" | "vus_max")
}

/// `a` and `b` are `(value, min, max)`.
pub fn diff(selector: &str, a: (f64, f64, f64), b: (f64, f64, f64)) -> Vec<DiffFinding> {
    [("value", a.0, b.0), ("min", a.1, b.1), ("max", a.2, b.2)]
        .into_iter()
        .filter(|(field, ..)| selector != "vus" || *field == "max")
        .filter_map(|(field, a, b)| check_tolerance(field, a, b, &Tolerance::Exact))
        .map(|detail| DiffFinding {
            kind: FindingKind::Drift,
            selector: selector.into(),
            detail,
        })
        .collect()
}
