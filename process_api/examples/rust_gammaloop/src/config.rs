//! GammaLoop evaluator settings, as written in run cards and worker arguments.
#[cfg(feature = "gammaloop")]
use gammaloop_api::state::ProcessRef;
#[cfg(feature = "gammaloop")]
use gammalooprs::integrands::process::GaussianReferenceFunction;
use serde::{Deserialize, Serialize};
#[cfg(not(feature = "gammaloop"))]
use serde_json::Value as ProcessRef;
#[cfg(not(feature = "gammaloop"))]
use serde_json::Value as GaussianReferenceFunction;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Per-draw value used for sampler training, stratification and stopping. The
/// cross-section estimate is independent of this choice. Externally tagged, so
/// unit variants remain plain strings and `{ component = "afb" }` names one of
/// the evaluator's [`GammaLoopParams::observable_components`].
#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TrainingProjection {
    #[default]
    Real,
    Imag,
    Abs,
    AbsSq,
    /// A real output component beside `real` and `imag`, used as is.
    Component(String),
}

impl TrainingProjection {
    /// Projection of a complex integrand value; a named component is evaluated
    /// by the evaluator instead.
    pub fn project_complex(&self, value: num::Complex<f64>) -> Option<f64> {
        match self {
            Self::Real => Some(value.re),
            Self::Imag => Some(value.im),
            Self::Abs => Some(value.norm()),
            Self::AbsSq => Some(value.norm_sqr()),
            Self::Component(_) => None,
        }
    }

    /// The output component carrying the training value, beyond `real` and `imag`.
    pub fn component(&self) -> Option<&str> {
        match self {
            Self::Component(name) => Some(name),
            _ => None,
        }
    }

    /// Projections whose moments are not components of the complex estimate.
    pub fn uses_auxiliary_statistics(&self) -> bool {
        matches!(self, Self::AbsSq | Self::Component(_))
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Real => "real",
            Self::Imag => "imag",
            Self::Abs => "abs",
            Self::AbsSq => "abs_sq",
            Self::Component(name) => name,
        }
    }
}

impl From<&TrainingProjection> for gammaboard_process::ScalarProjection {
    fn from(projection: &TrainingProjection) -> Self {
        match projection {
            TrainingProjection::Real => Self::Real,
            TrainingProjection::Imag => Self::Imag,
            TrainingProjection::Abs => Self::Abs,
            TrainingProjection::AbsSq => Self::AbsSq,
            TrainingProjection::Component(name) => Self::Component(name.clone()),
        }
    }
}

impl From<gammaboard_process::ScalarProjection> for TrainingProjection {
    fn from(projection: gammaboard_process::ScalarProjection) -> Self {
        use gammaboard_process::ScalarProjection;
        match projection {
            ScalarProjection::Real => Self::Real,
            ScalarProjection::Imag => Self::Imag,
            ScalarProjection::Abs => Self::Abs,
            ScalarProjection::AbsSq => Self::AbsSq,
            ScalarProjection::Component(name) => Self::Component(name),
        }
    }
}

/// A real output component formed per draw from one configured observable:
/// `c = Σ λᵢ hᵢ / w`, where `hᵢ` is the draw's weighted contribution to bin `i`
/// and `w` its sampler weight. `c` is therefore unweighted like `real` and
/// `imag`, and accumulators apply `w` once. Each histogram is phase-projected by
/// its definition, so `c` is real. For example, F − B over a two-bin CosTheta
/// histogram is `bins = [[0, -1.0], [1, 1.0]]`, and a labelled discrete histogram
/// can use `bins = [["forward", 1.0], ["backward", -1.0]]`.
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

/// One bin of an observable, written as an integer or a string. Configurations
/// travel as TOML or JSON only, so no index-encoded form is provided.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum BinSelector {
    /// Canonical index. Continuous bins use their order; a discrete bin's index is
    /// `bin_id - min_bin_id`, not its display position. For `B` bins, `B` and
    /// `B + 1` select underflow and overflow.
    Index(usize),
    /// The label a discrete bin carries in the definition, whether configured or
    /// inferred (for example graph names). It must name exactly one bin.
    Label(String),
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

impl std::fmt::Display for BinSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Index(index) => write!(f, "bin {index}"),
            Self::Label(label) => write!(f, "bin '{label}'"),
        }
    }
}

impl Serialize for BinSelector {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Index(index) => serializer.serialize_u64(*index as u64),
            Self::Label(label) => serializer.serialize_str(label),
        }
    }
}

impl<'de> Deserialize<'de> for BinSelector {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = BinSelector;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a nonnegative canonical bin index or a bin label")
            }
            fn visit_u64<E: serde::de::Error>(self, index: u64) -> Result<Self::Value, E> {
                usize::try_from(index)
                    .map(BinSelector::Index)
                    .map_err(|_| E::custom("bin index out of range"))
            }
            fn visit_i64<E: serde::de::Error>(self, index: i64) -> Result<Self::Value, E> {
                u64::try_from(index)
                    .map_err(|_| E::custom("bin indices are nonnegative; flows are B and B + 1"))
                    .and_then(|index| self.visit_u64(index))
            }
            fn visit_str<E: serde::de::Error>(self, label: &str) -> Result<Self::Value, E> {
                Ok(BinSelector::Label(label.into()))
            }
        }
        deserializer.deserialize_any(Visitor)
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
        let mut seen = std::collections::BTreeSet::new();
        for (bin, weight) in &self.bins {
            if !weight.is_finite() {
                return Err(format!(
                    "observable component '{component}' has a non-finite weight for {bin}"
                ));
            }
            if matches!(bin, BinSelector::Label(label) if label.is_empty()) {
                return Err(format!(
                    "observable component '{component}' has an empty bin label"
                ));
            }
            if !seen.insert(bin) {
                return Err(format!("observable component '{component}' repeats {bin}"));
            }
        }
        Ok(())
    }

    /// Replaces labels by canonical indices, checks every index against the
    /// observable's layout and binds to the observable's position in the
    /// definition, which is the `observable_index` carried by prepared samples.
    /// Bins are sorted, so selecting the same bins by label or by index binds
    /// identically.
    #[cfg(feature = "observables")]
    pub fn bind(
        &self,
        component: &str,
        definition: &feynkit_observables::ObservableBundleDefinition,
    ) -> Result<BoundObservableComponent, String> {
        self.validate(component)?;
        let observable = &self.observable;
        let (observable_index, histogram) = definition
            .histograms()
            .enumerate()
            .find_map(|(index, (name, histogram))| {
                (name == observable).then_some((index, histogram))
            })
            .ok_or_else(|| {
                format!(
                    "observable component '{component}' names '{observable}', which is not a configured observable"
                )
            })?;
        let n = histogram.n_bins;
        let mut bins = Vec::with_capacity(self.bins.len());
        for (bin, weight) in &self.bins {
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
            };
            if bins.iter().any(|(selected, _)| *selected == index) {
                return Err(format!(
                    "observable component '{component}' selects canonical bin {index} twice (again as {bin})"
                ));
            }
            bins.push((index, *weight));
        }
        bins.sort_unstable_by_key(|(index, _)| *index);
        Ok(BoundObservableComponent {
            observable_index,
            bins,
            projection: self.projection,
        })
    }
}

/// An observable component bound to one observable definition.
#[cfg(feature = "observables")]
#[derive(Debug, Clone, PartialEq)]
pub struct BoundObservableComponent {
    observable_index: usize,
    bins: Vec<(usize, f64)>,
    projection: CombinationProjection,
}

#[cfg(feature = "observables")]
impl BoundObservableComponent {
    /// The component's value for one prepared draw. Sample weights already
    /// include `total_weight`, which is divided out before projecting so that
    /// accumulators apply the sampler weight exactly once (`w·c²` for `abs_sq`).
    /// An absent histogram is a counted draw with `c = 0`.
    pub fn value(&self, sample: &feynkit_observables::ObservableSample, total_weight: f64) -> f64 {
        if total_weight == 0.0 {
            return 0.0;
        }
        let combined = sample
            .histograms()
            .iter()
            .find(|histogram| histogram.observable_index == self.observable_index)
            .map_or(0.0, |histogram| {
                // Both lists are sorted by canonical index.
                let (mut sum, mut selected) = (0.0, self.bins.iter().peekable());
                for bin in &histogram.bins {
                    while selected.next_if(|(index, _)| *index < bin.index).is_some() {}
                    if let Some((_, weight)) = selected.next_if(|(index, _)| *index == bin.index) {
                        sum += weight * bin.weight;
                    }
                }
                sum
            });
        self.projection.apply(combined / total_weight)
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
    use feynkit_observables::ObservableBundleDefinition;

    /// A continuous two-bin `b` beside a labelled discrete `c`, whose canonical
    /// indices are `bin_id - 3`; `forward` labels two bins.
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

    #[test]
    fn labels_bind_to_sorted_canonical_indices() {
        let definition = definition();
        let bound = component("c", vec![("down".into(), 1.0), (0.into(), -1.0)])
            .bind("afb", &definition)
            .unwrap();
        assert_eq!(bound.observable_index, 1);
        assert_eq!(bound.bins, vec![(0, -1.0), (1, 1.0)]);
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
                "selects canonical bin 0 twice (again as bin 0)",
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
}
