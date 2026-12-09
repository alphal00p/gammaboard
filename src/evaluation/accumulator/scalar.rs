use super::{Accumulator, IngestScalar};
use crate::core::{AccumulatorMomentConfig, DiscreteProjectionConfig, EngineError};
use crate::evaluation::batch::{DiagnosticSample, Point, SampleEvaluation};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::discrete_bins::{DiscreteProjectionBinState, upsert_scalar_discrete_bin};

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct ScalarAccumulatorState {
    pub discrete_projections: Option<DiscreteProjectionConfig>,
    pub moments: AccumulatorMomentConfig,
    pub count: i64,
    pub sum_weighted_value: f64,
    pub sum_abs: f64,
    pub sum_sq: f64,
    pub sum_cu: f64,
    pub sum_four: f64,
    /// Absolute third raw moment, recorded when moments=4 (zero otherwise).
    pub sum_abs_cu: f64,
    #[serde(default)]
    pub max_weighted_positive: f64,
    #[serde(default)]
    pub max_weighted_negative: f64,
    pub max_weighted_positive_sample: Option<DiagnosticSample>,
    pub max_weighted_negative_sample: Option<DiagnosticSample>,
    #[serde(default)]
    pub discrete_bins: BTreeMap<String, DiscreteProjectionBinState>,
    #[serde(default)]
    pub discrete_bins_overflow_count: usize,
}

impl ScalarAccumulatorState {
    pub fn from_config(
        discrete_projections: Option<DiscreteProjectionConfig>,
        moments: AccumulatorMomentConfig,
    ) -> Self {
        Self {
            discrete_projections,
            moments,
            ..Self::default()
        }
    }

    pub fn plain() -> Self {
        Self::default()
    }

    pub fn add_sample(&mut self, value: f64, point: &Point) -> Result<(), EngineError> {
        self.add_sample_with_details(value, point, None, None)
    }

    pub(crate) fn add_sample_with_details(
        &mut self,
        value: f64,
        point: &Point,
        evaluation: Option<&SampleEvaluation>,
        stratum: Option<crate::evaluation::batch::StratumPair<'_>>,
    ) -> Result<(), EngineError> {
        let sums = self.sums_with_sample(value, point)?;
        if !point.discrete.is_empty() {
            upsert_scalar_discrete_bin(
                &mut self.discrete_bins,
                &mut self.discrete_bins_overflow_count,
                &point.discrete,
                value,
                point,
                evaluation,
                stratum,
            )?;
        }
        self.accept_sample(value, point, evaluation, stratum, sums);
        Ok(())
    }

    pub fn add_sample_without_discrete_projection(
        &mut self,
        value: f64,
        point: &Point,
    ) -> Result<(), EngineError> {
        self.add_plain_sample(value, point, None, None)
    }
    pub(super) fn add_plain_sample(
        &mut self,
        value: f64,
        point: &Point,
        evaluation: Option<&SampleEvaluation>,
        stratum: Option<crate::evaluation::batch::StratumPair<'_>>,
    ) -> Result<(), EngineError> {
        let sums = self.sums_with_sample(value, point)?;
        self.accept_sample(value, point, evaluation, stratum, sums);
        Ok(())
    }

    fn sums(&self) -> [f64; 5] {
        [
            self.sum_weighted_value,
            self.sum_abs,
            self.sum_sq,
            self.sum_cu,
            self.sum_four,
        ]
    }

    fn sums_with_sample(&self, value: f64, point: &Point) -> Result<[f64; 5], EngineError> {
        self.count
            .checked_add(1)
            .ok_or_else(|| EngineError::eval("sample count overflow"))?;
        let weighted = value * point.total_weight().abs();
        let square = weighted * weighted;
        let (cube, fourth) = if self.moments == AccumulatorMomentConfig::MaxOrder4 {
            (square * weighted, square * square)
        } else {
            (0.0, 0.0)
        };
        if self.moments == AccumulatorMomentConfig::MaxOrder4
            && self.sum_abs_cu + cube.abs() > f64::MAX
        {
            return Err(EngineError::eval("absolute third moment overflow"));
        }
        checked_sums(
            self.sums(),
            [weighted, weighted.abs(), square, cube, fourth],
        )
    }

    fn accept_sample(
        &mut self,
        value: f64,
        point: &Point,
        evaluation: Option<&SampleEvaluation>,
        stratum: Option<crate::evaluation::batch::StratumPair<'_>>,
        sums: [f64; 5],
    ) {
        if self.moments == AccumulatorMomentConfig::MaxOrder4 {
            let weighted = value * point.total_weight().abs();
            let cube = (weighted * weighted * weighted).abs();
            self.sum_abs_cu += cube;
        }
        [
            self.sum_weighted_value,
            self.sum_abs,
            self.sum_sq,
            self.sum_cu,
            self.sum_four,
        ] = sums;
        self.count += 1;
        self.update_extrema(
            value * point.total_weight().abs(),
            point,
            evaluation,
            stratum,
        );
    }

    pub(crate) fn validate(&self) -> Result<(), EngineError> {
        checked_sums([0.0; 5], self.sums())?;
        if !self.sum_abs_cu.is_finite() || self.sum_abs_cu < 0.0 {
            return Err(EngineError::eval("invalid absolute third moment"));
        }
        if self.count < 0 {
            return Err(EngineError::eval("negative accumulator sample count"));
        }
        for bin in self.discrete_bins.values() {
            bin.state.validate()?;
        }
        Ok(())
    }

    pub fn mean(&self) -> f64 {
        mean_from_sums(self.sum_weighted_value, self.count)
    }

    pub fn mean_abs(&self) -> f64 {
        mean_from_sums(self.sum_abs, self.count)
    }

    pub fn mean_abs_stderr(&self) -> Option<f64> {
        stderr_from_sums(self.sum_abs, self.sum_sq, self.count)
    }

    pub fn variance(&self) -> f64 {
        variance_from_sums(self.sum_weighted_value, self.sum_sq, self.count)
    }

    pub fn stderr(&self) -> Option<f64> {
        stderr_from_sums(self.sum_weighted_value, self.sum_sq, self.count)
    }

    pub fn variance_stderr(&self) -> Option<f64> {
        if self.moments != AccumulatorMomentConfig::MaxOrder4
            || (self.sum_four == 0.0 && self.sum_sq > 0.0)
        {
            return None;
        }
        variance_stderr_from_sums(
            self.sum_weighted_value,
            self.sum_sq,
            self.sum_cu,
            self.sum_four,
            self.count,
        )
    }

    pub fn signal_to_noise(&self) -> f64 {
        self.stderr()
            .map_or(0.0, |error| signal_to_noise_ratio(self.mean_abs(), error))
    }

    pub fn rsd(&self) -> f64 {
        relative_standard_deviation(self.variance(), self.mean().abs())
    }

    /// Normalized effective sample size, using absolute weighted contributions:
    /// `(sum |w|)^2 / (N sum w^2)`. Empty or all-zero samples have ESS zero.
    pub fn ess(&self) -> f64 {
        if self.count <= 0
            || self.sum_abs <= 0.0
            || self.sum_sq <= 0.0
            || !self.sum_abs.is_finite()
            || !self.sum_sq.is_finite()
        {
            return 0.0;
        }
        // Avoid overflowing either (sum |w|)^2 or N * sum w^2. For valid
        // moments this ratio is at most sqrt(N); clamp roundoff at the bounds.
        let normalized = (self.sum_abs / self.sum_sq.sqrt()) / (self.count as f64).sqrt();
        normalized.powi(2).clamp(0.0, 1.0)
    }

    pub fn rsd_stderr(&self) -> Option<f64> {
        super::ComponentStatistics::from_scalar(self).rsd_stderr(self.count)
    }

    /// Delta-method SE of (E|X|)^2/E[X²], including covariance. All-zero
    /// samples have no efficiency information and therefore no error band.
    pub fn ess_stderr(&self) -> Option<f64> {
        if self.moments != AccumulatorMomentConfig::MaxOrder4
            || self.count < 2
            || self.sum_sq <= 0.0
            || self.sum_four <= 0.0
        {
            return None;
        }
        let n = self.count as f64;
        let a = self.sum_abs / n;
        let b = self.sum_sq / n;
        let c = self.sum_abs_cu / n;
        let d = self.sum_four / n;
        let da = 2.0 * a / b;
        let db = -a * a / (b * b);
        let variance =
            (da * da * (b - a * a) + db * db * (d - b * b) + 2.0 * da * db * (c - a * b))
                / (n - 1.0);
        variance.is_finite().then(|| variance.max(0.0).sqrt())
    }

    pub fn max_weight_impact(&self) -> f64 {
        if self.count <= 0 {
            return 0.0;
        }
        let denom = self.mean().abs() * self.count as f64;
        if !denom.is_finite() || denom <= 0.0 {
            return 0.0;
        }
        let numer = self
            .max_weighted_positive
            .abs()
            .max(self.max_weighted_negative.abs());
        if !numer.is_finite() {
            return 0.0;
        }
        numer / denom
    }

    pub(crate) fn update_extrema(
        &mut self,
        weighted_value: f64,
        point: &Point,
        evaluation: Option<&SampleEvaluation>,
        stratum: Option<crate::evaluation::batch::StratumPair<'_>>,
    ) {
        if weighted_value >= 0.0
            && (self.max_weighted_positive_sample.is_none()
                || weighted_value > self.max_weighted_positive)
        {
            self.max_weighted_positive = weighted_value;
            self.max_weighted_positive_sample =
                Some(DiagnosticSample::new(point, evaluation, stratum));
        }
        if weighted_value < 0.0
            && (self.max_weighted_negative_sample.is_none()
                || weighted_value < self.max_weighted_negative)
        {
            self.max_weighted_negative = weighted_value;
            self.max_weighted_negative_sample =
                Some(DiagnosticSample::new(point, evaluation, stratum));
        }
    }

    pub(crate) fn validate_merge(&self, other: &Self) -> Result<(), crate::core::EngineError> {
        if self.discrete_projections != other.discrete_projections
            || self.moments.max_order() != other.moments.max_order()
        {
            return Err(crate::core::EngineError::engine(
                "incompatible scalar accumulator configuration",
            ));
        }
        self.validate()?;
        other.validate()?;
        checked_sums(self.sums(), other.sums())?;
        if !(self.sum_abs_cu + other.sum_abs_cu).is_finite() {
            return Err(EngineError::eval("absolute third moment overflow"));
        }
        self.count
            .checked_add(other.count)
            .ok_or_else(|| EngineError::eval("sample count overflow"))?;
        for (key, bin) in &other.discrete_bins {
            if let Some(current) = self.discrete_bins.get(key) {
                current.state.validate_merge(&bin.state)?;
            }
        }
        Ok(())
    }

    // Called only after the complete merge has been validated.
    pub(super) fn merge_plain(&mut self, other: Self) {
        self.sum_abs_cu += other.sum_abs_cu;
        self.count += other.count;
        self.sum_weighted_value += other.sum_weighted_value;
        self.sum_abs += other.sum_abs;
        self.sum_sq += other.sum_sq;
        self.sum_cu += other.sum_cu;
        self.sum_four += other.sum_four;
        merge_positive_extrema(
            &mut self.max_weighted_positive,
            &mut self.max_weighted_positive_sample,
            other.max_weighted_positive,
            other.max_weighted_positive_sample,
        );
        merge_negative_extrema(
            &mut self.max_weighted_negative,
            &mut self.max_weighted_negative_sample,
            other.max_weighted_negative,
            other.max_weighted_negative_sample,
        );
    }
}

impl IngestScalar for ScalarAccumulatorState {
    fn ingest_scalar(&mut self, value: f64, point: &Point) -> Result<(), EngineError> {
        self.add_sample(value, point)
    }
}

impl Accumulator for ScalarAccumulatorState {
    type Persistent = Self;
    type Digest = Self;

    fn sample_count(&self) -> i64 {
        self.count
    }

    fn merge(&mut self, other: Self) -> Result<(), crate::core::EngineError> {
        self.validate_merge(&other)?;
        let other_discrete_bins = other.discrete_bins;
        let other_discrete_bins_overflow_count = other.discrete_bins_overflow_count;
        self.merge_plain(Self {
            discrete_bins: BTreeMap::new(),
            discrete_bins_overflow_count: 0,
            ..other
        });
        for (key, candidate) in other_discrete_bins {
            self.discrete_bins
                .entry(key)
                .and_modify(|current| current.merge_in_place(candidate.clone()))
                .or_insert(candidate);
        }
        self.discrete_bins_overflow_count += other_discrete_bins_overflow_count;
        Ok(())
    }

    fn get_persistent(&self) -> Self::Persistent {
        self.clone()
    }
}

fn checked_sums(left: [f64; 5], right: [f64; 5]) -> Result<[f64; 5], EngineError> {
    let mut sums = [0.0; 5];
    for (index, name) in [
        "weighted contribution",
        "absolute contribution",
        "second moment",
        "third moment",
        "fourth moment",
    ]
    .iter()
    .enumerate()
    {
        sums[index] = left[index] + right[index];
        if !left[index].is_finite() || !right[index].is_finite() || !sums[index].is_finite() {
            return Err(EngineError::eval(format!(
                "non-finite {name} or accumulated sum"
            )));
        }
    }
    Ok(sums)
}

fn mean_from_sums(sum: f64, count: i64) -> f64 {
    if count <= 0 { 0.0 } else { sum / count as f64 }
}

fn variance_from_sums(sum: f64, sum_sq: f64, count: i64) -> f64 {
    if count <= 0 {
        return 0.0;
    }
    let count_f = count as f64;
    let mean = sum / count_f;
    let second_moment = sum_sq / count_f;
    if count < 2 {
        return 0.0;
    }
    (second_moment - mean * mean).max(0.0) * count_f / (count_f - 1.0)
}

fn stderr_from_sums(sum: f64, sum_sq: f64, count: i64) -> Option<f64> {
    (count >= 2).then(|| (variance_from_sums(sum, sum_sq, count) / count as f64).sqrt())
}

fn variance_stderr_from_sums(
    sum: f64,
    sum_sq: f64,
    sum_cu: f64,
    sum_four: f64,
    count: i64,
) -> Option<f64> {
    if count <= 1 {
        return None;
    }
    let count_f = count as f64;
    let mean = sum / count_f;
    let second = sum_sq / count_f;
    let third = sum_cu / count_f;
    let fourth = sum_four / count_f;
    let variance = (second - mean * mean).max(0.0);
    let centered_fourth =
        fourth - 4.0 * mean * third + 6.0 * mean * mean * second - 3.0 * mean.powi(4);
    let variance_of_variance = (centered_fourth - variance * variance).max(0.0) / (count_f - 1.0);
    let stderr = variance_of_variance.sqrt() * count_f / (count_f - 1.0);
    stderr.is_finite().then_some(stderr)
}

fn signal_to_noise_ratio(mean_abs: f64, abs_err: f64) -> f64 {
    if abs_err == 0.0 && mean_abs > 0.0 {
        f64::INFINITY
    } else if abs_err <= 0.0 {
        f64::NAN
    } else {
        (mean_abs * mean_abs) / (abs_err * abs_err)
    }
}

fn relative_standard_deviation(variance: f64, absolute_mean: f64) -> f64 {
    variance.max(0.0).sqrt() / absolute_mean
}

fn merge_positive_extrema(
    target_value: &mut f64,
    target_point: &mut Option<DiagnosticSample>,
    candidate_value: f64,
    candidate_point: Option<DiagnosticSample>,
) {
    let has_candidate = candidate_point.is_some() || candidate_value != 0.0;
    if !has_candidate {
        return;
    }
    if target_point.is_none() || candidate_value > *target_value {
        *target_value = candidate_value;
        *target_point = candidate_point;
    }
}

fn merge_negative_extrema(
    target_value: &mut f64,
    target_point: &mut Option<DiagnosticSample>,
    candidate_value: f64,
    candidate_point: Option<DiagnosticSample>,
) {
    let has_candidate = candidate_point.is_some() || candidate_value != 0.0;
    if !has_candidate {
        return;
    }
    if target_point.is_none() || candidate_value < *target_value {
        *target_value = candidate_value;
        *target_point = candidate_point;
    }
}

#[cfg(test)]
mod tests {
    use super::ScalarAccumulatorState;
    use crate::evaluation::Point;

    #[test]
    fn error_requires_two_attempts_and_uses_sample_variance() {
        let mut state = ScalarAccumulatorState::plain();
        assert_eq!(state.stderr(), None);
        let point = Point::new(vec![], vec![], 1.0);
        state.add_sample(1.0, &point).unwrap();
        assert_eq!(state.mean(), 1.0);
        assert_eq!(state.stderr(), None);
        state.add_sample(3.0, &point).unwrap();
        assert_eq!(state.variance(), 2.0);
        assert_eq!(state.stderr(), Some(1.0));
    }

    #[test]
    fn zero_error_ratio_distinguishes_constant_signal_from_undefined_zero() {
        assert_eq!(super::signal_to_noise_ratio(1.0, 0.0), f64::INFINITY);
        assert!(super::signal_to_noise_ratio(0.0, 0.0).is_nan());
        assert_eq!(super::signal_to_noise_ratio(2.0, 0.5), 16.0);
    }

    #[test]
    fn rsd_uses_signed_mean_and_matches_scaled_relative_integration_error() {
        let point = Point::new(vec![], vec![], 1.0);
        for values in [[-1.0, 3.0], [1.0, -3.0]] {
            let mut state = ScalarAccumulatorState::plain();
            for value in values {
                state.add_sample(value, &point).unwrap();
            }
            assert!((state.rsd() - 8.0_f64.sqrt()).abs() < 1e-12);
            assert!(
                (state.rsd()
                    - state.stderr().unwrap() / state.mean().abs() * (state.count as f64).sqrt())
                .abs()
                    < 1e-12
            );
            assert!((state.ess() - 0.8).abs() < 1e-12);
        }
        let mut state = ScalarAccumulatorState::plain();
        state.add_sample(-1.0, &point).unwrap();
        state.add_sample(1.0, &point).unwrap();
        assert!(state.rsd().is_infinite());
        let mut zeros = ScalarAccumulatorState::plain();
        zeros.add_sample(0.0, &point).unwrap();
        zeros.add_sample(0.0, &point).unwrap();
        assert!(zeros.rsd().is_nan());
    }

    #[test]
    fn ess_uses_absolute_weighted_contributions_and_includes_zero_samples() {
        let point = Point::new(vec![], vec![], 2.0);
        let cases: &[(&[f64], f64)] = &[
            (&[], 0.0),
            (&[0.0, 0.0], 0.0),
            (&[2.0], 1.0),
            (&[2.0, 2.0, 2.0, 2.0], 1.0),
            (&[-2.0, 2.0, -2.0, 2.0], 1.0),
            (&[4.0, 0.0, 0.0, 0.0], 0.25),
            (&[1.0, -3.0], 0.8),
        ];
        for (values, expected) in cases {
            let mut state = ScalarAccumulatorState::plain();
            for &value in *values {
                state.add_sample(value, &point).unwrap();
            }
            let actual = state.ess();
            assert!((actual - expected).abs() < 1e-14, "{values:?}: {actual}");
            assert!((0.0..=1.0).contains(&actual));
        }
    }

    #[test]
    fn ess_survives_merging_serialization_and_extreme_weight_scales() {
        for scale in [1e-150, 1.0, 1e150] {
            let point = Point::new(vec![], vec![], scale);
            let mut left = ScalarAccumulatorState::plain();
            left.add_sample(1.0, &point).unwrap();
            let mut right = ScalarAccumulatorState::plain();
            right.add_sample(-3.0, &point).unwrap();
            left.merge_plain(right);
            let restored: ScalarAccumulatorState =
                serde_json::from_value(serde_json::to_value(&left).unwrap()).unwrap();
            assert!((restored.ess() - 0.8).abs() < 1e-14);
        }
        let large = ScalarAccumulatorState {
            count: 1_000_000_000,
            sum_abs: 1e158,
            sum_sq: 1e307,
            ..ScalarAccumulatorState::plain()
        };
        assert!((large.ess() - 1.0).abs() < 1e-14);
    }

    #[test]
    fn add_sample_accepts_finite_weighted_contributions() {
        let mut accumulator = ScalarAccumulatorState::default();

        let point = Point::new(vec![0.5], vec![1], -3.0);
        accumulator.add_sample(2.0, &point).unwrap();

        assert_eq!(accumulator.count, 1);
        assert_eq!(accumulator.sum_weighted_value, 6.0);
        assert_eq!(accumulator.sum_abs, 6.0);
        assert_eq!(accumulator.sum_sq, 36.0);
    }

    #[test]
    fn add_sample_rejects_non_finite_weighted_contributions() {
        let mut accumulator = ScalarAccumulatorState::default();

        let point = Point::new(vec![], vec![], 1.0);
        let inf_point = Point::new(vec![], vec![], f64::INFINITY);
        assert!(accumulator.add_sample(f64::NAN, &point).is_err());
        assert!(accumulator.add_sample(1.0, &inf_point).is_err());

        assert_eq!(accumulator.count, 0);
        assert_eq!(accumulator.sum_weighted_value, 0.0);
        assert_eq!(accumulator.sum_abs, 0.0);
        assert_eq!(accumulator.sum_sq, 0.0);
    }

    #[test]
    fn add_sample_tracks_max_weight_points() {
        let mut accumulator = ScalarAccumulatorState::default();
        let point_a = Point::new(vec![0.1], vec![0], 1.0);
        let point_b = Point::new(vec![0.9], vec![1], 2.0);

        accumulator.add_sample(3.0, &point_a).unwrap();
        accumulator.add_sample(-4.0, &point_b).unwrap();

        assert_eq!(accumulator.max_weighted_positive, 3.0);
        assert_eq!(
            accumulator
                .max_weighted_positive_sample
                .map(|sample| sample.point),
            Some(point_a)
        );
        assert_eq!(accumulator.max_weighted_negative, -8.0);
        assert_eq!(
            accumulator
                .max_weighted_negative_sample
                .map(|sample| sample.point),
            Some(point_b)
        );
    }
    #[test]
    fn moment_overflow_rejects_ingestion_and_merges_without_mutation() {
        use crate::core::AccumulatorMomentConfig;
        use crate::evaluation::Accumulator;
        let point = Point::new(vec![], vec![], 1.0);
        for (order, value) in [
            (AccumulatorMomentConfig::MaxOrder2, 1e200),
            (AccumulatorMomentConfig::MaxOrder4, 1e100),
        ] {
            let mut state = ScalarAccumulatorState::from_config(None, order);
            state.add_sample(1.0, &point).unwrap();
            let before = state.clone();
            assert!(state.add_sample(value, &point).is_err());
            assert_eq!(state, before);
        }
        let mut left = ScalarAccumulatorState {
            count: 1,
            sum_sq: 1e308,
            ..Default::default()
        };
        let before = left.clone();
        assert!(left.merge(before.clone()).is_err());
        assert_eq!(left, before);
    }
}
