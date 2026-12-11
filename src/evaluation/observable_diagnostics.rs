//! Locate inconsistent FeynKit moments in a batch delta.
//!
//! FeynKit rejects a delta with "non-finite or inconsistent histogram moments"
//! without naming the histogram or bin. After a rejection, this module repeats
//! FeynKit's raw-versus-centered checks one entry at a time through its public
//! API (`CenteredMoment::validate_raw` and `validate_product`), so tolerances are
//! FeynKit's own, and reports each failing entry with its values. Histogram
//! sum rules, covariance completeness and structural checks are not public; a
//! failure in one of those is reported without a location.
use super::observables::{
    CenteredMoment, HistogramDelta, ObservableBatchDelta, ObservableBundleDefinition,
    ObservableError,
};
use serde::Serialize;
use std::fmt;

/// At most this many inconsistencies are collected from one delta.
const MAX_REPORTED: usize = 16;

/// The moment entry FeynKit compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MomentLocation {
    Bin { index: usize, flow: Option<Flow> },
    InRangeTotal,
    IncludingFlowsTotal,
    DyadicNode { node: usize },
    BinPair { left: usize, right: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Flow {
    Underflow,
    Overflow,
}

impl fmt::Display for MomentLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bin { index, flow: None } => write!(f, "bin {index}"),
            Self::Bin {
                index,
                flow: Some(Flow::Underflow),
            } => write!(f, "underflow bin {index}"),
            Self::Bin {
                index,
                flow: Some(Flow::Overflow),
            } => write!(f, "overflow bin {index}"),
            Self::InRangeTotal => f.write_str("in-range total"),
            Self::IncludingFlowsTotal => f.write_str("total including flows"),
            Self::DyadicNode { node } => write!(f, "dyadic node {node}"),
            Self::BinPair { left, right } => write!(f, "bin pair ({left}, {right})"),
        }
    }
}

/// One rejected entry: FeynKit compares raw sums against the same sums
/// reconstructed from centered moments, `N·mean` and `co-moment + N·mean²`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MomentInconsistency {
    pub observable: String,
    pub location: MomentLocation,
    /// Entries filled into the bin; none for totals and nodes.
    pub entries: Option<usize>,
    /// Independent draws in the delta, the `N` of the comparison.
    pub samples: usize,
    /// Draws covered by the centered moment. FeynKit pads it with zero draws
    /// up to `samples` before comparing, so it is at most `samples`.
    pub moment_count: usize,
    /// Mean over all draws (left coordinate for a bin pair).
    pub mean: f64,
    pub raw_sum: Option<f64>,
    pub centered_sum: Option<f64>,
    /// Raw Σw² (Σw_l·w_r for a bin pair).
    pub raw_square: f64,
    pub co_moment: f64,
    /// `co_moment + N·mean²` (`co_moment + N·mean_l·mean_r` for a bin pair).
    pub centered_square: f64,
    /// Which comparison FeynKit rejects: `sum`, `square`, `both` or a structural reason.
    pub failing: String,
}

impl fmt::Display for MomentInconsistency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "histogram '{}' {} (", self.observable, self.location)?;
        if let Some(entries) = self.entries {
            write!(f, "{entries} entries in ")?;
        }
        write!(f, "{} samples, mean {:e}): ", self.samples, self.mean)?;
        let square = format!(
            "raw sum of squares {:e} vs centered co-moment {:e} + N·mean² = {:e}",
            self.raw_square, self.co_moment, self.centered_square
        );
        let sum = match (self.raw_sum, self.centered_sum) {
            (Some(raw), Some(centered)) => format!("raw sum {raw:e} vs N·mean {centered:e}"),
            _ => String::new(),
        };
        match self.failing.as_str() {
            "square" => write!(f, "{square} are inconsistent")?,
            "sum" => write!(f, "{sum} are inconsistent")?,
            "both" => write!(f, "{sum} and {square} are inconsistent")?,
            reason => write!(f, "{reason}; {square}")?,
        }
        Ok(())
    }
}

/// A FeynKit rejection with gammaboard's diagnosis; the FeynKit error is the source.
#[derive(Debug)]
pub struct ObservableValidationError {
    pub inconsistencies: Vec<MomentInconsistency>,
    pub source: ObservableError,
}

impl fmt::Display for ObservableValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.inconsistencies.split_first() {
            Some((first, rest)) => {
                write!(f, "{first}")?;
                if !rest.is_empty() {
                    write!(f, " (and {} more", rest.len())?;
                    if self.inconsistencies.len() == MAX_REPORTED {
                        f.write_str(" or more")?;
                    }
                    f.write_str(")")?;
                }
                write!(f, "; caused by: {}", self.source)
            }
            None if matches!(self.source, ObservableError::InvalidMoments) => write!(
                f,
                "{} (no single bin, total or bin pair of the delta is inconsistent on its \
                 own; a histogram sum rule, covariance, structural or merge check failed)",
                self.source
            ),
            None => write!(f, "{}", self.source),
        }
    }
}

impl std::error::Error for ObservableValidationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Attach a diagnosis to a FeynKit error about `delta`. Only moment errors
/// are diagnosed; others are returned unchanged.
pub fn diagnose_error(
    definition: &ObservableBundleDefinition,
    delta: &ObservableBatchDelta,
    source: ObservableError,
) -> ObservableValidationError {
    let inconsistencies = if matches!(source, ObservableError::InvalidMoments) {
        diagnose(definition, delta)
    } else {
        Vec::new()
    };
    ObservableValidationError {
        inconsistencies,
        source,
    }
}

/// Every entry of the delta that FeynKit's raw-versus-centered checks reject.
/// Allocation-free for consistent deltas apart from the result.
pub fn diagnose(
    definition: &ObservableBundleDefinition,
    delta: &ObservableBatchDelta,
) -> Vec<MomentInconsistency> {
    let layouts: Vec<_> = definition.histograms().collect();
    let samples = delta.sample_count();
    let mut found = Vec::new();
    for histogram in delta.histograms() {
        let (name, bins) = layouts.get(histogram.observable_index).map_or_else(
            || (format!("#{}", histogram.observable_index), usize::MAX),
            |(name, layout)| ((*name).to_owned(), layout.n_bins),
        );
        check_histogram(&name, bins, histogram, samples, &mut found);
        if found.len() >= MAX_REPORTED {
            found.truncate(MAX_REPORTED);
            break;
        }
    }
    found
}

fn check_histogram(
    name: &str,
    bins: usize,
    histogram: &HistogramDelta,
    samples: usize,
    found: &mut Vec<MomentInconsistency>,
) {
    let mut record = |location, entries, moment: CenteredMoment, sum: Option<f64>, square| {
        if let Some(inconsistency) =
            check_raw(name, location, entries, moment, sum, square, samples)
        {
            found.push(inconsistency);
        }
    };
    for bin in &histogram.bins {
        let flow = match bin.index.checked_sub(bins) {
            None => None,
            Some(0) => Some(Flow::Underflow),
            Some(_) => Some(Flow::Overflow),
        };
        record(
            MomentLocation::Bin {
                index: bin.index,
                flow,
            },
            Some(bin.entry_count),
            bin.centered,
            Some(bin.sum_weights),
            bin.sum_weights_squared,
        );
    }
    // FeynKit checks totals and nodes against their own centered sums.
    for (location, moment, square) in [
        (
            MomentLocation::InRangeTotal,
            histogram.in_range_centered,
            histogram.in_range_sum_squared,
        ),
        (
            MomentLocation::IncludingFlowsTotal,
            histogram.including_flows_centered,
            histogram.including_flows_sum_squared,
        ),
    ] {
        record(location, None, moment, None, square);
    }
    for node in &histogram.dyadic_moments {
        record(
            MomentLocation::DyadicNode { node: node.node },
            None,
            node.centered,
            None,
            node.sum_weights_squared,
        );
    }
    for pair in &histogram.cross_moments {
        if pair
            .centered
            .validate_product(pair.sum_products, pair.centered.count())
            .is_ok()
        {
            continue;
        }
        let centered = pair
            .centered
            .padded(pair.centered.count())
            .unwrap_or(pair.centered);
        let centering = (centered.mean_left() * centered.count() as f64) * centered.mean_right();
        found.push(MomentInconsistency {
            observable: name.to_owned(),
            location: MomentLocation::BinPair {
                left: pair.left,
                right: pair.right,
            },
            entries: None,
            samples,
            moment_count: pair.centered.count(),
            mean: centered.mean_left(),
            raw_sum: None,
            centered_sum: None,
            raw_square: pair.sum_products,
            co_moment: centered.co_moment(),
            centered_square: centered.co_moment() + centering,
            failing: "square".into(),
        });
    }
}

/// Repeat `CenteredMoment::validate_raw`, separating its sum and square checks
/// by substituting the centered reconstruction for the other raw value.
fn check_raw(
    name: &str,
    location: MomentLocation,
    entries: Option<usize>,
    moment: CenteredMoment,
    raw_sum: Option<f64>,
    raw_square: f64,
    samples: usize,
) -> Option<MomentInconsistency> {
    // Totals and nodes have no separate raw sum; FeynKit uses the centered one.
    let sum = raw_sum.unwrap_or_else(|| moment.mean_left() * moment.count() as f64);
    let error = moment.validate_raw(sum, raw_square, samples).err()?;
    let padded = moment.padded(samples);
    let centered = padded.as_ref().copied().unwrap_or(moment);
    // The same expressions as FeynKit, so the reconstruction is bit-identical.
    let centered_sum = centered.mean_left() * samples as f64;
    let centered_square = centered.co_moment() + centered_sum * centered.mean_left();
    let failing = if let Err(padding) = padded {
        format!(
            "centered count {} cannot be padded to {samples} samples ({padding})",
            moment.count()
        )
    } else if centered.mean_left() != centered.mean_right() {
        "centered moments are not scalar".into()
    } else if centered.co_moment() < 0.0 {
        "negative centered co-moment".into()
    } else if raw_square < 0.0 || !raw_square.is_finite() || !sum.is_finite() {
        "negative or non-finite raw sums".into()
    } else {
        let sum_fails = moment.validate_raw(sum, centered_square, samples).is_err();
        let square_fails = moment
            .validate_raw(centered_sum, raw_square, samples)
            .is_err();
        match (sum_fails, square_fails) {
            (true, false) => "sum".into(),
            (false, true) => "square".into(),
            (true, true) => "both".into(),
            // Each passes alone, so only their combination fails: FeynKit
            // scales the sum tolerance with the raw square.
            (false, false) => format!("raw sum and square are jointly inconsistent ({error})"),
        }
    };
    Some(MomentInconsistency {
        observable: name.to_owned(),
        location,
        entries,
        samples,
        moment_count: moment.count(),
        mean: centered.mean_left(),
        raw_sum: raw_sum.is_some().then_some(sum),
        centered_sum: raw_sum.is_some().then_some(centered_sum),
        raw_square,
        co_moment: centered.co_moment(),
        centered_square,
        failing,
    })
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::utils::float_env::tests::{
        observables::{flushed_contribution, tiny_weight_contribution},
        on_default_thread,
    };

    #[test]
    fn flushed_bins_are_located_with_their_sums() {
        let contribution = flushed_contribution();
        let found = on_default_thread(|| diagnose(&contribution.definition, &contribution.delta));
        assert!(!found.is_empty());
        let bin = &found[0];
        assert_eq!(bin.observable, "h");
        assert_eq!(
            bin.location,
            MomentLocation::Bin {
                index: 1,
                flow: None
            }
        );
        assert_eq!(
            (bin.entries, bin.samples, bin.moment_count),
            (Some(3), 5, 5)
        );
        let exact = (2.6e-158 + 1.2e-155 + 3.1e-156) / 5.0;
        assert!((bin.mean - exact).abs() <= 1e-3 * exact, "{bin:?}");
        assert_eq!(bin.failing, "square", "{bin:?}");
        // FTZ flushed the subnormal squares; the centered path keeps N·mean².
        assert!(
            bin.raw_square == 0.0 && bin.centered_square > 0.0,
            "{bin:?}"
        );
        let text = bin.to_string();
        assert!(
            text.starts_with("histogram 'h' bin 1 (3 entries in 5 samples, mean "),
            "{text}"
        );
        assert!(text.contains("raw sum of squares"), "{text}");
        assert!(text.ends_with("are inconsistent"), "{text}");
    }

    #[test]
    fn consistent_deltas_have_no_inconsistencies() {
        let contribution = on_default_thread(tiny_weight_contribution);
        assert!(
            on_default_thread(|| diagnose(&contribution.definition, &contribution.delta))
                .is_empty()
        );
        let error = diagnose_error(
            &contribution.definition,
            &contribution.delta,
            ObservableError::InvalidMoments,
        );
        assert!(
            error
                .to_string()
                .starts_with("non-finite or inconsistent histogram moments (no single bin")
        );
        let other = diagnose_error(
            &contribution.definition,
            &contribution.delta,
            ObservableError::IncompatibleDefinition,
        );
        assert!(other.inconsistencies.is_empty());
        assert_eq!(
            other.to_string(),
            ObservableError::IncompatibleDefinition.to_string()
        );
        use std::error::Error;
        assert!(other.source().is_some());
    }
}
