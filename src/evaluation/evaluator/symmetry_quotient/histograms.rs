//! The weight that one sample adds to every bin of its histograms, in either of the
//! representations an evaluator may return.

use crate::core::EngineError;
use crate::evaluation::observables::{
    CovarianceMode, HistogramBinSnapshot, HistogramEstimator, HistogramSnapshot,
    HistogramSnapshotKind, HistogramStatisticsSnapshot, ObservableDefinitionId, ObservablePhase,
    ObservableValueTransform,
};
use crate::evaluation::{GammaLoopAccumulatorState, SampleOutput};
use std::collections::BTreeMap;
use std::fmt;

/// A bin independent of its position. Snapshots of discrete histograms may be sorted by
/// weight, so that equal positions need not be equal bins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Bin {
    Underflow,
    Index(usize),
    Discrete(isize),
    Overflow,
}

impl fmt::Display for Bin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Underflow => f.write_str("underflow bin"),
            Self::Index(index) => write!(f, "bin {index}"),
            Self::Discrete(id) => write!(f, "bin with identifier {id}"),
            Self::Overflow => f.write_str("overflow bin"),
        }
    }
}

pub(super) type Weights = BTreeMap<Bin, f64>;

/// Everything that two snapshots must share to be added, except for their contents. A
/// bundle without a definition does not vouch for any of it.
#[derive(PartialEq)]
struct Layout {
    kind: HistogramSnapshotKind,
    title: String,
    type_description: String,
    phase: ObservablePhase,
    value_transform: ObservableValueTransform,
    supports_misbinning_mitigation: bool,
    range: [Option<u64>; 2],
    include_upper_edge: bool,
    log_axes: [bool; 2],
    discrete_min_bin_id: Option<isize>,
    /// Which joint moments of the bins are recorded, and for which estimator. In a snapshot
    /// that a receiver accepts, these and the number of bins fix the storage of the moments.
    covariance: CovarianceMode,
    estimator: HistogramEstimator,
    original_bin_count: usize,
    rebinned: bool,
    /// In the order of the bins' identity, as discrete bins may be sorted by weight.
    bins: BTreeMap<Bin, BinLayout>,
}

/// The edges by their bits, the identifier and the label.
type BinLayout = ([Option<u64>; 2], Option<isize>, Option<String>);

impl Layout {
    fn of(histogram: &HistogramSnapshot) -> Self {
        let edges =
            |x_min: Option<f64>, x_max: Option<f64>| [x_min, x_max].map(|x| x.map(f64::to_bits));
        let status = histogram.statistical_status();
        Self {
            kind: histogram.kind,
            title: histogram.title.clone(),
            type_description: histogram.type_description.clone(),
            phase: histogram.phase,
            value_transform: histogram.value_transform,
            supports_misbinning_mitigation: histogram.supports_misbinning_mitigation,
            range: edges(histogram.x_min, histogram.x_max),
            include_upper_edge: histogram.include_upper_edge,
            log_axes: [histogram.log_x_axis, histogram.log_y_axis],
            discrete_min_bin_id: histogram.discrete_min_bin_id,
            covariance: status.recording,
            estimator: status.estimator,
            original_bin_count: status.original_bin_count,
            rebinned: status.rebinned,
            bins: bins(histogram)
                .map(|(position, bin)| {
                    let layout = (edges(bin.x_min, bin.x_max), bin.bin_id, bin.label.clone());
                    (position, layout)
                })
                .collect(),
        }
    }
}

/// All bins of a snapshot, including the flow bins, with their identity.
pub(super) fn bins(
    histogram: &HistogramSnapshot,
) -> impl Iterator<Item = (Bin, &HistogramBinSnapshot)> {
    (histogram.bins.iter().enumerate())
        .map(|(index, bin)| {
            let position = match (histogram.kind, bin.bin_id) {
                (HistogramSnapshotKind::Discrete, Some(id)) => Bin::Discrete(id),
                _ => Bin::Index(index),
            };
            (position, bin)
        })
        .chain([
            (Bin::Underflow, &histogram.underflow_bin),
            (Bin::Overflow, &histogram.overflow_bin),
        ])
}

/// The bin weights of one sample, by name of the histogram. This is also the order of
/// the observables in their definition.
///
/// Every histogram of the definition is present, without weights if a sparse contribution
/// omits it.
pub(super) struct Histograms {
    /// The layout of every snapshot. Sparse contributions omit empty bins and have none, as
    /// their definition identifies it.
    layouts: Option<BTreeMap<String, Layout>>,
    definition: Option<ObservableDefinitionId>,
    weights: BTreeMap<String, Weights>,
}

impl Histograms {
    /// `None` without any observable output.
    ///
    /// # Errors
    /// A histogram with nonfinite entries, which belong to no bin, and a snapshot that the
    /// host cannot add to the receiver that it derives from it.
    pub(super) fn of(sample: &SampleOutput) -> Result<Option<Self>, String> {
        let finite = |name: &str, statistics: &HistogramStatisticsSnapshot| match statistics
            .nan_value_count
        {
            0 => Ok(()),
            count => Err(format!("histogram '{name}' has {count} nonfinite entries")),
        };
        if let Some(contribution) = &sample.observable_sample {
            let layouts: Vec<_> = contribution.definition.histograms().collect();
            let mut weights: BTreeMap<String, Weights> = layouts
                .iter()
                .map(|(name, _)| ((*name).to_owned(), Weights::new()))
                .collect();
            for histogram in contribution.sample.histograms() {
                let (name, layout) = layouts
                    .get(histogram.observable_index)
                    .ok_or_else(|| format!("unknown observable {}", histogram.observable_index))?;
                finite(name, &histogram.statistics)?;
                let bins = weights.get_mut(*name).expect("a defined histogram");
                // The flow bins follow those in range.
                bins.extend(histogram.bins.iter().map(|bin| {
                    let position = match bin.index.checked_sub(layout.n_bins) {
                        None => Bin::Index(bin.index),
                        Some(0) => Bin::Underflow,
                        Some(_) => Bin::Overflow,
                    };
                    (position, bin.weight)
                }));
            }
            return Ok(Some(Self {
                layouts: None,
                definition: Some(contribution.definition.id()),
                weights,
            }));
        }
        let Some(bundle) = &sample.observables else {
            return Ok(None);
        };
        let mut weights = BTreeMap::new();
        let mut layouts = BTreeMap::new();
        for (name, histogram) in &bundle.histograms {
            finite(name, &histogram.statistics)?;
            let filled = bins(histogram).map(|(position, bin)| (position, bin.sum_weights));
            weights.insert(name.clone(), filled.collect::<Weights>());
            layouts.insert(name.clone(), Layout::of(histogram));
        }
        // Any snapshot may be the first of a batch, from which the host derives its receiver:
        // from the definition if there is one, which the histograms need not match, and else
        // from the histograms. This also validates the storage of the moments, which the
        // layout only describes.
        GammaLoopAccumulatorState::empty_layout(bundle, false)
            .and_then(|mut receiver| {
                receiver
                    .merge_in_place(bundle)
                    .map_err(|err| EngineError::eval(err.to_string()))
            })
            .map_err(|err| format!("the host cannot accumulate the histograms: {err}"))?;
        Ok(Some(Self {
            layouts: Some(layouts),
            definition: bundle.definition.as_ref().map(|definition| definition.id()),
            weights,
        }))
    }

    /// Whether both describe the same bins of the same quantities.
    pub(super) fn same_layout(&self, other: &Self) -> bool {
        self.definition == other.definition
            && self.layouts == other.layouts
            && self.weights.keys().eq(other.weights.keys())
    }

    /// Whether there is neither a histogram nor a definition that states there is none. The
    /// latter is normal: GammaLoop offers observables whether or not any is configured.
    pub(super) fn unspecified(&self) -> bool {
        self.definition.is_none() && self.weights.is_empty()
    }

    /// Every histogram by name, and whether any of its bins has a nonzero weight.
    pub(super) fn filled(&self) -> impl Iterator<Item = (&str, bool)> {
        (self.weights.iter())
            .map(|(name, weights)| (name.as_str(), weights.values().any(|&weight| weight != 0.0)))
    }

    /// The histograms of two samples with the [same layout](Self::same_layout).
    pub(super) fn pairs<'a>(
        &'a self,
        other: &'a Self,
    ) -> impl Iterator<Item = (&'a str, [&'a Weights; 2])> {
        (self.weights.iter().zip(other.weights.values()))
            .map(|((name, weights), other)| (name.as_str(), [weights, other]))
    }

    /// Every bin of either histogram with its weight in both, zero where it is omitted.
    pub(super) fn bins(first: &Weights, second: &Weights) -> impl Iterator<Item = (Bin, [f64; 2])> {
        let mut bins: BTreeMap<Bin, [f64; 2]> = BTreeMap::new();
        for (side, weights) in [first, second].into_iter().enumerate() {
            for (&bin, &weight) in weights {
                bins.entry(bin).or_default()[side] = weight;
            }
        }
        bins.into_iter()
    }
}
