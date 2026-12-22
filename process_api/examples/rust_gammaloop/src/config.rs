//! GammaLoop evaluator settings, as written in run cards and worker arguments.
#[cfg(feature = "observables")]
use crate::Error;
#[cfg(feature = "observables")]
use feynkit_observables::{ObservableBundleDefinition, ObservableSample};
#[cfg(feature = "gammaloop")]
use gammaloop_api::state::ProcessRef;
#[cfg(feature = "gammaloop")]
use gammalooprs::integrands::process::GaussianReferenceFunction;
use serde::de::value::MapAccessDeserializer;
use serde::de::{Error as DeserializeError, MapAccess, Unexpected, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
#[cfg(not(feature = "gammaloop"))]
use serde_json::Value as ProcessRef;
#[cfg(not(feature = "gammaloop"))]
use serde_json::Value as GaussianReferenceFunction;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter, Result as FmtResult};
use std::path::PathBuf;

/// Per-draw value used for sampler training, stratification and stopping. The
/// cross-section estimate is independent of this choice. Externally tagged, so
/// unit variants remain plain strings and `{ component = "afb" }` names one of
/// the evaluator's [`GammaLoopParams::observable_components`].
pub use gammaboard_process::ScalarProjection as TrainingProjection;

/// A real output component formed per draw from configured observables:
/// `c = Σ λᵢ hᵢ / w`, where `hᵢ` is the draw's weighted contribution to selected
/// bin `i` and `w` its sampler weight. `c` is therefore unweighted like `real` and
/// `imag`, and accumulators apply `w` once. Each histogram is phase-projected by
/// its definition, so `c` is real. For example, F − B over a two-bin CosTheta
/// histogram is `bins = [[0, -1.0], [1, 1.0]]`, and a labelled discrete histogram
/// can use `bins = [["forward", 1.0], ["backward", -1.0]]`.
///
/// Bins belong to `observable` unless [qualified](BinSelector::Qualified) by
/// another observable of the same draw, so that `N − 0.37·D` over two histograms
/// is `bins = [["n", 1.0], [{ observable = "d", bin = 0 }, -0.37]]`. The
/// contributions are combined as filled: matching the units, event selection and
/// phase of the combined observables is the configuration's responsibility.
///
/// Tasks store the definition as written, so the dashboard shows bin labels;
/// evaluators bind labels to canonical indices against the state's observable
/// definition at configuration time and when a worker loads the state.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ObservableComponent {
    /// Observable key in the integrand's configured observables.
    pub observable: String,
    /// `(bin, finite weight)` pairs selecting each bin at most once.
    pub bins: Vec<(BinSelector, f64)>,
    /// Applied to the combination after removing the sampler weight.
    #[serde(default)]
    pub projection: CombinationProjection,
}

/// One bin of an observable, written as an integer, a string or a table naming
/// another observable. Configurations travel as TOML or JSON only, so no
/// index-encoded form is provided.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum BinSelector {
    /// Canonical index. Continuous bins use their order; a discrete bin's index is
    /// `bin_id - min_bin_id`, not its display position. For `B` bins, `B` and
    /// `B + 1` select underflow and overflow.
    Index(usize),
    /// The label a discrete bin carries in the definition, whether configured or
    /// inferred (for example graph names). It must name exactly one bin.
    Label(String),
    /// `{ observable = "other", bin = … }`: an index or a label of another
    /// configured observable instead of the component's. Qualified selectors do
    /// not nest; see [`Self::qualified`].
    Qualified {
        observable: String,
        bin: Box<BinSelector>,
    },
}

impl BinSelector {
    /// Selects `bin`, an index or a label, of `observable` instead of the
    /// component's observable.
    ///
    /// ```
    /// use gammaboard_gammaloop::config::BinSelector;
    ///
    /// // `[{ observable = "denominator", bin = "accepted" }, -0.37]` in `bins`.
    /// let selector: BinSelector = serde_json::from_value(serde_json::json!({
    ///     "observable": "denominator",
    ///     "bin": "accepted",
    /// }))?;
    /// assert_eq!(selector, BinSelector::qualified("denominator", "accepted"));
    /// assert_eq!(selector.to_string(), "bin 'accepted' of 'denominator'");
    /// # Ok::<(), serde_json::Error>(())
    /// ```
    pub fn qualified(observable: impl Into<String>, bin: impl Into<Self>) -> Self {
        Self::Qualified {
            observable: observable.into(),
            bin: Box::new(bin.into()),
        }
    }
}

impl From<usize> for BinSelector {
    fn from(index: usize) -> Self {
        Self::Index(index)
    }
}

impl From<&str> for BinSelector {
    fn from(label: &str) -> Self {
        Self::Label(label.into())
    }
}

impl Display for BinSelector {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::Index(index) => write!(f, "bin {index}"),
            Self::Label(label) => write!(f, "bin '{label}'"),
            Self::Qualified { observable, bin } => write!(f, "{bin} of '{observable}'"),
        }
    }
}

impl Serialize for BinSelector {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Index(index) => serializer.serialize_u64(*index as u64),
            Self::Label(label) => serializer.serialize_str(label),
            Self::Qualified { observable, bin } => {
                let mut table = serializer.serialize_map(Some(2))?;
                table.serialize_entry("observable", observable)?;
                table.serialize_entry("bin", bin)?;
                table.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for BinSelector {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(BinSelectorVisitor { qualified: true })
    }
}

/// Parses a [`BinSelector`]; a qualified selector's `bin` is parsed with
/// `qualified = false`, so that qualified selectors do not nest.
struct BinSelectorVisitor {
    qualified: bool,
}

impl<'de> Visitor<'de> for BinSelectorVisitor {
    type Value = BinSelector;
    fn expecting(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("a nonnegative canonical bin index or a bin label")?;
        f.write_str(if self.qualified {
            ", optionally qualified as { observable, bin }"
        } else {
            "; qualified selectors do not nest"
        })
    }
    fn visit_u64<E: DeserializeError>(self, index: u64) -> Result<Self::Value, E> {
        usize::try_from(index)
            .map(BinSelector::Index)
            .map_err(|_| E::custom("bin index out of range"))
    }
    fn visit_i64<E: DeserializeError>(self, index: i64) -> Result<Self::Value, E> {
        u64::try_from(index)
            .map_err(|_| E::custom("bin indices are nonnegative; flows are B and B + 1"))
            .and_then(|index| self.visit_u64(index))
    }
    fn visit_str<E: DeserializeError>(self, label: &str) -> Result<Self::Value, E> {
        Ok(BinSelector::Label(label.into()))
    }
    fn visit_map<A: MapAccess<'de>>(self, table: A) -> Result<Self::Value, A::Error> {
        if !self.qualified {
            return Err(A::Error::invalid_type(Unexpected::Map, &self));
        }
        let QualifiedBinSelector { observable, bin } =
            QualifiedBinSelector::deserialize(MapAccessDeserializer::new(table))?;
        Ok(BinSelector::qualified(observable, bin.0))
    }
}

/// The table of a qualified selector, without further fields.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QualifiedBinSelector {
    observable: String,
    bin: UnqualifiedBinSelector,
}

/// A qualified selector's bin: an index or a label.
struct UnqualifiedBinSelector(BinSelector);

impl<'de> Deserialize<'de> for UnqualifiedBinSelector {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer
            .deserialize_any(BinSelectorVisitor { qualified: false })
            .map(Self)
    }
}

/// Projection of one draw's real combination. `imag` is not offered: it would be
/// identically zero. Combine a real/imaginary observable pair instead.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case", try_from = "CombinationProjectionName")]
pub enum CombinationProjection {
    #[default]
    Real,
    Abs,
    AbsSq,
}

/// Accepts `imag` only to reject it with guidance. The shared variant order keeps
/// index-encoded codecs consistent with [`CombinationProjection`]'s serialization.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum CombinationProjectionName {
    Real,
    Abs,
    AbsSq,
    Imag,
}

impl TryFrom<CombinationProjectionName> for CombinationProjection {
    type Error = &'static str;
    fn try_from(name: CombinationProjectionName) -> Result<Self, Self::Error> {
        match name {
            CombinationProjectionName::Real => Ok(Self::Real),
            CombinationProjectionName::Abs => Ok(Self::Abs),
            CombinationProjectionName::AbsSq => Ok(Self::AbsSq),
            CombinationProjectionName::Imag => Err(
                "an imag projection of one phase-projected observable is identically zero; \
                 configure a real/imag observable pair with identical binning and combine them",
            ),
        }
    }
}

#[cfg(feature = "observables")]
impl CombinationProjection {
    fn apply(self, value: f64) -> f64 {
        match self {
            Self::Real => value,
            Self::Abs => value.abs(),
            Self::AbsSq => value * value,
        }
    }
}

impl ObservableComponent {
    /// The observable `selector` applies to, by default the component's, and the
    /// bin it selects there.
    fn target<'a>(&'a self, selector: &'a BinSelector) -> (&'a str, &'a BinSelector) {
        match selector {
            BinSelector::Qualified { observable, bin } => (observable.as_str(), bin.as_ref()),
            bin => (self.observable.as_str(), bin),
        }
    }

    /// Definition-independent checks; [`Self::bind`] adds the layout checks.
    pub fn validate(&self, component: &str) -> Result<(), String> {
        if self.observable.trim().is_empty() {
            return Err(format!(
                "observable component '{component}' needs an observable"
            ));
        }
        if self.bins.is_empty() {
            return Err(format!(
                "observable component '{component}' needs at least one weighted bin"
            ));
        }
        let mut seen = BTreeSet::new();
        for (selector, weight) in &self.bins {
            if !weight.is_finite() {
                return Err(format!(
                    "observable component '{component}' has a non-finite weight for {selector}"
                ));
            }
            let (observable, bin) = self.target(selector);
            if observable.trim().is_empty() {
                return Err(format!(
                    "observable component '{component}' needs an observable for {selector}"
                ));
            }
            match bin {
                BinSelector::Qualified { .. } => {
                    return Err(format!(
                        "observable component '{component}' nests qualified selectors in {selector}; qualify an index or a label"
                    ));
                }
                BinSelector::Label(label) if label.is_empty() => {
                    return Err(format!(
                        "observable component '{component}' has an empty bin label"
                    ));
                }
                BinSelector::Index(_) | BinSelector::Label(_) => {}
            }
            if !seen.insert(selector) {
                return Err(format!(
                    "observable component '{component}' repeats {selector}"
                ));
            }
        }
        Ok(())
    }

    /// Replaces labels by canonical indices, checks every index against its
    /// observable's layout and binds each observable to its position in the
    /// definition, which is the `observable_index` carried by prepared samples.
    /// Selections are sorted by observable and bin, so selecting the same bins by
    /// label, by index or qualified binds identically, and each (observable,
    /// canonical bin) may be selected only once.
    #[cfg(feature = "observables")]
    pub fn bind(
        &self,
        component: &str,
        definition: &ObservableBundleDefinition,
    ) -> Result<BoundObservableComponent, String> {
        self.validate(component)?;
        let layout = |observable: &str| {
            definition
                .histograms()
                .enumerate()
                .find_map(|(index, (name, histogram))| {
                    (name == observable).then_some((index, histogram))
                })
                .ok_or_else(|| {
                    format!(
                        "observable component '{component}' names '{observable}', which is not a configured observable"
                    )
                })
        };
        // The default must name a configured observable even if every bin is qualified.
        layout(&self.observable)?;
        let mut observables = BTreeMap::<usize, Vec<(usize, f64)>>::new();
        for (selector, weight) in &self.bins {
            let (observable, bin) = self.target(selector);
            let (observable_index, histogram) = layout(observable)?;
            let n = histogram.n_bins;
            let index = match bin {
                BinSelector::Index(index) if *index < n + 2 => *index,
                BinSelector::Index(index) => {
                    return Err(format!(
                        "observable component '{component}' selects bin {index} of '{observable}'; valid canonical indices are 0..{n} with flows {n} and {}",
                        n + 1
                    ));
                }
                // `bin_labels` follows canonical order; flows carry no label.
                BinSelector::Label(label) => {
                    let mut matches = histogram
                        .bin_labels
                        .iter()
                        .enumerate()
                        .filter(|(_, candidate)| candidate.as_deref() == Some(label.as_str()))
                        .map(|(index, _)| index);
                    match (matches.next(), matches.next()) {
                        (Some(index), None) => index,
                        (Some(first), Some(second)) => {
                            return Err(format!(
                                "observable component '{component}': label '{label}' names several bins of '{observable}' (canonical {first}, {second}, ...); select them by index"
                            ));
                        }
                        (None, _) => {
                            return Err(format!(
                                "observable component '{component}': no bin of '{observable}' is labelled '{label}'{}",
                                if histogram.bin_labels.iter().any(Option::is_some) {
                                    ""
                                } else {
                                    "; it has no bin labels, select bins by index"
                                }
                            ));
                        }
                    }
                }
                BinSelector::Qualified { .. } => {
                    unreachable!("validate rejects nested qualified selectors")
                }
            };
            let bins = observables.entry(observable_index).or_default();
            if bins.iter().any(|(selected, _)| *selected == index) {
                return Err(format!(
                    "observable component '{component}' selects canonical bin {index} of '{observable}' twice (again as {selector})"
                ));
            }
            bins.push((index, *weight));
        }
        Ok(BoundObservableComponent {
            observables: observables
                .into_iter()
                .map(|(observable, mut bins)| {
                    bins.sort_unstable_by_key(|(index, _)| *index);
                    (observable, bins)
                })
                .collect(),
            projection: self.projection,
        })
    }
}

/// An observable component bound to one observable definition.
#[cfg(feature = "observables")]
#[derive(Debug, Clone, PartialEq)]
pub struct BoundObservableComponent {
    /// Each selected observable's position in the definition with its
    /// `(canonical bin, weight)` pairs, both sorted by index and unique.
    observables: Vec<(usize, Vec<(usize, f64)>)>,
    projection: CombinationProjection,
}

#[cfg(feature = "observables")]
impl BoundObservableComponent {
    /// The component's value for one prepared draw. Sample weights already
    /// include `total_weight`, which is divided out before projecting so that
    /// accumulators apply the sampler weight exactly once (`w·c²` for `abs_sq`).
    /// Every selected bin of the draw contributes once. Bins of several
    /// observables are summed by [`CompensatedDot`], so that cancellation across
    /// observables keeps its remainder; a single observable keeps the plain sum,
    /// bit for bit. An absent histogram or bin contributes zero; the draw still
    /// counts.
    pub fn value(&self, sample: &ObservableSample, total_weight: f64) -> Result<f64, Error> {
        if total_weight == 0.0 {
            return Ok(0.0);
        }
        let combined = if self.observables.len() == 1 {
            let mut sum = 0.0;
            self.for_each_selected(sample, |weight, contribution| sum += weight * contribution)?;
            sum
        } else {
            let mut dot = CompensatedDot::default();
            self.for_each_selected(sample, |weight, contribution| {
                dot.add_product(weight, contribution)
            })?;
            dot.total()
        };
        Ok(self.projection.apply(combined / total_weight))
    }

    /// Calls `add(weight, contribution)` once for each selected bin the draw fills.
    fn for_each_selected(
        &self,
        sample: &ObservableSample,
        mut add: impl FnMut(f64, f64),
    ) -> Result<(), Error> {
        // Histograms and selections are sorted by observable index, and their
        // bins by canonical index.
        let mut histograms = sample.histograms().iter().peekable();
        for (observable, selection) in &self.observables {
            while histograms
                .next_if(|histogram| histogram.observable_index < *observable)
                .is_some()
            {}
            let Some(histogram) =
                histograms.next_if(|histogram| histogram.observable_index == *observable)
            else {
                continue;
            };
            // An invalid coordinate or weight is omitted by the producer.
            // Its destination bin is unknown, so even an apparently empty
            // selection from this histogram is unsafe for a contrast.
            if histogram.statistics.nan_value_count != 0 {
                return Err(Error::eval(format!(
                    "selected observable {observable} dropped {} invalid fills",
                    histogram.statistics.nan_value_count
                )));
            }
            let mut selected = selection.iter().peekable();
            for bin in &histogram.bins {
                while selected.next_if(|(index, _)| *index < bin.index).is_some() {}
                if let Some((_, weight)) = selected.next_if(|(index, _)| *index == bin.index) {
                    add(*weight, bin.weight);
                }
            }
        }
        Ok(())
    }
}

/// Ogita, Rump and Oishi's `Dot2` accumulates the product and addition
/// roundoff in a second sum. This reduces cancellation error in `N − a·D`.
/// The correction still rounds. Overflow produces a non-finite total that
/// evaluation rejects.
#[cfg(feature = "observables")]
#[derive(Debug, Default)]
struct CompensatedDot {
    sum: f64,
    compensation: f64,
}

#[cfg(feature = "observables")]
impl CompensatedDot {
    fn add_product(&mut self, a: f64, b: f64) {
        let product = a * b;
        let product_error = a.mul_add(b, -product);
        let sum = self.sum + product;
        let shift = sum - self.sum;
        let sum_error = (self.sum - (sum - shift)) + (product - shift);
        self.sum = sum;
        self.compensation += product_error + sum_error;
    }

    fn total(&self) -> f64 {
        self.sum + self.compensation
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct GammaLoopParams {
    pub state_folder: PathBuf,
    pub process_id: Option<ProcessRef>,
    pub integrand_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub graph_groups: Option<Vec<usize>>,
    pub momentum_space: bool,
    pub use_f128: bool,
    pub training_projection: TrainingProjection,
    /// Fail a call at the first row that GammaLoop flags as NaN or unstable, for
    /// every request. By default, values-only and histogram requests keep the
    /// row's finite substitute with a warning; named observable components and
    /// `group_mean` reject such rows regardless. A rejected row is not recovered:
    /// a retry of the same batch fails again. Omitted from serialized
    /// configurations while `false`. Excludes [`Self::zero_flagged_rows`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reject_flagged_rows: bool,
    /// Replace every requested output of a row that GammaLoop flags as NaN or
    /// unstable by zero, with a warning, for every request including named
    /// observable components. The row still counts as a draw and in the
    /// `count_nan_or_unstable` diagnostics; its events and smooth bins are
    /// discarded, so histograms receive an empty draw. Nonfinite values and
    /// smooth bins still fail the call, and `group_mean` still rejects a flagged
    /// view. Omitted from serialized configurations while `false`. Excludes
    /// [`Self::reject_flagged_rows`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub zero_flagged_rows: bool,
    /// Real output components beside `real` and `imag`, keyed by component name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub observable_components: BTreeMap<String, ObservableComponent>,
    /// Replace physics with known normalization and second-moment targets.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_gaussian: Option<GaussianReferenceFunction>,
    pub preprocessing: GammaLoopPreprocessing,
    /// Data-only settings changes supported by GammaLoop metadata discovery.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub runtime_overrides: serde_json::Value,
}

impl GammaLoopParams {
    /// Definition-independent checks of the observable components and of the
    /// training projection that may name one; binding adds the layout checks.
    pub fn validate_outputs(&self) -> Result<(), String> {
        if self.reject_flagged_rows && self.zero_flagged_rows {
            return Err(
                "reject_flagged_rows and zero_flagged_rows are mutually exclusive: set at most one"
                    .into(),
            );
        }
        for (name, component) in &self.observable_components {
            if name.trim().is_empty() || matches!(name.as_str(), "real" | "imag" | "value") {
                return Err(format!(
                    "observable component name '{name}' must be nonempty and differ from real, imag and value"
                ));
            }
            component.validate(name)?;
        }
        if let TrainingProjection::Component(name) = &self.training_projection
            && !self.observable_components.contains_key(name)
        {
            return Err(format!(
                "training_projection names component '{name}', which is not one of the evaluator's observable_components"
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct GammaLoopPreprocessing {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    pub read_only: bool,
}

impl Default for GammaLoopPreprocessing {
    fn default() -> Self {
        Self {
            commands: Vec::new(),
            read_only: true,
        }
    }
}

impl Default for GammaLoopParams {
    fn default() -> Self {
        Self {
            state_folder: PathBuf::from("./gammaloop_state"),
            process_id: None,
            integrand_name: None,
            graph_groups: None,
            momentum_space: false,
            use_f128: false,
            training_projection: TrainingProjection::default(),
            reject_flagged_rows: false,
            zero_flagged_rows: false,
            observable_components: BTreeMap::new(),
            reference_gaussian: None,
            preprocessing: GammaLoopPreprocessing::default(),
            runtime_overrides: serde_json::Value::Null,
        }
    }
}

#[cfg(all(test, feature = "observables"))]
mod tests {
    use super::*;
    use feynkit_observables::{
        BinContribution, HistogramSample, HistogramStatisticsSnapshot, ObservableBundleDefinition,
        ObservableSample,
    };

    /// A continuous two-bin `b` beside a labelled discrete `c`, whose canonical
    /// indices are `bin_id - 3`; `forward` labels two bins. `b` precedes `c`.
    fn definition() -> ObservableBundleDefinition {
        ObservableBundleDefinition::new(&serde_json::from_value(serde_json::json!({
            "quantities":{"x":{"type":"particle","pdgs":[1],"quantity":"Px"},
                "id":{"type":"graph_id"}},
            "observables":{
                "b":{"quantity":"x","x_min":-1.,"x_max":1.,"n_bins":2,"include_upper_edge":true},
                "c":{"quantity":"id","kind":"discrete",
                    "domain":{"type":"explicit_range","min":3,"max":6},
                    "labels":{"type":"custom","labels":["up","down","forward","forward"]}}}
        })).unwrap())
        .unwrap()
    }

    fn component(observable: &str, bins: Vec<(BinSelector, f64)>) -> ObservableComponent {
        ObservableComponent {
            observable: observable.into(),
            bins,
            projection: CombinationProjection::Real,
        }
    }

    /// `c`'s `down` and canonical 0 with `b`'s 1 and overflow, and `c`'s overflow.
    fn mixed(projection: CombinationProjection) -> ObservableComponent {
        ObservableComponent {
            projection,
            ..component(
                "c",
                vec![
                    ("down".into(), 1.0),
                    (BinSelector::qualified("b", 1), -0.5),
                    (BinSelector::qualified("b", 3), 2.0),
                    (0.into(), -1.0),
                    (BinSelector::qualified("c", 5), 0.25),
                ],
            )
        }
    }

    /// A prepared draw of the fixture definition with these weighted
    /// `(bin, contribution)` fills of `b` and `c`; `None` leaves a histogram absent.
    fn draw(
        definition: &ObservableBundleDefinition,
        fills: [Option<&[(usize, f64)]>; 2],
    ) -> ObservableSample {
        let histograms = definition
            .histograms()
            .zip(fills)
            .enumerate()
            .filter_map(|(observable_index, ((_, histogram), bins))| {
                let bins = bins?;
                Some(HistogramSample {
                    observable_index,
                    bins: bins
                        .iter()
                        .map(|&(index, weight)| BinContribution {
                            index,
                            weight,
                            entry_count: 1,
                            mitigated_fill_count: 0,
                        })
                        .collect(),
                    statistics: HistogramStatisticsSnapshot {
                        in_range_entry_count: bins
                            .iter()
                            .filter(|(index, _)| *index < histogram.n_bins)
                            .count(),
                        ..Default::default()
                    },
                })
            })
            .collect();
        ObservableSample::new(definition, histograms).unwrap()
    }

    #[test]
    fn labels_bind_to_sorted_canonical_indices() {
        let definition = definition();
        let bound = component("c", vec![("down".into(), 1.0), (0.into(), -1.0)])
            .bind("afb", &definition)
            .unwrap();
        assert_eq!(bound.observables, vec![(1, vec![(0, -1.0), (1, 1.0)])]);
        // The same bins by index bind identically.
        assert_eq!(
            component("c", vec![(1.into(), 1.0), (0.into(), -1.0)])
                .bind("afb", &definition)
                .unwrap(),
            bound
        );
        // Flows of four discrete bins are 4 and 5; they carry no label.
        component("c", vec![(5.into(), 1.0)])
            .bind("afb", &definition)
            .unwrap();
        for (component, message) in [
            (
                component("c", vec![("forward".into(), 1.0)]),
                "names several bins of 'c' (canonical 2, 3, ...)",
            ),
            (
                component("c", vec![("sideways".into(), 1.0)]),
                "no bin of 'c' is labelled 'sideways'",
            ),
            (
                component("b", vec![("forward".into(), 1.0)]),
                "it has no bin labels",
            ),
            (
                component("c", vec![("up".into(), 1.0), (0.into(), 1.0)]),
                "selects canonical bin 0 of 'c' twice (again as bin 0)",
            ),
            (
                component("c", vec![("up".into(), 1.0), ("up".into(), 2.0)]),
                "repeats bin 'up'",
            ),
            (component("c", vec![("".into(), 1.0)]), "empty bin label"),
            (
                component("c", vec![(0.into(), f64::NAN)]),
                "non-finite weight for bin 0",
            ),
            (
                component("c", vec![(6.into(), 1.0)]),
                "selects bin 6 of 'c'",
            ),
            (component("c", vec![]), "at least one weighted bin"),
            (
                component("missing", vec![(0.into(), 1.0)]),
                "names 'missing', which is not a configured observable",
            ),
        ] {
            let error = component.bind("afb", &definition).unwrap_err();
            assert!(
                error.starts_with("observable component 'afb'") && error.contains(message),
                "{error}"
            );
        }
    }

    #[test]
    fn qualified_selectors_bind_across_observables_in_canonical_order() {
        let definition = definition();
        let bound = mixed(CombinationProjection::Real)
            .bind("mixed", &definition)
            .unwrap();
        assert_eq!(
            bound.observables,
            vec![
                (0, vec![(1, -0.5), (3, 2.0)]),
                (1, vec![(0, -1.0), (1, 1.0), (5, 0.25)]),
            ]
        );
        // Another default observable, qualified defaults and labels for indices
        // bind identically.
        let rewritten = component(
            "b",
            vec![
                (BinSelector::qualified("c", 5), 0.25),
                (3.into(), 2.0),
                (BinSelector::qualified("c", "up"), -1.0),
                (BinSelector::qualified("b", 1), -0.5),
                (BinSelector::qualified("c", "down"), 1.0),
            ],
        );
        assert_eq!(rewritten.bind("mixed", &definition).unwrap(), bound);
    }

    #[test]
    fn qualified_selectors_reject_aliases_nesting_and_malformed_tables() {
        let definition = definition();
        let nested = BinSelector::qualified("b", BinSelector::qualified("c", 0));
        for (bins, message) in [
            (
                vec![(0.into(), 1.0), (BinSelector::qualified("c", 0), 2.0)],
                "selects canonical bin 0 of 'c' twice (again as bin 0 of 'c')",
            ),
            (
                vec![
                    (BinSelector::qualified("c", "up"), 1.0),
                    (BinSelector::qualified("c", 0), 2.0),
                ],
                "selects canonical bin 0 of 'c' twice (again as bin 0 of 'c')",
            ),
            (
                vec![
                    (BinSelector::qualified("b", 1), 1.0),
                    (BinSelector::qualified("b", 1), -1.0),
                ],
                "repeats bin 1 of 'b'",
            ),
            (
                vec![(BinSelector::qualified("missing", 0), 1.0)],
                "names 'missing', which is not a configured observable",
            ),
            (
                vec![(BinSelector::qualified("b", 4), 1.0)],
                "selects bin 4 of 'b'",
            ),
            (
                vec![(BinSelector::qualified("b", "x"), 1.0)],
                "it has no bin labels",
            ),
            (
                vec![(BinSelector::qualified(" ", 0), 1.0)],
                "needs an observable for bin 0 of ' '",
            ),
            (
                vec![(BinSelector::qualified("b", ""), 1.0)],
                "empty bin label",
            ),
            (
                vec![(BinSelector::qualified("b", 0), f64::INFINITY)],
                "non-finite weight for bin 0 of 'b'",
            ),
            (
                vec![(nested, 1.0)],
                "nests qualified selectors in bin 0 of 'c' of 'b'",
            ),
        ] {
            let error = component("c", bins).bind("ratio", &definition).unwrap_err();
            assert!(
                error.starts_with("observable component 'ratio'") && error.contains(message),
                "{error}"
            );
        }
        // The default observable must exist even if every bin is qualified.
        let error = component("missing", vec![(BinSelector::qualified("b", 0), 1.0)])
            .bind("ratio", &definition)
            .unwrap_err();
        assert!(
            error.contains("names 'missing', which is not a configured observable"),
            "{error}"
        );
        // A table holds exactly `observable` and an unqualified `bin`.
        for (bin, message) in [
            (
                "{ observable = 'b', bin = 0, weight = 1.0 }",
                "unknown field `weight`",
            ),
            (
                "{ observable = 'b', bin = { observable = 'c', bin = 0 } }",
                "qualified selectors do not nest",
            ),
            ("{ observable = 'b' }", "missing field `bin`"),
            ("{ bin = 0 }", "missing field `observable`"),
            ("{ observable = 'b', bin = -1 }", "flows are B and B + 1"),
        ] {
            let card = format!("observable = 'c'\nbins = [[{bin}, 1.0]]");
            let error = toml::from_str::<ObservableComponent>(&card).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
    }

    #[test]
    fn values_sum_each_draw_once_and_divide_its_weight_out() {
        let definition = definition();
        let linear = mixed(CombinationProjection::Real)
            .bind("mixed", &definition)
            .unwrap();
        // `b`'s 0 and `c`'s 2 are not selected; absent histograms and bins are zero.
        for (fills, combined) in [
            (
                [
                    Some(&[(0, 7.0), (1, 4.0)][..]),
                    Some(&[(0, 1.0), (1, 6.0), (2, 9.0), (5, -8.0)][..]),
                ],
                1.0,
            ),
            ([None, Some(&[(1, 2.0)][..])], 2.0),
            ([Some(&[(3, 1.5)][..]), None], 3.0),
            ([Some(&[(0, 7.0)][..]), Some(&[][..])], 0.0),
            ([None, None], 0.0),
        ] {
            let sample = draw(&definition, fills);
            for weight in [1.0, 0.5, -4.0, 3.0] {
                assert_eq!(linear.value(&sample, weight).unwrap(), combined / weight);
            }
            assert_eq!(linear.value(&sample, 0.0).unwrap(), 0.0);
        }
    }

    #[test]
    fn an_invalid_fill_fails_only_components_that_read_its_histogram() {
        let def = definition();
        let incomplete = ObservableSample::new(
            &def,
            vec![HistogramSample {
                observable_index: 0,
                bins: vec![],
                statistics: HistogramStatisticsSnapshot {
                    nan_value_count: 1,
                    ..Default::default()
                },
            }],
        )
        .unwrap();
        let skipped = component("c", vec![("up".into(), 1.0)])
            .bind("other", &def)
            .unwrap();
        assert_eq!(skipped.value(&incomplete, 1.0).unwrap(), 0.0);
        for source in [
            component("b", vec![(1.into(), 1.0)]),
            mixed(CombinationProjection::Real),
        ] {
            let selected = source.bind("contrast", &def).unwrap();
            let error = selected.value(&incomplete, 1.0).unwrap_err();
            assert!(error.to_string().contains("dropped 1 invalid"), "{error}");
        }
    }

    #[test]
    fn cancelling_observables_keep_their_remainder_before_projection() {
        let definition = definition();
        // N − a·D with an inexact `a`: the rounded product equals N, so a plain sum
        // vanishes, while the exact difference of the stored values is 2⁻⁵⁵.
        let (a, d) = (0.1, 3.0);
        let n = a * d;
        assert_eq!(n - a * d, 0.0);
        let sample = draw(&definition, [Some(&[(1, n)][..]), Some(&[(1, d)][..])]);
        let single = draw(&definition, [Some(&[(0, d), (1, n)][..]), None]);
        let weight = 2.5;
        let remainder = f64::EPSILON / 8.0 / weight;
        for sign in [1.0, -1.0] {
            for (projection, expected) in [
                (CombinationProjection::Real, sign * remainder),
                (CombinationProjection::Abs, remainder),
                (CombinationProjection::AbsSq, remainder * remainder),
            ] {
                let residual = ObservableComponent {
                    observable: "b".into(),
                    bins: vec![
                        (1.into(), sign),
                        (BinSelector::qualified("c", "down"), -sign * a),
                    ],
                    projection,
                };
                let value = residual
                    .bind("residual", &definition)
                    .unwrap()
                    .value(&sample, weight)
                    .unwrap();
                assert_eq!(value, expected, "{projection:?} of {sign}·(N − a·D)");
                // Within one observable, components keep their earlier plain sum.
                let within = ObservableComponent {
                    observable: "b".into(),
                    bins: vec![(1.into(), sign), (0.into(), -sign * a)],
                    projection,
                };
                let value = within
                    .bind("within", &definition)
                    .unwrap()
                    .value(&single, weight)
                    .unwrap();
                assert_eq!(value, 0.0, "{projection:?} of {sign}·(N − a·D) within 'b'");
            }
        }
    }

    #[test]
    fn qualified_selectors_roundtrip_as_written() {
        let card = r#"
            observable = "c"
            bins = [["down", 1.0], [{ observable = "b", bin = 1 }, -0.1], [{ observable = "c", bin = "up" }, -1.0], [3, 0.5]]
            projection = "abs_sq"
        "#;
        let component: ObservableComponent = toml::from_str(card).unwrap();
        assert_eq!(
            component,
            ObservableComponent {
                observable: "c".into(),
                bins: vec![
                    ("down".into(), 1.0),
                    (BinSelector::qualified("b", 1), -0.1),
                    (BinSelector::qualified("c", "up"), -1.0),
                    (3.into(), 0.5),
                ],
                projection: CombinationProjection::AbsSq,
            }
        );
        // Tasks store the selectors as written.
        let stored = serde_json::to_value(&component).unwrap();
        assert_eq!(
            stored["bins"],
            serde_json::json!([
                ["down", 1.0],
                [{"observable": "b", "bin": 1}, -0.1],
                [{"observable": "c", "bin": "up"}, -1.0],
                [3, 0.5]
            ])
        );
        assert_eq!(
            serde_json::from_value::<ObservableComponent>(stored).unwrap(),
            component
        );
        let written = toml::to_string(&component).unwrap();
        assert_eq!(
            toml::from_str::<ObservableComponent>(&written).unwrap(),
            component
        );
    }
}
