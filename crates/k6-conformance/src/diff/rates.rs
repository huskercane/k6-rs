//! Rates are compared as a numerator and a denominator. The quotient alone would hide
//! missing samples: 0 failures out of 9 requests and out of 10 are both 0%.

use super::{DiffFinding, FindingKind, check_tolerance};
use crate::expectations::ToleranceProfile;

/// `a` and `b` are `(rate, passes, fails)`.
pub fn diff(
    selector: &str,
    a: (f64, u64, u64),
    b: (f64, u64, u64),
    tol: &ToleranceProfile,
) -> Vec<DiffFinding> {
    [
        ("passes", a.1 as f64, b.1 as f64),
        ("total", (a.1 + a.2) as f64, (b.1 + b.2) as f64),
        ("rate", a.0, b.0),
    ]
    .into_iter()
    .filter_map(|(field, a, b)| check_tolerance(field, a, b, &tol.count))
    .map(|detail| DiffFinding {
        kind: FindingKind::Drift,
        selector: selector.into(),
        detail,
    })
    .collect()
}
