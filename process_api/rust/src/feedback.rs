//! Training feedback for one complete sampler draw.

use std::borrow::Cow;

use crate::{ensure, Result};

/// The stratum each sample was requested in and the one it landed in.
#[derive(Debug, Clone, PartialEq)]
pub struct StratumAssignments {
    /// Complete stratum prefixes: sorted, nonempty and prefix-free.
    pub prefixes: Vec<Vec<i64>>,
    /// Per sample, the index into `prefixes` the sampler requested.
    pub requested: Vec<usize>,
    /// Per sample, the index into `prefixes` the evaluated point belongs to.
    pub actual: Vec<usize>,
}

/// Weighted training values for one draw, in generation order.
#[derive(Debug, Clone, PartialEq)]
pub struct Feedback {
    /// Weighted values, including samples that missed their requested stratum.
    pub unmasked_values: Vec<f64>,
    pub strata: Option<StratumAssignments>,
}

impl Feedback {
    pub fn new(unmasked_values: Vec<f64>, strata: Option<StratumAssignments>) -> Result<Self> {
        ensure!(
            unmasked_values.iter().all(|value| value.is_finite()),
            "feedback values must be finite"
        );
        if let Some(strata) = &strata {
            ensure!(
                !strata.prefixes.is_empty()
                    && strata
                        .prefixes
                        .iter()
                        .all(|p| !p.is_empty() && p.iter().all(|x| *x >= 0))
                    && strata
                        .prefixes
                        .windows(2)
                        .all(|pair| pair[0] < pair[1] && !pair[1].starts_with(&pair[0])),
                "invalid feedback stratum prefixes"
            );
            ensure!(
                [&strata.requested, &strata.actual].iter().all(|labels| {
                    labels.len() == unmasked_values.len()
                        && labels.iter().all(|label| *label < strata.prefixes.len())
                }),
                "invalid feedback stratum assignments"
            );
        }
        Ok(Self {
            unmasked_values,
            strata,
        })
    }

    pub fn len(&self) -> usize {
        self.unmasked_values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.unmasked_values.is_empty()
    }

    /// The values GammaBoard trains on: misses of the requested stratum are zero.
    pub fn values(&self) -> Cow<'_, [f64]> {
        match &self.strata {
            None => Cow::Borrowed(&self.unmasked_values),
            Some(strata) => Cow::Owned(
                self.unmasked_values
                    .iter()
                    .zip(strata.requested.iter().zip(&strata.actual))
                    .map(
                        |(value, (requested, actual))| {
                            if requested == actual {
                                *value
                            } else {
                                0.0
                            }
                        },
                    )
                    .collect(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_masked_by_stratum_agreement() {
        let strata = StratumAssignments {
            prefixes: vec![vec![0], vec![1, 0], vec![1, 2]],
            requested: vec![0, 1, 2],
            actual: vec![0, 2, 2],
        };
        let feedback = Feedback::new(vec![1.0, 2.0, 3.0], Some(strata.clone())).unwrap();
        assert_eq!(feedback.values().as_ref(), [1.0, 0.0, 3.0]);
        assert_eq!(feedback.unmasked_values, [1.0, 2.0, 3.0]);
        let plain = Feedback::new(vec![1.0], None).unwrap();
        assert_eq!(plain.values().as_ref(), [1.0]);

        assert!(Feedback::new(vec![f64::NAN], None).is_err());
        assert!(Feedback::new(vec![1.0], Some(strata.clone())).is_err());
        for prefixes in [
            vec![],
            vec![vec![]],
            vec![vec![1], vec![0]],
            vec![vec![1], vec![1, 0]],
            vec![vec![-1]],
        ] {
            let bad = StratumAssignments {
                prefixes,
                requested: vec![0],
                actual: vec![0],
            };
            assert!(Feedback::new(vec![1.0], Some(bad)).is_err());
        }
        let out_of_range = StratumAssignments {
            requested: vec![3, 0, 0],
            ..strata
        };
        assert!(Feedback::new(vec![1.0, 2.0, 3.0], Some(out_of_range)).is_err());
    }
}
