//! Small convergence projections. Independent estimates compose without retaining
//! child accumulators; higher-moment errors use first-order propagation.
use super::{AccumulatorState, ScalarAccumulatorState};
use crate::core::{AccumulatorMetricName, AccumulatorMetricSelector, AccumulatorMomentConfig};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ComponentStatistics {
    pub mean: f64,
    /// Variance of the estimated mean, not the variance of individual draws.
    pub variance: Option<f64>,
    pub variance_variance: Option<f64>,
    pub mean_variance_covariance: Option<f64>,
}

impl ComponentStatistics {
    pub fn from_scalar(s: &ScalarAccumulatorState) -> Self {
        let n = s.count as f64;
        let mean = s.mean();
        let higher = s.count > 1 && s.moments == AccumulatorMomentConfig::MaxOrder4;
        let central_third = s.sum_cu / n - 3.0 * mean * s.sum_sq / n + 2.0 * mean.powi(3);
        Self {
            mean,
            variance: s.stderr().map(|v| v * v),
            variance_variance: higher
                .then(|| s.variance_stderr().map(|v| (v / n).powi(2)))
                .flatten(),
            mean_variance_covariance: higher
                .then_some(central_third / (n - 1.0).powi(2))
                .filter(|v| v.is_finite()),
        }
    }

    pub fn rsd(&self, samples: i64) -> Option<f64> {
        let value = (samples as f64 * self.variance?).sqrt() / self.mean.abs();
        (samples > 1 && value.is_finite()).then_some(value)
    }

    pub fn rsd_stderr(&self, samples: i64) -> Option<f64> {
        let v = self.variance?;
        let vv = self.variance_variance?;
        let cov = self.mean_variance_covariance?;
        let r = self.rsd(samples)?;
        if v == 0.0 {
            return (vv == 0.0 && cov == 0.0).then_some(0.0);
        }
        // Includes Cov(mean, variance): omitting it overstates uncertainty for
        // skewed samples and can substantially distort efficiency diagnostics.
        let variance = r * r * (vv / (4.0 * v * v) + v / self.mean.powi(2) - cov / (self.mean * v));
        variance.is_finite().then(|| variance.max(0.0).sqrt())
    }

    fn scale(&mut self, c: f64) {
        self.mean *= c;
        self.variance = self.variance.map(|v| v * c.powi(2));
        self.variance_variance = self.variance_variance.map(|v| v * c.powi(4));
        self.mean_variance_covariance = self.mean_variance_covariance.map(|v| v * c.powi(3));
    }
    fn add(&mut self, b: &Self) {
        self.mean += b.mean;
        self.variance = self.variance.zip(b.variance).map(|(a, b)| a + b);
        self.variance_variance = self
            .variance_variance
            .zip(b.variance_variance)
            .map(|(a, b)| a + b);
        self.mean_variance_covariance = self
            .mean_variance_covariance
            .zip(b.mean_variance_covariance)
            .map(|(a, b)| a + b);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Point;

    fn scalar(values: &[f64], moments: AccumulatorMomentConfig) -> ScalarAccumulatorState {
        let mut s = ScalarAccumulatorState::from_config(None, moments);
        for &v in values {
            s.add_sample(v, &Point::new(vec![], vec![], 1.0)).unwrap();
        }
        s
    }

    #[test]
    fn errors_match_direct_delta_method_including_covariance() {
        let xs = [-2., 1., 3., 6., 8.];
        let s = scalar(&xs, AccumulatorMomentConfig::MaxOrder4);
        let n = xs.len() as f64;
        let mean = s.mean();
        let second = s.sum_sq / n;
        let a = s.sum_abs / n;
        let variance = second - mean * mean;
        let rsd = s.rsd();
        let gm = -rsd * (mean / variance + 1. / mean);
        let gq = rsd / (2. * variance);
        let rsd_var = xs
            .iter()
            .map(|x| (gm * (x - mean) + gq * (x * x - second)).powi(2))
            .sum::<f64>()
            / (n * (n - 1.));
        let ess_var = xs
            .iter()
            .map(|x| {
                (2. * a / second * (x.abs() - a) - a * a / second.powi(2) * (x * x - second))
                    .powi(2)
            })
            .sum::<f64>()
            / (n * (n - 1.));
        assert!((s.rsd_stderr().unwrap().powi(2) - rsd_var).abs() < 1e-12);
        assert!((s.ess_stderr().unwrap().powi(2) - ess_var).abs() < 1e-12);
        assert!(s.sum_abs_cu > s.sum_cu);
    }

    #[test]
    fn unavailable_moments_are_not_zero_error_bands() {
        let low = scalar(&[1., 2., 4.], AccumulatorMomentConfig::MaxOrder2);
        assert!(low.rsd_stderr().is_none());
        assert!(low.ess_stderr().is_none());
        let constant = scalar(&[2.; 32], AccumulatorMomentConfig::MaxOrder4);
        assert_eq!(constant.rsd_stderr(), Some(0.));
        assert_eq!(constant.ess_stderr(), Some(0.));
    }

    #[test]
    fn absolute_third_moments_survive_worker_transport_merging_and_checkpoints() {
        use crate::evaluation::Accumulator;
        let full = scalar(&[-2., 1., 3., 6.], AccumulatorMomentConfig::MaxOrder4);
        let mut left = scalar(&[-2., 1.], AccumulatorMomentConfig::MaxOrder4);
        let right = scalar(&[3., 6.], AccumulatorMomentConfig::MaxOrder4);
        let packet = crate::evaluation::accumulator_payload::pack(&right).unwrap();
        left.merge(crate::evaluation::accumulator_payload::unpack(&packet).unwrap())
            .unwrap();
        assert_eq!(left.sum_abs_cu, full.sum_abs_cu);
        assert_eq!(left.ess_stderr(), full.ess_stderr());
        let mut checkpoint = serde_json::to_value(&left).unwrap();
        let restored: ScalarAccumulatorState = serde_json::from_value(checkpoint.clone()).unwrap();
        assert_eq!(restored.ess_stderr(), full.ess_stderr());
        checkpoint.as_object_mut().unwrap().remove("sum_abs_cu");
        assert!(serde_json::from_value::<ScalarAccumulatorState>(checkpoint).is_err());
    }

    #[test]
    fn independent_children_use_signed_coefficients_and_unequal_counts() {
        let make = |xs: &[f64]| {
            let s = scalar(xs, AccumulatorMomentConfig::MaxOrder4);
            SamplingStatistics {
                samples: s.count,
                contributors: 1,
                components: [("real".into(), ComponentStatistics::from_scalar(&s))].into(),
                effective_samples: Some(s.ess() * s.count as f64),
                effective_samples_variance: s.ess_stderr().map(|v| (v * s.count as f64).powi(2)),
            }
        };
        let a = make(&[1., 2., 4.]);
        let b = make(&[2., 3., 5., 6., 7.]);
        let mut combined = a.clone().scaled(2.);
        combined.add(&b.clone().scaled(-0.5));
        let c = &combined.components["real"];
        assert_eq!(combined.samples, 8);
        assert!(
            (c.mean - (2. * a.components["real"].mean - 0.5 * b.components["real"].mean)).abs()
                < 1e-12
        );
        assert!(
            (c.variance.unwrap()
                - (4. * a.components["real"].variance.unwrap()
                    + 0.25 * b.components["real"].variance.unwrap()))
            .abs()
                < 1e-12
        );
        assert!(
            (combined.ess().unwrap() - (3. * a.ess().unwrap() + 5. * b.ess().unwrap()) / 8.).abs()
                < 1e-12
        );
        assert!(c.rsd_stderr(8).unwrap().is_finite());
        assert!(
            (combined.ess_stderr().unwrap().powi(2)
                - (a.effective_samples_variance.unwrap() + b.effective_samples_variance.unwrap())
                    / 64.)
                .abs()
                < 1e-12
        );
        let mut no_fourth = b;
        no_fourth.effective_samples_variance = None;
        no_fourth
            .components
            .get_mut("real")
            .unwrap()
            .variance_variance = None;
        combined.add(&no_fourth);
        assert!(combined.ess_stderr().is_none());
        assert!(
            combined.components["real"]
                .rsd_stderr(combined.samples)
                .is_none()
        );
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SamplingStatistics {
    pub samples: i64,
    pub contributors: usize,
    pub components: BTreeMap<String, ComponentStatistics>,
    pub effective_samples: Option<f64>,
    pub effective_samples_variance: Option<f64>,
}

impl SamplingStatistics {
    pub fn from_accumulator(a: &AccumulatorState) -> Option<Self> {
        let samples = a.sample_count();
        if samples <= 0 {
            return None;
        }
        let names: Vec<_> = match a {
            AccumulatorState::Stratified(s) => s.plan.components.clone(),
            _ => a
                .pooled_vector()?
                .components
                .iter()
                .map(|s| s.name.clone())
                .collect(),
        };
        let mut components = BTreeMap::new();
        for name in names {
            let metric = super::extract_accumulator_metric(
                a,
                &AccumulatorMetricSelector {
                    name: AccumulatorMetricName::Mean,
                    component: Some(name.clone()),
                },
            )
            .ok()
            .flatten()?;
            let statistics = if matches!(a, AccumulatorState::Stratified(_)) {
                // Conditional strata currently record second moments only. Their
                // pooled fourth moments cannot supply errors for this estimator.
                ComponentStatistics {
                    mean: metric.value,
                    variance: metric.uncertainty.map(|v| v * v),
                    ..Default::default()
                }
            } else {
                ComponentStatistics::from_scalar(&a.pooled_vector()?.component(&name)?.state)
            };
            components.insert(name, statistics);
        }
        let (ess, error) = match a {
            AccumulatorState::Stratified(s) => (s.training_ess(), None),
            AccumulatorState::Vector(s) => {
                if let Some(p) = &s.partition {
                    (p.training_ess(), None)
                } else {
                    (Some(s.ess()), s.projection().state.ess_stderr())
                }
            }
            AccumulatorState::Gammaloop(s) => {
                if let Some(p) = &s.estimate.partition {
                    (p.training_ess(), None)
                } else {
                    (
                        s.ess(),
                        s.training_statistics()
                            .and_then(ScalarAccumulatorState::ess_stderr),
                    )
                }
            }
            _ => return None,
        };
        Some(Self {
            samples,
            contributors: 1,
            components,
            effective_samples: ess.map(|v| v * samples as f64),
            effective_samples_variance: error.map(|v| (v * samples as f64).powi(2)),
        })
    }

    /// Coefficients affect integral estimates. ESS describes the samplers' own
    /// training projections, so combine their effective counts without coefficients.
    pub fn scaled(mut self, coefficient: f64) -> Self {
        for component in self.components.values_mut() {
            component.scale(coefficient);
        }
        self
    }
    pub fn add(&mut self, b: &Self) {
        if b.contributors == 0 {
            return;
        }
        if self.contributors == 0 {
            *self = b.clone();
            return;
        }
        self.samples = self.samples.saturating_add(b.samples);
        self.contributors += b.contributors;
        self.components.retain(|name, a| {
            if let Some(b) = b.components.get(name) {
                a.add(b);
                true
            } else {
                false
            }
        });
        self.effective_samples = self
            .effective_samples
            .zip(b.effective_samples)
            .map(|(a, b)| a + b);
        self.effective_samples_variance = self
            .effective_samples_variance
            .zip(b.effective_samples_variance)
            .map(|(a, b)| a + b);
    }
    pub fn ess(&self) -> Option<f64> {
        (self.samples > 0)
            .then(|| {
                self.effective_samples
                    .map(|v| (v / self.samples as f64).clamp(0., 1.))
            })
            .flatten()
    }
    pub fn ess_stderr(&self) -> Option<f64> {
        (self.samples > 0)
            .then(|| {
                self.effective_samples_variance
                    .map(|v| v.max(0.).sqrt() / self.samples as f64)
            })
            .flatten()
    }
}
