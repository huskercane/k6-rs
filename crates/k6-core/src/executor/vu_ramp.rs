//! The ramping-VUs schedule: how many VUs should be ACTIVE at time t for a
//! piecewise-linear VU-count ramp. JS-free and executor-agnostic — shared by the
//! sync `RampingVusExecutor` and the coroutine ramping-VUs executor (`k6_js::pool`)
//! so the active-count curve (and its round-not-truncate correctness) has one home.

use std::time::Duration;

use crate::config::Stage;

/// A piecewise-linear active-VU-count ramp. `timeline` holds one segment per stage
/// as `(stage_start, stage_end, from_vus, to_vus)`.
#[derive(Debug, Clone)]
pub struct VuRampSchedule {
    timeline: Vec<(Duration, Duration, u32, u32)>,
    total_duration: Duration,
}

impl VuRampSchedule {
    /// Build from a starting VU count and stages (each ramps linearly from the
    /// previous target to its own over its duration).
    pub fn new(start_vus: u32, stages: &[Stage]) -> Self {
        let mut timeline = Vec::with_capacity(stages.len());
        let mut offset = Duration::ZERO;
        let mut prev_target = start_vus;
        for stage in stages {
            let stage_end = offset + stage.duration;
            timeline.push((offset, stage_end, prev_target, stage.target));
            prev_target = stage.target;
            offset = stage_end;
        }
        Self {
            timeline,
            total_duration: offset,
        }
    }

    /// Total scheduled duration (sum of stage durations).
    pub fn total_duration(&self) -> Duration {
        self.total_duration
    }

    /// Desired active VU count at `elapsed`.
    ///
    /// Rounds, does NOT truncate: `as u32` floors, so a 0→5 ramp would hold one VU
    /// short for almost the whole ramp (4.9 → 4), costing VU-seconds and
    /// systematically under-running iterations vs upstream (measured ~12% short).
    /// Rounding tracks the intended linear count symmetrically up and down.
    pub fn interpolate(&self, elapsed: Duration) -> u32 {
        for &(stage_start, stage_end, from_vus, to_vus) in &self.timeline {
            if elapsed >= stage_start && elapsed < stage_end {
                let stage_duration = (stage_end - stage_start).as_secs_f64();
                let stage_elapsed = (elapsed - stage_start).as_secs_f64();
                let progress = stage_elapsed / stage_duration;
                return (from_vus as f64 + (to_vus as f64 - from_vus as f64) * progress).round()
                    as u32;
            }
        }
        0 // past all stages
    }

    /// The first time after `elapsed` at which [`Self::interpolate`] gives a
    /// different count, or the end of the schedule if it does not change again.
    ///
    /// Always later than `elapsed`, unless the schedule is over. Rounding can put
    /// this a moment before the change, so call it again if the count is the same.
    pub fn next_change(&self, elapsed: Duration) -> Duration {
        let count = self.interpolate(elapsed);
        let tick = Duration::from_nanos(1);
        for &(stage_start, stage_end, from_vus, to_vus) in &self.timeline {
            if elapsed >= stage_end {
                continue;
            }
            // A stage can also start with a different count than the last one had.
            if stage_start > elapsed && self.interpolate(stage_start) != count {
                return stage_start;
            }
            let (from, to) = (from_vus as f64, to_vus as f64);
            // Counts round half up: N starts at N - 0.5 going up, and ends just
            // after it going down.
            let edge = count as f64 + if to > from { 0.5 } else { -0.5 };
            let progress = (edge - from) / (to - from);
            // Not a number, infinite or out of range if this stage has no change.
            if !(0.0..1.0).contains(&progress) {
                continue;
            }
            let offset = (stage_end - stage_start).mul_f64(progress);
            let at = stage_start + offset + if to > from { Duration::ZERO } else { tick };
            if at < stage_end {
                return at.max(elapsed + tick);
            }
        }
        self.total_duration
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolate_linear_rounds_not_truncates() {
        let s = VuRampSchedule::new(0, &[Stage { duration: Duration::from_secs(10), target: 10 }]);
        assert_eq!(s.interpolate(Duration::ZERO), 0);
        assert_eq!(s.interpolate(Duration::from_secs(5)), 5);
        // 4.9 rounds to 5 (truncation would give 4 — the ~12% under-run bug).
        assert_eq!(s.interpolate(Duration::from_millis(4900)), 5);
        assert_eq!(s.interpolate(Duration::from_secs(10)), 0); // past stage
        assert_eq!(s.total_duration(), Duration::from_secs(10));
    }

    #[test]
    fn interpolate_multi_stage_up_hold_down() {
        let s = VuRampSchedule::new(
            0,
            &[
                Stage { duration: Duration::from_secs(10), target: 10 }, // up
                Stage { duration: Duration::from_secs(10), target: 10 }, // hold
                Stage { duration: Duration::from_secs(10), target: 0 },  // down
            ],
        );
        assert_eq!(s.interpolate(Duration::from_secs(5)), 5);
        assert_eq!(s.interpolate(Duration::from_secs(15)), 10);
        assert_eq!(s.interpolate(Duration::from_secs(25)), 5);
        assert_eq!(s.total_duration(), Duration::from_secs(30));
    }

    /// Following `next_change` visits every count that frequent sampling sees, at
    /// the time it starts, and wakes up once per change.
    #[test]
    fn next_change_visits_every_count_once() {
        let stages = |list: &[(u64, u32)]| -> Vec<Stage> {
            let stage = |&(ms, target)| Stage {
                duration: Duration::from_millis(ms),
                target,
            };
            list.iter().map(stage).collect()
        };
        for (start, list) in [
            (0, &[(1_000, 10), (1_000, 10), (1_000, 0)][..]),
            (3, &[(500, 3), (0, 9), (500, 9), (700, 2)][..]),
            (7, &[(1_000, 0), (1_000, 0), (1_000, 5)][..]),
            (0, &[(0, 4), (1_000, 4), (0, 0), (1_000, 0)][..]),
        ] {
            let schedule = VuRampSchedule::new(start, &stages(list));
            let total = schedule.total_duration();
            let mut sampled = vec![(Duration::ZERO, schedule.interpolate(Duration::ZERO))];
            let step = Duration::from_micros(100);
            let mut at = Duration::ZERO;
            while at < total {
                let count = schedule.interpolate(at);
                if count != sampled.last().unwrap().1 {
                    sampled.push((at, count));
                }
                at += step;
            }

            let mut visited = vec![sampled[0]];
            let mut wakeups = 0;
            let mut at = Duration::ZERO;
            loop {
                let next = schedule.next_change(at);
                assert!(next > at, "{list:?}: no progress at {at:?}");
                at = next;
                if at >= total {
                    break;
                }
                wakeups += 1;
                let count = schedule.interpolate(at);
                if count != visited.last().unwrap().1 {
                    visited.push((at, count));
                }
            }

            assert_eq!(visited.len(), sampled.len(), "{list:?}: {visited:?}");
            for (v, s) in visited.iter().zip(&sampled) {
                assert_eq!(v.1, s.1, "{list:?}");
                assert!(v.0.abs_diff(s.0) <= step, "{list:?}: {v:?} {s:?}");
            }
            // Rounding may cost an extra wakeup at a change, but no more.
            assert!(wakeups <= 2 * sampled.len(), "{list:?}: {wakeups} wakeups");
            assert_eq!(schedule.next_change(total), total);
        }
    }
}
