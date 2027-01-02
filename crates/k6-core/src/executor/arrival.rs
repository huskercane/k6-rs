//! The arrival-rate curve: a JS-free, executor-agnostic model of *how many
//! iterations should have started by time t* for a piecewise-linear rate schedule.
//!
//! This is the single source of truth for the arrival schedule. The arrival-rate
//! coordinator (`k6_js::pool`) asks [`ArrivalCurve::arrival_time`] when each arrival
//! is due. Constant-arrival-rate is the degenerate case of one flat stage
//! ([`ArrivalCurve::constant`]).

use std::time::Duration;

use crate::config::Stage;

/// One stage of an [`ArrivalCurve`], its rate moving linearly from `from_rate` to
/// `to_rate` (iterations per time unit).
#[derive(Debug, Clone)]
struct Segment {
    start: Duration,
    end: Duration,
    from_rate: u32,
    to_rate: u32,
    /// Twice the area under the curve from 0 to `start` and to `end`, in rate x
    /// nanoseconds. Doubling makes the area of a ramp a whole number, so these are
    /// exact, and which stage an arrival falls in does not depend on rounding.
    area_before: u128,
    area_after: u128,
}

/// A piecewise-linear arrival-rate schedule.
#[derive(Debug, Clone)]
pub struct ArrivalCurve {
    timeline: Vec<Segment>,
    total_duration: Duration,
    time_unit: Duration,
}

impl ArrivalCurve {
    /// Build from a starting rate and a list of stages (each ramps linearly from
    /// the previous rate to its `target` over its `duration`).
    ///
    /// # Panics
    ///
    /// If `time_unit` is zero. Every arrival would be due at once, without end.
    /// Reading the options rejects this.
    pub fn new(start_rate: u32, stages: &[Stage], time_unit: Duration) -> Self {
        assert!(!time_unit.is_zero(), "time_unit must be more than 0");
        let mut timeline = Vec::with_capacity(stages.len());
        let mut start = Duration::ZERO;
        let mut from_rate = start_rate;
        let mut area_before = 0;
        for stage in stages {
            let end = start + stage.duration;
            let to_rate = stage.target;
            let rates = u128::from(from_rate) + u128::from(to_rate);
            let area_after = area_before + rates * stage.duration.as_nanos();
            timeline.push(Segment {
                start,
                end,
                from_rate,
                to_rate,
                area_before,
                area_after,
            });
            (start, from_rate, area_before) = (end, to_rate, area_after);
        }
        Self {
            timeline,
            total_duration: start,
            time_unit,
        }
    }

    /// Constant-arrival-rate: a single flat stage at `rate` per `time_unit` for
    /// `duration`. The integral is then simply `rate * elapsed / time_unit`, so a
    /// coordinator driving off this curve dispatches exactly as a fixed-interval
    /// ticker would — one code path for both arrival executors.
    pub fn constant(rate: u32, time_unit: Duration, duration: Duration) -> Self {
        Self::new(
            rate,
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
    /// Exact at the end of each stage, and subject to rounding within one. To decide
    /// whether an arrival is due, use [`Self::arrival_time`].
    ///
    /// Within a stage the area over a partial stage of length `u` is
    /// `from_rate*u + (to_rate - from_rate) * u^2 / (2 * stage_dur)`. Integrating
    /// (rather than sampling the instantaneous rate and sleeping `1/rate`) is what
    /// removes the ~8% under-dispatch bias on ramps.
    pub fn expected_arrivals(&self, elapsed: Duration) -> f64 {
        // The stage that `elapsed` is in, or else the last one.
        let index = self.timeline.partition_point(|s| s.end < elapsed);
        let Some(stage) = self.timeline.get(index).or(self.timeline.last()) else {
            return 0.0;
        };
        let area = if elapsed >= stage.end {
            stage.area_after as f64
        } else {
            let (from, to) = (f64::from(stage.from_rate), f64::from(stage.to_rate));
            let u = (elapsed - stage.start).as_nanos() as f64;
            let length = (stage.end - stage.start).as_nanos() as f64;
            stage.area_before as f64 + 2.0 * from * u + (to - from) * u * u / length
        };
        area / (2 * self.time_unit.as_nanos()) as f64
    }

    /// When arrival number `n` (counting from 1) is due: the time at which the
    /// integral of the rate reaches `n`. `None` if the curve ends first.
    ///
    /// This alone decides which arrivals are due. Times never decrease as `n` grows.
    pub fn arrival_time(&self, n: u64) -> Option<Duration> {
        let needed = u128::from(n) * 2 * self.time_unit.as_nanos();
        let index = self.timeline.partition_point(|s| s.area_after < needed);
        let stage = self.timeline.get(index)?;
        if needed == stage.area_after {
            return Some(stage.end);
        }
        // Solve `slope * u^2 + 2 * from * u = left` for u. This form of the root also
        // holds for a flat stage, where the slope is zero.
        let left = (needed - stage.area_before) as f64;
        let (from, to) = (f64::from(stage.from_rate), f64::from(stage.to_rate));
        let slope = (to - from) / (stage.end - stage.start).as_nanos() as f64;
        let root = (from * from + slope * left).max(0.0).sqrt();
        let u = Duration::from_nanos((left / (from + root)).ceil() as u64);
        Some((stage.start + u).min(stage.end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_arrivals_integrates_the_ramp() {
        // Constant 50/s for 1s → exactly 50 (rectangle).
        let flat = ArrivalCurve::new(
            50,
            &[Stage { duration: Duration::from_secs(1), target: 50 }],
            Duration::from_secs(1),
        );
        assert!((flat.expected_arrivals(Duration::from_secs(1)) - 50.0).abs() < 1e-9);

        // Linear ramp 0→100/s over 2s → triangle = 100; halfway (1s) → 25.
        let ramp = ArrivalCurve::new(
            0,
            &[Stage { duration: Duration::from_secs(2), target: 100 }],
            Duration::from_secs(1),
        );
        assert!((ramp.expected_arrivals(Duration::from_secs(2)) - 100.0).abs() < 1e-9);
        assert!((ramp.expected_arrivals(Duration::from_secs(1)) - 25.0).abs() < 1e-9);

        // 0→50→50→0 (2s,1s,2s) = triangle+rect+triangle = 150.
        let multi = ArrivalCurve::new(
            0,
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
            (50, &[(2_000, 50)][..], 1),
            (0, &[(2_000, 100), (1_000, 100), (2_000, 0)][..], 1),
            // A pause, then a jump through a stage without a duration.
            (20, &[(1_000, 0), (5_000, 0), (0, 300), (1_000, 300)][..], 1),
            // Slower than one arrival per second.
            (30, &[(60_000, 30), (60_000, 5)][..], 60),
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

    fn stage(ms: u64, target: u32) -> Stage {
        Stage { duration: Duration::from_millis(ms), target }
    }

    /// An arrival that completes exactly where a stage ends is due there. Rounding
    /// must not push it past the zero-rate stage that follows.
    #[test]
    fn arrival_at_a_stage_boundary_is_due_there() {
        let second = Duration::from_secs(1);
        for (start_rate, list, count, at_ms) in [
            (1, &[stage(410, 1), stage(1_180, 0), stage(1_000, 0)][..], 1, 1_590),
            (10, &[stage(2_600, 0), stage(1_000, 0)][..], 13, 2_600),
        ] {
            let curve = ArrivalCurve::new(start_rate, list, second);
            let at = Duration::from_millis(at_ms);
            assert_eq!(curve.arrival_time(count), Some(at), "{list:?}");
            assert_eq!(curve.arrival_time(count + 1), None, "{list:?}");
            assert_eq!(curve.expected_arrivals(at), count as f64, "{list:?}");
            assert_eq!(curve.expected_arrivals(curve.total_duration()), count as f64);
        }
    }

    /// Both methods agree on how many arrivals a curve has, for many stage lengths.
    #[test]
    fn arrival_time_and_expected_arrivals_agree_on_the_count() {
        for first in (10..1_000).step_by(10) {
            for second in (10..1_000).step_by(70) {
                let list = [stage(first, 10), stage(second, 0), stage(1_000, 0)];
                let curve = ArrivalCurve::new(10, &list, Duration::from_secs(1));
                let count = curve.expected_arrivals(curve.total_duration()) as u64;
                let last = (1..).take_while(|&n| curve.arrival_time(n).is_some()).count();
                assert_eq!(last as u64, count, "{list:?}");
                // 10/s, then half of that on average. In units of 1/200 arrival.
                assert_eq!(count, (2 * first + second) / 200, "{list:?}");
            }
        }
    }

    #[test]
    #[should_panic(expected = "time_unit must be more than 0")]
    fn a_zero_time_unit_is_refused() {
        ArrivalCurve::constant(0, Duration::ZERO, Duration::from_secs(1));
    }

    #[test]
    fn arrival_time_is_none_without_a_rate() {
        let idle = ArrivalCurve::constant(0, Duration::from_secs(1), Duration::from_secs(60));
        assert_eq!(idle.arrival_time(1), None);
        let empty = ArrivalCurve::new(10, &[], Duration::from_secs(1));
        assert_eq!(empty.arrival_time(1), None);
    }
}
