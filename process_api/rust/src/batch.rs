//! Sample batches and the single coordinate codec shared by all roles.
//!
//! Coordinates are flat, sample-major arrays with `N + 1` row offsets, so
//! rectangular and ragged domains use one representation.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ensure, Domain, Error, Result};

/// `N` samples: one discrete row, one continuous row and one weight each.
#[derive(Debug, Clone, PartialEq)]
pub struct Batch {
    discrete: Vec<i64>,
    discrete_offsets: Vec<usize>,
    continuous: Vec<f64>,
    continuous_offsets: Vec<usize>,
    weights: Vec<f64>,
}

/// One sample of a [`Batch`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Row<'a> {
    pub discrete: &'a [i64],
    pub continuous: &'a [f64],
    pub weight: f64,
}

impl Default for Batch {
    fn default() -> Self {
        Self::new()
    }
}

impl Batch {
    pub fn new() -> Self {
        Self::with_capacity(0)
    }

    pub fn with_capacity(samples: usize) -> Self {
        let offsets = || {
            let mut offsets = Vec::with_capacity(samples + 1);
            offsets.push(0);
            offsets
        };
        Self {
            discrete: Vec::new(),
            discrete_offsets: offsets(),
            continuous: Vec::new(),
            continuous_offsets: offsets(),
            weights: Vec::with_capacity(samples),
        }
    }

    /// Append one sample.
    pub fn push(&mut self, discrete: &[i64], continuous: &[f64], weight: f64) {
        self.discrete.extend_from_slice(discrete);
        self.discrete_offsets.push(self.discrete.len());
        self.continuous.extend_from_slice(continuous);
        self.continuous_offsets.push(self.continuous.len());
        self.weights.push(weight);
    }

    pub fn len(&self) -> usize {
        self.weights.len()
    }

    pub fn is_empty(&self) -> bool {
        self.weights.is_empty()
    }

    pub fn row(&self, index: usize) -> Row<'_> {
        Row {
            discrete: &self.discrete
                [self.discrete_offsets[index]..self.discrete_offsets[index + 1]],
            continuous: &self.continuous
                [self.continuous_offsets[index]..self.continuous_offsets[index + 1]],
            weight: self.weights[index],
        }
    }

    pub fn rows(&self) -> impl ExactSizeIterator<Item = Row<'_>> {
        (0..self.len()).map(|index| self.row(index))
    }

    /// All discrete coordinates, sample-major.
    pub fn discrete(&self) -> &[i64] {
        &self.discrete
    }

    /// All continuous coordinates, sample-major.
    pub fn continuous(&self) -> &[f64] {
        &self.continuous
    }

    pub fn weights(&self) -> &[f64] {
        &self.weights
    }

    pub fn weights_mut(&mut self) -> &mut [f64] {
        &mut self.weights
    }

    pub fn discrete_offsets(&self) -> &[usize] {
        &self.discrete_offsets
    }

    pub fn continuous_offsets(&self) -> &[usize] {
        &self.continuous_offsets
    }
}

/// How the weights of a decoded batch are obtained and checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Weights {
    /// No weights are transmitted; every sample has weight one.
    Unit,
    /// Sampling weights: finite and positive.
    Sampling,
    /// Outer observable weights: finite, possibly zero or negative.
    Observable,
}

/// Coordinate layout fields common to every batch message.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Layout {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xs_discrete_offsets: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xs_continuous_offsets: Option<Vec<usize>>,
}

/// The coordinate fields of an `evaluate` request, for workers that parse the
/// requested outputs themselves instead of using [`crate::run_evaluator`].
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvaluateBatch {
    pub nr_samples: usize,
    #[serde(default)]
    pub observable_weights: bool,
    #[serde(default)]
    pub xs_discrete_offsets: Option<Vec<usize>>,
    #[serde(default)]
    pub xs_continuous_offsets: Option<Vec<usize>>,
}

/// A batch carried entirely in JSON.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct JsonBatch {
    pub xs_discrete_row_major: Vec<i64>,
    pub xs_continuous_row_major: Vec<f64>,
    #[serde(flatten)]
    pub layout: Layout,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weights: Option<Vec<f64>>,
}

/// Encodes and decodes batches for one validated domain.
#[derive(Debug, Clone)]
pub struct BatchCodec {
    domain: Domain,
    discrete_width: Option<usize>,
    continuous_width: Option<usize>,
}

impl BatchCodec {
    pub fn new(domain: Domain) -> Result<Self> {
        domain.validate().map_err(Error::msg)?;
        Ok(Self {
            discrete_width: domain.fixed_discrete_depth(),
            continuous_width: domain.fixed_continuous_dims(),
            domain,
        })
    }

    pub fn domain(&self) -> &Domain {
        &self.domain
    }

    /// Decode `D` i64, `X` f64 and, unless [`Weights::Unit`], `N` f64 weights.
    pub fn decode_binary(
        &self,
        nr_samples: usize,
        layout: Layout,
        binary: &[u8],
        weights: Weights,
    ) -> Result<Batch> {
        let (discrete_offsets, continuous_offsets) = self.offsets(nr_samples, layout)?;
        let (discrete_len, continuous_len) =
            (discrete_offsets[nr_samples], continuous_offsets[nr_samples]);
        let weight_len = if weights == Weights::Unit {
            0
        } else {
            nr_samples
        };
        let expected = discrete_len
            .checked_add(continuous_len)
            .and_then(|n| n.checked_add(weight_len))
            .and_then(|n| n.checked_mul(8));
        ensure!(
            expected == Some(binary.len()),
            "binary block has {} bytes, the coordinate layout needs {expected:?}",
            binary.len()
        );
        let (discrete_bytes, rest) = binary.split_at(discrete_len * 8);
        let (continuous_bytes, weight_bytes) = rest.split_at(continuous_len * 8);
        self.checked(
            Batch {
                discrete: read_i64(discrete_bytes),
                discrete_offsets,
                continuous: read_f64(continuous_bytes),
                continuous_offsets,
                weights: if weights == Weights::Unit {
                    vec![1.0; nr_samples]
                } else {
                    read_f64(weight_bytes)
                },
            },
            weights,
        )
    }

    /// Decode the binary block of an `evaluate` request.
    pub fn decode_evaluate(&self, params: EvaluateBatch, binary: &[u8]) -> Result<Batch> {
        let weights = if params.observable_weights {
            Weights::Observable
        } else {
            Weights::Unit
        };
        let layout = Layout {
            xs_discrete_offsets: params.xs_discrete_offsets,
            xs_continuous_offsets: params.xs_continuous_offsets,
        };
        self.decode_binary(params.nr_samples, layout, binary, weights)
    }

    /// Decode a batch from the JSON-only representation.
    pub fn decode_json(
        &self,
        nr_samples: usize,
        batch: JsonBatch,
        weights: Weights,
    ) -> Result<Batch> {
        let (discrete_offsets, continuous_offsets) = self.offsets(nr_samples, batch.layout)?;
        ensure!(
            batch.xs_discrete_row_major.len() == discrete_offsets[nr_samples]
                && batch.xs_continuous_row_major.len() == continuous_offsets[nr_samples],
            "coordinate length does not match offsets"
        );
        let weight_values = match (weights, batch.weights) {
            (Weights::Unit, _) => vec![1.0; nr_samples],
            (_, Some(values)) => values,
            (_, None) => return Err(Error::msg("batch is missing weights")),
        };
        self.checked(
            Batch {
                discrete: batch.xs_discrete_row_major,
                discrete_offsets,
                continuous: batch.xs_continuous_row_major,
                continuous_offsets,
                weights: weight_values,
            },
            weights,
        )
    }

    /// Validate `batch` and return its layout and binary block:
    /// discrete, continuous, then sampling weights.
    pub fn encode_binary(&self, batch: &Batch) -> Result<(Layout, Vec<u8>)> {
        self.validate(batch, Weights::Sampling)?;
        let mut binary =
            Vec::with_capacity((batch.discrete.len() + batch.continuous.len() + batch.len()) * 8);
        binary.extend(batch.discrete.iter().flat_map(|value| value.to_le_bytes()));
        extend_f64(&mut binary, &batch.continuous);
        extend_f64(&mut binary, &batch.weights);
        Ok((self.layout(batch), binary))
    }

    /// Validate `batch` and return its JSON-only representation.
    pub fn encode_json(&self, batch: &Batch) -> Result<JsonBatch> {
        self.validate(batch, Weights::Sampling)?;
        Ok(JsonBatch {
            xs_discrete_row_major: batch.discrete.clone(),
            xs_continuous_row_major: batch.continuous.clone(),
            layout: self.layout(batch),
            weights: Some(batch.weights.clone()),
        })
    }

    /// Check every row against the domain, and the weights against `weights`.
    pub fn validate(&self, batch: &Batch, weights: Weights) -> Result<()> {
        ensure!(
            batch.continuous.iter().all(|value| value.is_finite()),
            "continuous coordinates must be finite"
        );
        ensure!(
            batch.weights.iter().all(|weight| weight.is_finite()
                && (weights != Weights::Sampling || *weight > 0.0)),
            "{}",
            if weights == Weights::Sampling {
                "sampling weights must be finite and positive"
            } else {
                "weights must be finite"
            }
        );
        for (index, row) in batch.rows().enumerate() {
            self.domain
                .validate_point_parts(row.discrete, row.continuous)
                .map_err(|error| Error::msg(format!("sample {index}: {error}")))?;
        }
        Ok(())
    }

    fn checked(&self, batch: Batch, weights: Weights) -> Result<Batch> {
        ensure!(
            batch.weights.len() + 1 == batch.discrete_offsets.len(),
            "batch sample count mismatch"
        );
        self.validate(&batch, weights)?;
        Ok(batch)
    }

    /// Offsets are only transmitted for widths the domain does not fix.
    fn layout(&self, batch: &Batch) -> Layout {
        Layout {
            xs_discrete_offsets: self
                .discrete_width
                .is_none()
                .then(|| batch.discrete_offsets.clone()),
            xs_continuous_offsets: self
                .continuous_width
                .is_none()
                .then(|| batch.continuous_offsets.clone()),
        }
    }

    fn offsets(&self, nr_samples: usize, layout: Layout) -> Result<(Vec<usize>, Vec<usize>)> {
        Ok((
            resolve_offsets(
                layout.xs_discrete_offsets,
                nr_samples,
                self.discrete_width,
                "xs_discrete_offsets",
            )?,
            resolve_offsets(
                layout.xs_continuous_offsets,
                nr_samples,
                self.continuous_width,
                "xs_continuous_offsets",
            )?,
        ))
    }
}

/// Largest batch one message may describe; bounds offset allocation.
pub const MAX_BATCH_SAMPLES: usize = 1 << 31;

fn resolve_offsets(
    explicit: Option<Vec<usize>>,
    nr_samples: usize,
    width: Option<usize>,
    key: &str,
) -> Result<Vec<usize>> {
    ensure!(
        nr_samples <= MAX_BATCH_SAMPLES,
        "batch of {nr_samples} samples exceeds the per-message limit"
    );
    let fixed = |width: usize| {
        nr_samples
            .checked_mul(width)
            .map(move |_| (0..=nr_samples).map(move |index| index * width))
            .ok_or_else(|| Error::msg("coordinate count overflow"))
    };
    let Some(offsets) = explicit else {
        let width =
            width.ok_or_else(|| Error::msg(format!("{key} is required for a ragged domain")))?;
        return Ok(fixed(width)?.collect());
    };
    ensure!(
        offsets.len() == nr_samples.saturating_add(1)
            && offsets[0] == 0
            && offsets.windows(2).all(|pair| pair[0] <= pair[1]),
        "invalid {key}"
    );
    if let Some(width) = width {
        ensure!(
            fixed(width)?.eq(offsets.iter().copied()),
            "{key} must match fixed width {width}"
        );
    }
    Ok(offsets)
}

/// Append little-endian `f64` values.
pub fn extend_f64(out: &mut Vec<u8>, values: &[f64]) {
    out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
}

/// Read little-endian `f64` values from a block of whole words.
pub fn read_f64(bytes: &[u8]) -> Vec<f64> {
    words(bytes).map(f64::from_le_bytes).collect()
}

/// Read little-endian `i64` values from a block of whole words.
pub fn read_i64(bytes: &[u8]) -> Vec<i64> {
    words(bytes).map(i64::from_le_bytes).collect()
}

/// Read little-endian `u64` values from a block of whole words.
pub fn read_u64(bytes: &[u8]) -> Vec<u64> {
    words(bytes).map(u64::from_le_bytes).collect()
}

fn words(bytes: &[u8]) -> impl Iterator<Item = [u8; 8]> + '_ {
    bytes.as_chunks::<8>().0.iter().copied()
}

/// Parse the JSON batch fields of `params`, leaving other fields untouched.
pub(crate) fn json_batch(params: &Value) -> Result<JsonBatch> {
    Ok(JsonBatch::deserialize(params)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DomainBranch;

    fn ragged() -> BatchCodec {
        BatchCodec::new(Domain::discrete(
            None,
            [
                DomainBranch::new(0, Domain::continuous(1)),
                DomainBranch::new(1, Domain::continuous(2)),
            ],
        ))
        .unwrap()
    }

    fn ragged_batch() -> Batch {
        let mut batch = Batch::new();
        batch.push(&[0], &[0.2], 1.5);
        batch.push(&[1], &[0.3, 0.4], 0.5);
        batch
    }

    #[test]
    fn ragged_batches_round_trip_in_both_encodings() {
        let (codec, batch) = (ragged(), ragged_batch());
        let (layout, binary) = codec.encode_binary(&batch).unwrap();
        assert!(layout.xs_discrete_offsets.is_none());
        assert_eq!(layout.xs_continuous_offsets, Some(vec![0, 1, 3]));
        assert_eq!(binary.len(), (2 + 3 + 2) * 8);
        assert_eq!(
            codec
                .decode_binary(2, layout, &binary, Weights::Sampling)
                .unwrap(),
            batch
        );
        let json = serde_json::to_value(codec.encode_json(&batch).unwrap()).unwrap();
        assert_eq!(
            json["xs_continuous_row_major"],
            serde_json::json!([0.2, 0.3, 0.4])
        );
        assert!(json.get("xs_discrete_offsets").is_none());
        assert_eq!(
            codec
                .decode_json(2, json_batch(&json).unwrap(), Weights::Sampling)
                .unwrap(),
            batch
        );
        assert_eq!(batch.row(1).continuous, [0.3, 0.4]);
        assert_eq!(batch.rows().len(), 2);
    }

    #[test]
    fn malformed_layouts_and_values_are_rejected() {
        let (codec, batch) = (ragged(), ragged_batch());
        let (_, binary) = codec.encode_binary(&batch).unwrap();
        let decode = |offsets: Option<Vec<usize>>, binary: &[u8]| {
            let layout = Layout {
                xs_continuous_offsets: offsets,
                ..Default::default()
            };
            codec.decode_binary(2, layout, binary, Weights::Sampling)
        };
        assert!(decode(Some(vec![0, 1, 3]), &binary).is_ok());
        for bad in [
            Some(vec![1, 1, 3]),
            Some(vec![0, 3, 1]),
            Some(vec![0, 1]),
            Some(vec![0, 1, 4]),
            Some(vec![0, 2, 3]),
            None,
        ] {
            assert!(decode(bad, &binary).is_err());
        }
        assert!(decode(Some(vec![0, 1, 3]), &binary[..binary.len() - 8]).is_err());

        let mut bad = Batch::new();
        bad.push(&[2], &[0.1], 1.0);
        assert!(codec.encode_binary(&bad).is_err());
        let mut bad = Batch::new();
        bad.push(&[0], &[f64::NAN], 1.0);
        assert!(codec.encode_json(&bad).is_err());
        let mut bad = Batch::new();
        bad.push(&[0], &[0.1], 0.0);
        assert!(codec.encode_binary(&bad).is_err());
        assert!(codec.validate(&bad, Weights::Observable).is_ok());
    }

    #[test]
    fn fixed_width_domains_need_no_offsets_and_check_explicit_ones() {
        let codec = BatchCodec::new(Domain::rectangular_with_cardinalities(2, [3])).unwrap();
        let mut batch = Batch::new();
        batch.push(&[2], &[0.1, 0.2], 1.0);
        batch.push(&[0], &[0.3, 0.4], 1.0);
        let (layout, binary) = codec.encode_binary(&batch).unwrap();
        assert!(layout.xs_discrete_offsets.is_none() && layout.xs_continuous_offsets.is_none());
        let unit = &binary[..binary.len() - 16];
        let decoded = codec
            .decode_binary(2, Layout::default(), unit, Weights::Unit)
            .unwrap();
        assert_eq!(decoded.weights(), [1.0, 1.0]);
        assert_eq!(decoded.discrete(), [2, 0]);
        let explicit = |continuous: Vec<usize>| Layout {
            xs_discrete_offsets: Some(vec![0, 1, 2]),
            xs_continuous_offsets: Some(continuous),
        };
        assert!(codec
            .decode_binary(2, explicit(vec![0, 2, 4]), unit, Weights::Unit)
            .is_ok());
        assert!(codec
            .decode_binary(2, explicit(vec![0, 1, 4]), unit, Weights::Unit)
            .is_err());
        assert!(codec
            .decode_binary(usize::MAX, Layout::default(), &[], Weights::Unit)
            .is_err());
    }
}
