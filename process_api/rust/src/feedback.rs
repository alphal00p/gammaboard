//! Training feedback for one complete sampler draw.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::batch::{extend_f64, read_f64, read_u64};
use crate::{ensure, Error, Result};

/// The stratum each sample was requested in and the one it landed in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StratumAssignments {
    /// Complete stratum prefixes: sorted, nonempty and prefix-free.
    pub prefixes: Vec<Vec<i64>>,
    /// Per sample, the index into `prefixes` the sampler requested.
    pub requested: Vec<usize>,
    /// Per sample, the index into `prefixes` the evaluated point belongs to.
    pub actual: Vec<usize>,
}

/// Weighted training values for one draw, in generation order.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Feedback {
    /// Weighted values, including samples that missed their requested stratum.
    pub unmasked_values: Vec<f64>,
    pub strata: Option<StratumAssignments>,
}

/// Unstratified feedback; not validated until [`Feedback::validate`].
impl From<Vec<f64>> for Feedback {
    fn from(unmasked_values: Vec<f64>) -> Self {
        Self {
            unmasked_values,
            strata: None,
        }
    }
}

impl Feedback {
    pub fn new(unmasked_values: Vec<f64>, strata: Option<StratumAssignments>) -> Result<Self> {
        let feedback = Self {
            unmasked_values,
            strata,
        };
        feedback.validate()?;
        Ok(feedback)
    }

    /// Finite values and, when stratified, a well-formed prefix list with one
    /// requested and one actual label per value.
    pub fn validate(&self) -> Result<()> {
        let unmasked_values = &self.unmasked_values;
        ensure!(
            unmasked_values.iter().all(|value| value.is_finite()),
            "feedback values must be finite"
        );
        if let Some(strata) = &self.strata {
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
        Ok(())
    }

    /// Append the next fragment of the same draw, preserving its order.
    pub fn append(&mut self, other: &Self) -> Result<()> {
        other.validate()?;
        if self.is_empty() {
            *self = other.clone();
            return Ok(());
        }
        match (&mut self.strata, &other.strata) {
            (None, None) => {}
            (Some(a), Some(b)) if a.prefixes == b.prefixes => {
                a.requested.extend_from_slice(&b.requested);
                a.actual.extend_from_slice(&b.actual);
            }
            _ => {
                return Err(Error::msg(
                    "inconsistent feedback stratum layout within a draw",
                ))
            }
        }
        self.unmasked_values
            .extend_from_slice(&other.unmasked_values);
        Ok(())
    }

    /// The `feedback` request: its parameters and binary block of values
    /// followed, when stratified, by the requested and the actual labels.
    pub fn encode(&self) -> (Value, Vec<u8>) {
        let words = if self.strata.is_some() { 3 } else { 1 };
        let mut binary = Vec::with_capacity(self.len() * 8 * words);
        extend_f64(&mut binary, &self.unmasked_values);
        if let Some(strata) = &self.strata {
            for &label in strata.requested.iter().chain(&strata.actual) {
                binary.extend_from_slice(&(label as u64).to_le_bytes());
            }
        }
        let prefixes = self.strata.as_ref().map(|strata| &strata.prefixes);
        (
            json!({"nr_values": self.len(), "stratum_prefixes": prefixes}),
            binary,
        )
    }

    /// Decode and validate a `feedback` request.
    pub fn decode(params: &Value, binary: &[u8]) -> Result<Self> {
        #[derive(Deserialize)]
        struct Params {
            nr_values: usize,
            #[serde(default)]
            stratum_prefixes: Option<Vec<Vec<i64>>>,
        }
        let params = Params::deserialize(params)?;
        let words = if params.stratum_prefixes.is_some() {
            3
        } else {
            1
        };
        ensure!(
            params.nr_values.checked_mul(8 * words) == Some(binary.len()),
            "invalid feedback length"
        );
        let (values, labels) = binary.split_at(params.nr_values * 8);
        let strata = match params.stratum_prefixes {
            None => None,
            Some(prefixes) => {
                let labels = read_u64(labels)
                    .into_iter()
                    .map(usize::try_from)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                let (requested, actual) = labels.split_at(params.nr_values);
                Some(StratumAssignments {
                    prefixes,
                    requested: requested.to_vec(),
                    actual: actual.to_vec(),
                })
            }
        };
        Self::new(read_f64(values), strata)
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
