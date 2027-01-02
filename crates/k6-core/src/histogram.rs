//! The distribution of a trend metric, for percentiles.

/// Bits of an `f64` below its bucket: each power of two has 2^10 buckets.
const DROPPED_BITS: u32 = 52 - 10;
const CHUNK: i32 = 64;

/// Counts samples of any sign and magnitude in logarithmic buckets.
///
/// A percentile interpolates linearly between the two samples nearest to its rank, as
/// in k6, but sees each sample rounded toward zero to the start of its bucket. So
/// - the relative error of a sample is below 2^-10 (0.1%),
/// - zero, integers up to 2048, the minimum and the maximum are exact, and
/// - rounding never moves a positive sample across such an integer: a sample of at
///   least 200 is not reported as less than 200.
///
/// Memory depends on the range of the samples, not their number: 8 KiB for each power
/// of two between them if they fill it.
#[derive(Debug, Clone)]
pub struct Histogram {
    /// Bucket index / `CHUNK` of each chunk, in ascending order. Few enough for binary
    /// search to beat a tree, and kept apart from the counts to share cache lines.
    ids: Vec<i32>,
    chunks: Vec<[u64; CHUNK as usize]>,
    count: u64,
    min: f64,
    max: f64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            ids: Vec::new(),
            chunks: Vec::new(),
            count: 0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }
}

/// Bucket 0 holds zeros, and the buckets of negative samples have negative indexes.
fn bucket(value: f64) -> i32 {
    // The sign bit is clear, so this has at most 21 bits.
    let magnitude = (value.abs().to_bits() >> DROPPED_BITS) as i32;
    if value < 0.0 { -magnitude } else { magnitude }
}

fn bucket_start(bucket: i32) -> f64 {
    let magnitude = f64::from_bits(u64::from(bucket.unsigned_abs()) << DROPPED_BITS);
    if bucket < 0 { -magnitude } else { magnitude }
}

impl Histogram {
    pub fn record(&mut self, value: f64) {
        let bucket = bucket(value);
        self.chunk(bucket.div_euclid(CHUNK))[bucket.rem_euclid(CHUNK) as usize] += 1;
        self.count += 1;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }

    /// Add the samples of another histogram, as if they had been recorded here.
    pub fn merge(&mut self, other: &Self) {
        for (id, counts) in other.ids.iter().zip(&other.chunks) {
            let chunk = self.chunk(*id);
            chunk.iter_mut().zip(counts).for_each(|(a, b)| *a += b);
        }
        self.count += other.count;
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }

    fn chunk(&mut self, id: i32) -> &mut [u64; CHUNK as usize] {
        let at = self.ids.partition_point(|other| *other < id);
        if self.ids.get(at) != Some(&id) {
            self.ids.insert(at, id);
            self.chunks.insert(at, [0; CHUNK as usize]);
        }
        &mut self.chunks[at]
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    /// 0 without samples.
    pub fn min(&self) -> f64 {
        if self.count == 0 { 0.0 } else { self.min }
    }

    /// 0 without samples.
    pub fn max(&self) -> f64 {
        if self.count == 0 { 0.0 } else { self.max }
    }

    /// The value at a percentile from 0 to 100, or 0 without samples.
    pub fn percentile(&self, percentile: f64) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let rank = (percentile / 100.0).clamp(0.0, 1.0) * (self.count - 1) as f64;
        let (lower, upper) = self.samples_at(rank.floor() as u64, rank.ceil() as u64);
        if lower == upper {
            return lower;
        }
        lower + (upper - lower) * rank.fract()
    }

    /// The samples at two ranks, `first <= second`, counted from 0.
    fn samples_at(&self, first: u64, second: u64) -> (f64, f64) {
        let mut seen = 0;
        let mut lower = None;
        for (id, counts) in self.ids.iter().zip(&self.chunks) {
            for (offset, count) in (0..).zip(counts.iter()) {
                seen += count;
                if seen <= first {
                    continue;
                }
                let sample = || self.round(id * CHUNK + offset);
                let lower = *lower.get_or_insert_with(sample);
                if seen > second {
                    // Rounding can move the first and the last sample.
                    let exact = |rank, sample| match rank {
                        0 => self.min,
                        rank if rank == self.count - 1 => self.max,
                        _ => sample,
                    };
                    return (exact(first, lower), exact(second, sample()));
                }
            }
        }
        (self.max, self.max)
    }

    fn round(&self, bucket: i32) -> f64 {
        bucket_start(bucket).clamp(self.min, self.max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn histogram(samples: &[f64]) -> Histogram {
        let mut histogram = Histogram::default();
        samples.iter().for_each(|s| histogram.record(*s));
        histogram
    }

    /// What k6 computes from all samples.
    fn exact(samples: &[f64], percentile: f64) -> f64 {
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let rank = percentile / 100.0 * (sorted.len() - 1) as f64;
        let (lower, upper) = (sorted[rank.floor() as usize], sorted[rank.ceil() as usize]);
        lower + (upper - lower) * rank.fract()
    }

    const PERCENTILES: [f64; 9] = [0.0, 1.0, 25.0, 50.0, 90.0, 95.0, 99.0, 99.9, 100.0];

    #[test]
    fn zeros_and_small_integers_are_exact() {
        let mut mixed = vec![0.0; 99];
        mixed.push(100.0);
        let integers: Vec<f64> = (0..=2048).map(f64::from).collect();
        for samples in [
            &[0.0, 0.0][..],
            &mixed,
            &integers,
            &[1.0, 2.0],
            &[-5.0, 3.0],
        ] {
            for p in PERCENTILES {
                let error = histogram(samples).percentile(p) - exact(samples, p);
                assert!(
                    error.abs() < 1e-9,
                    "p({p}) of {} samples: {error}",
                    samples.len()
                );
            }
        }
    }

    #[test]
    fn merging_equals_recording_everything_in_one() {
        let samples: Vec<f64> = (-500..5000).map(|i| f64::from(i) * 0.37).collect();
        let mut merged = Histogram::default();
        for part in samples.chunks(700) {
            merged.merge(&histogram(part));
            merged.merge(&Histogram::default());
        }
        let whole = histogram(&samples);
        assert_eq!(merged.count(), whole.count());
        for p in PERCENTILES {
            assert_eq!(merged.percentile(p), whole.percentile(p), "p({p})");
        }
    }

    #[test]
    fn a_repeated_sample_is_exact() {
        for value in [0.1, 0.0005, -0.3, 1e10, 1e300, 1e-300, f64::INFINITY] {
            for p in PERCENTILES {
                assert_eq!(histogram(&[value; 3]).percentile(p), value);
            }
        }
    }

    #[test]
    fn extremes_are_exact() {
        for samples in [[-1.1, 1.1], [-2.3, -1.1], [1.1, 2.3]] {
            let histogram = histogram(&samples);
            assert_eq!(histogram.percentile(0.0), samples[0]);
            assert_eq!(histogram.percentile(100.0), samples[1]);
        }
    }

    #[test]
    fn relative_error_is_bounded_at_any_magnitude() {
        for scale in [1e-9, 1e-4, 1.0, 1e5, 1e12, -1e-4, -1e5] {
            // Fractions spread over three powers of ten.
            let samples: Vec<f64> = (0..5000)
                .map(|i| scale * 10f64.powf(f64::from(i * 7919 % 5000) / 5000.0 * 3.0))
                .collect();
            let histogram = histogram(&samples);
            for p in PERCENTILES {
                let (actual, exact) = (histogram.percentile(p), exact(&samples, p));
                let error = ((actual - exact) / exact).abs();
                assert!(error < 1.0 / 1024.0, "{scale} p({p}): {actual} for {exact}");
            }
        }
    }

    #[test]
    fn samples_do_not_cross_an_integer_limit() {
        let histogram = histogram(&[200.01, 200.01, 200.02, 199.99]);
        assert!(histogram.percentile(50.0) >= 200.0);
        assert!(histogram.percentile(0.0) < 200.0);
    }

    #[test]
    fn no_samples_are_zero() {
        assert_eq!(histogram(&[]).percentile(95.0), 0.0);
    }
}
