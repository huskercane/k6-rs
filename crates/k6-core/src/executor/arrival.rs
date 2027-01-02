//! The arrival-rate curve: a JS-free, executor-agnostic model of *how many
//! iterations should have started by time t* for a piecewise-linear rate schedule.
//!
//! This is the single source of truth for the arrival integral. Both the sync
//! `RampingArrivalRateExecutor` and the coroutine arrival-rate coordinator
//! (`k6_js::pool`) consume it, so the k-th arrival's scheduled position is
//! identical by construction — arrival-instant parity is structural, not
//! re-derived. Constant-arrival-rate is the degenerate case of one flat stage
//! ([`ArrivalCurve::constant`]).

use std::time::Duration;

use crate::config::Stage;

/// A piecewise-linear arrival-rate schedule. `timeline` holds one segment per
/// stage as `(stage_start, stage_end, from_rate, to_rate)` where rates are in
/// iterations per `time_unit`.
#[derive(Debug, Clone)]
pub struct ArrivalCurve {
    timeline: Vec<(Duration, Duration, f64, f64)>,
    total_duration: Duration,
    time_unit_secs: f64,
}

impl ArrivalCurve {
    /// Build from a starting rate and a list of stages (each ramps linearly from
    /// the previous rate to its `target` over its `duration`).
    pub fn new(start_rate: f64, stages: &[Stage], time_unit: Duration) -> Self {
        let mut timeline = Vec::with_capacity(stages.len());
        let mut offset = Duration::ZERO;
        let mut prev_rate = start_rate;
        for stage in stages {
            let stage_end = offset + stage.duration;
            timeline.push((offset, stage_end, prev_rate, stage.target as f64));
            prev_rate = stage.target as f64;
            offset = stage_end;
        }
        Self {
            timeline,
            total_duration: offset,
            time_unit_secs: time_unit.as_secs_f64(),
        }
    }

    /// Constant-arrival-rate: a single flat stage at `rate` per `time_unit` for
    /// `duration`. The integral is then simply `rate * elapsed / time_unit`, so a
    /// coordinator driving off this curve dispatches exactly as a fixed-interval
    /// ticker would — one code path for both arrival executors.
    pub fn constant(rate: u32, time_unit: Duration, duration: Duration) -> Self {
        Self::new(
            rate as f64,
            &[Stage {
                duration,
                target: rate,
            }],
            time_unit,
        )
    }

    /// Total scheduled duration of the curve (sum of stage durations).
    pub fn total_duration(&self) -> Duration {
        self.total_duration
    }

    /// Cumulative number of arrivals that should have started by `elapsed` — the
    /// definite integral of the piecewise-linear rate curve from 0 to `elapsed`,
    /// in iterations.
    ///
    /// Within a stage the rate moves linearly from `from_rate` to `to_rate` (per
    /// time unit), so the area over a partial stage of length `u` is
    /// `from_rate*u + (to_rate - from_rate) * u^2 / (2 * stage_dur)`. Summing the
    /// fully/partially elapsed stages and dividing by the time unit gives the exact
    /// expected iteration count at `elapsed`. Integrating (rather than sampling the
    /// instantaneous rate and sleeping `1/rate`) is what removes the ~8%
    /// under-dispatch bias on ramps.
    pub fn expected_arrivals(&self, elapsed: Duration) -> f64 {
        let mut area = 0.0; // ∫ rate_in_time_unit dt
        for &(stage_start, stage_end, from_rate, to_rate) in &self.timeline {
            if elapsed <= stage_start {
                break;
            }
            let stage_dur = (stage_end - stage_start).as_secs_f64();
            if stage_dur <= 0.0 {
                continue;
            }
            let u = (elapsed.min(stage_end) - stage_start).as_secs_f64();
            area += from_rate * u + (to_rate - from_rate) * u * u / (2.0 * stage_dur);
        }
        area / self.time_unit_secs
    }

    /// When arrival number `n` (counting from 1) is due: the earliest time at which
    /// [`Self::expected_arrivals`] reaches `n`. `None` if the curve ends first.
    ///
    /// This only says how long to wait. `expected_arrivals` decides how many
    /// arrivals are due, because rounding can put this a moment off.
    pub fn arrival_time(&self, n: u64) -> Option<Duration> {
        // Area still to cover, in the units of `expected_arrivals`' integral.
        let mut left = n as f64 * self.time_unit_secs;
        for &(stage_start, stage_end, from_rate, to_rate) in &self.timeline {
            let stage_dur = (stage_end - stage_start).as_secs_f64();
            let area = (from_rate + to_rate) / 2.0 * stage_dur;
            if area <= 0.0 {
                continue;
            }
            if left > area {
                left -= area;
                continue;
            }
            // Solve `slope/2 * u^2 + from_rate * u = left` for u. This form of the
            // root also holds for a flat stage, where the slope is zero.
            let slope = (to_rate - from_rate) / stage_dur;
            let root = (from_rate * from_rate + 2.0 * slope * left).max(0.0).sqrt();
            let u = (2.0 * left / (from_rate + root)).min(stage_dur);
            // Round up, so that the arrival is due at the returned time.
            let nanos = Duration::from_nanos((u * 1e9).ceil() as u64 + 1);
            return Some((stage_start + nanos).min(stage_end));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_arrivals_integrates_the_ramp() {
        // Constant 50/s for 1s → exactly 50 (rectangle).
        let flat = ArrivalCurve::new(
            50.0,
            &[Stage { duration: Duration::from_secs(1), target: 50 }],
            Duration::from_secs(1),
        );
        assert!((flat.expected_arrivals(Duration::from_secs(1)) - 50.0).abs() < 1e-9);

        // Linear ramp 0→100/s over 2s → triangle = 100; halfway (1s) → 25.
        let ramp = ArrivalCurve::new(
            0.0,
            &[Stage { duration: Duration::from_secs(2), target: 100 }],
            Duration::from_secs(1),
        );
        assert!((ramp.expected_arrivals(Duration::from_secs(2)) - 100.0).abs() < 1e-9);
        assert!((ramp.expected_arrivals(Duration::from_secs(1)) - 25.0).abs() < 1e-9);

        // 0→50→50→0 (2s,1s,2s) = triangle+rect+triangle = 150.
        let multi = ArrivalCurve::new(
            0.0,
            &[
                Stage { duration: Duration::from_secs(2), target: 50 },
                Stage { duration: Duration::from_secs(1), target: 50 },
                Stage { duration: Duration::from_secs(2), target: 0 },
            ],
            Duration::from_secs(1),
        );
        assert!((multi.expected_arrivals(Duration::from_secs(5)) - 150.0).abs() < 1e-9);
        assert_eq!(multi.total_duration(), Duration::from_secs(5));
    }

    #[test]
    fn constant_curve_matches_flat_rate() {
        let c = ArrivalCurve::constant(50, Duration::from_secs(1), Duration::from_secs(2));
        // Flat 50/s → 50 by 1s, 100 by 2s.
        assert!((c.expected_arrivals(Duration::from_secs(1)) - 50.0).abs() < 1e-9);
        assert!((c.expected_arrivals(Duration::from_secs(2)) - 100.0).abs() < 1e-9);
    }

    /// Every arrival is due at `arrival_time` and not before, whatever the stage
    /// shapes. In particular none is due during a stage with a rate of zero.
    #[test]
    fn arrival_time_inverts_the_integral() {
        let stages = |list: &[(u64, u32)]| -> Vec<Stage> {
            let stage = |&(ms, target)| Stage {
                duration: Duration::from_millis(ms),
                target,
            };
            list.iter().map(stage).collect()
        };
        for (start_rate, list, unit_secs) in [
            (50.0, &[(2_000, 50)][..], 1),
            (0.0, &[(2_000, 100), (1_000, 100), (2_000, 0)][..], 1),
            // A pause, then a jump through a stage without a duration.
            (20.0, &[(1_000, 0), (5_000, 0), (0, 300), (1_000, 300)][..], 1),
            // Slower than one arrival per second.
            (30.0, &[(60_000, 30), (60_000, 5)][..], 60),
        ] {
            let curve = ArrivalCurve::new(start_rate, &stages(list), Duration::from_secs(unit_secs));
            let total = curve.total_duration();
            let count = curve.expected_arrivals(total) as u64;
            assert!(count > 0);
            let mut previous = Duration::ZERO;
            for n in 1..=count {
                let at = curve.arrival_time(n).expect("within the curve");
                assert!(at >= previous && at <= total, "{list:?} n={n} at={at:?}");
                // The rate is near zero at the end of a ramp down, where rounding
                // of the count moves the time the most.
                let slack = Duration::from_micros(5);
                assert!(curve.expected_arrivals(at + slack) >= n as f64, "{list:?} n={n}");
                let early = at.saturating_sub(slack);
                assert!(curve.expected_arrivals(early) < n as f64, "{list:?} n={n}");
                previous = at;
            }
            assert_eq!(curve.arrival_time(count + 2), None, "{list:?}");
        }
    }

    #[test]
    fn arrival_time_is_none_without_a_rate() {
        let idle = ArrivalCurve::constant(0, Duration::from_secs(1), Duration::from_secs(60));
        assert_eq!(idle.arrival_time(1), None);
        let empty = ArrivalCurve::new(10.0, &[], Duration::from_secs(1));
        assert_eq!(empty.arrival_time(1), None);
    }
}
