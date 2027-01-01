//! Integration over momentum space modulo rotations and an overall scale.
//!
//! The child evaluates `f(K)` at `L ≥ 1` three-momenta, `3L` continuous coordinates in
//! the order `k₁ₓ, k₁ᵧ, k₁_z, k₂ₓ, …`. If `f` is invariant under a rotation of all
//! momenta, or homogeneous of degree `−3L`, the integral over that direction is known.
//! The wrapper exposes unit-cube coordinates of the remaining directions, evaluates the
//! child on one representative of each orbit, and multiplies its output by the density
//! of the orbit. Samplers see an ordinary domain with fewer continuous coordinates.
//!
//! The assumed symmetry of the output components and of the histograms is tested on
//! random momenta whenever the evaluator is built, in `verify`.
//! See `docs/symmetry-quotient.md`.

#[cfg(feature = "symbolica")]
mod histograms;
mod math;
#[cfg(test)]
mod tests;
mod verify;

use self::math::{Group, Quotient, QuotientMap};
use self::verify::verify_symmetry;
use crate::Domain;
use crate::core::{EngineError, EvaluatorConfig};
use crate::evaluation::{
    Batch, CombinationProjection, EvaluationRequest, Evaluator, EvaluatorDescriptor, Point,
    SampleOutput, WeightFactor, evaluate_requested,
};
use gammaboard_process::{DiscreteAxisRole, DomainBranch};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use std::collections::BTreeMap;

/// Label of the factor carrying the density of the orbit into the child's weight.
const JACOBIAN: &str = "symmetry_quotient_jacobian";

/// Rotations under which the child's integrand is invariant, applied to all momenta.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymmetryMode {
    #[default]
    None,
    /// Rotations about [`SymmetryQuotientParams::axis`].
    So2,
    /// All proper rotations. Parity is not assumed.
    So3,
}

impl SymmetryMode {
    fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::So2 => "so2",
            Self::So3 => "so3",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NamedAxis {
    X,
    Y,
    Z,
}

/// The rotation axis of [`SymmetryMode::So2`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "a symmetry axis is \"x\", \"y\", \"z\" or a vector of three numbers"
)]
pub enum SymmetryAxis {
    Named(NamedAxis),
    /// A finite, nonzero vector of any length.
    Vector([f64; 3]),
}

impl SymmetryAxis {
    fn vector(self) -> [f64; 3] {
        match self {
            Self::Named(NamedAxis::X) => [1.0, 0.0, 0.0],
            Self::Named(NamedAxis::Y) => [0.0, 1.0, 0.0],
            Self::Named(NamedAxis::Z) => [0.0, 0.0, 1.0],
            Self::Vector(vector) => vector,
        }
    }
}

/// How the unit cube covers the sphere of directions in the quotient.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymmetrySphereMap {
    /// Inverts the exact cumulative distribution of every angle, so that the density of
    /// the sphere is constant.
    #[default]
    ExactMeasure,
    /// Takes every angle linear in its coordinate. The density is smooth and vanishes
    /// where the orbits or the sphere's coordinates degenerate.
    SmoothAngles,
}

/// The test of the assumed symmetry made by every build of the evaluator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SymmetryVerificationConfig {
    pub enabled: bool,
    /// Random momenta to compare, spread over the discrete branches. Every branch gets at
    /// least one, unless `allow_partial_branches` is set.
    pub samples: usize,
    /// Most discrete branches to probe. A child with more of them fails the check, unless
    /// `allow_partial_branches` is set.
    pub max_branches: usize,
    /// Accept that `samples` momenta leave some discrete branches untested.
    pub allow_partial_branches: bool,
    /// Tolerance relative to the larger of two compared values. For the parts `real` and
    /// `imag` of one complex output this is the larger modulus of the complex number.
    pub rtol: f64,
    /// Absolute tolerance, in the units of the child's components. Zero by default, so
    /// that the check does not depend on the size of the integrand. A positive value must
    /// stay below a thousandth of the largest probed value of every component.
    pub atol: f64,
    /// Accept discrete branches on which every component, or every bin of a histogram,
    /// is zero at every probe, which tests nothing.
    pub allow_zero_probes: bool,
    pub seed: u64,
}

impl Default for SymmetryVerificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            samples: 3,
            max_branches: 64,
            allow_partial_branches: false,
            rtol: 1e-8,
            atol: 0.0,
            allow_zero_probes: false,
            seed: 0x5359_4d51_554f_5449,
        }
    }
}

/// `kind = "symmetry_quotient"`: a `child` evaluator of three-momenta, integrated over
/// the quotient of momentum space by its rotations and, optionally, its overall scale.
///
/// With `symmetry = "none"` and `projective_scale = false` the child is passed through
/// unchanged. Otherwise every leaf of its domain must have `3L` continuous coordinates.
/// Discrete axes are kept, and `L` may differ between branches.
///
/// ```
/// use gammaboard::{Domain, EvaluatorConfig};
///
/// let config: EvaluatorConfig = toml::from_str(
///     "kind = 'symmetry_quotient'\nsymmetry = 'so3'\n\
///      child = { kind = 'unit', continuous_dims = 6 }",
/// )?;
/// assert_eq!(config.kind_str(), "symmetry_quotient");
/// assert_eq!(config.resolve_domain()?, Domain::continuous(3));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(try_from = "SymmetryQuotientInput")]
pub struct SymmetryQuotientParams {
    symmetry: SymmetryMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    axis: Option<SymmetryAxis>,
    projective_scale: bool,
    radial_scale: f64,
    sphere_map: SymmetrySphereMap,
    verify: SymmetryVerificationConfig,
    child: Box<EvaluatorConfig>,
}

/// Unvalidated configuration; see [`SymmetryQuotientParams::new`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SymmetryQuotientInput {
    #[serde(default)]
    symmetry: SymmetryMode,
    axis: Option<SymmetryAxis>,
    #[serde(default)]
    projective_scale: bool,
    #[serde(default = "unit_scale")]
    radial_scale: f64,
    #[serde(default)]
    sphere_map: SymmetrySphereMap,
    #[serde(default)]
    verify: SymmetryVerificationConfig,
    child: Box<EvaluatorConfig>,
}

fn unit_scale() -> f64 {
    1.0
}

impl TryFrom<SymmetryQuotientInput> for SymmetryQuotientParams {
    type Error = EngineError;

    fn try_from(input: SymmetryQuotientInput) -> Result<Self, Self::Error> {
        Self::new(
            input.symmetry,
            input.axis,
            input.projective_scale,
            input.radial_scale,
            input.sphere_map,
            input.verify,
            *input.child,
        )
    }
}

impl SymmetryQuotientParams {
    /// The quotient of `child` by `symmetry` and, with `projective_scale`, by its
    /// overall scale. `axis` applies to [`SymmetryMode::So2`] only and defaults to `z`.
    /// `radial_scale` is the radius of the evaluated sphere with `projective_scale`, and
    /// the scale of the radial map otherwise.
    ///
    /// # Errors
    /// Rejects invalid settings, a nested `symmetry_quotient`, and for an active
    /// quotient a GammaLoop child that does not evaluate momenta, or has an observable
    /// component that is quadratic in its output.
    pub fn new(
        symmetry: SymmetryMode,
        axis: Option<SymmetryAxis>,
        projective_scale: bool,
        radial_scale: f64,
        sphere_map: SymmetrySphereMap,
        verify: SymmetryVerificationConfig,
        child: EvaluatorConfig,
    ) -> Result<Self, EngineError> {
        let axis = match (symmetry, axis) {
            (SymmetryMode::So2, axis) => {
                let axis = axis.unwrap_or(SymmetryAxis::Named(NamedAxis::Z));
                if Group::axial(axis.vector()).is_none() {
                    return Err(EngineError::invalid_input(format!(
                        "symmetry_quotient axis must be a finite, nonzero vector, got {:?}",
                        axis.vector()
                    )));
                }
                Some(axis)
            }
            (_, Some(_)) => {
                return Err(EngineError::invalid_input(format!(
                    "symmetry_quotient axis applies to symmetry = \"so2\" only, not \"{}\"",
                    symmetry.label()
                )));
            }
            (_, None) => None,
        };
        if !(radial_scale.is_finite() && radial_scale > 0.0) {
            return Err(EngineError::invalid_input(format!(
                "symmetry_quotient radial_scale must be finite and positive, got {radial_scale}"
            )));
        }
        for (name, tolerance) in [("rtol", verify.rtol), ("atol", verify.atol)] {
            if !(tolerance.is_finite() && tolerance >= 0.0) {
                return Err(EngineError::invalid_input(format!(
                    "symmetry_quotient verify.{name} must be finite and nonnegative, \
                     got {tolerance}"
                )));
            }
        }
        for (name, count) in [
            ("samples", verify.samples),
            ("max_branches", verify.max_branches),
        ] {
            if verify.enabled && count == 0 {
                return Err(EngineError::invalid_input(format!(
                    "symmetry_quotient verify.{name} must be positive; \
                     set verify.enabled = false to skip the check"
                )));
            }
        }
        let params = Self {
            symmetry,
            axis,
            projective_scale,
            radial_scale,
            sphere_map,
            verify,
            child: Box::new(child),
        };
        params.validate_child()?;
        Ok(params)
    }

    fn validate_child(&self) -> Result<(), EngineError> {
        match self.child() {
            EvaluatorConfig::SymmetryQuotient { .. } => Err(EngineError::invalid_input(
                "symmetry_quotient cannot wrap another symmetry_quotient; \
                 one wrapper can divide by both rotations and the scale",
            )),
            EvaluatorConfig::Gammaloop { params } if self.quotient().is_active() => {
                if !params.momentum_space {
                    return Err(EngineError::invalid_input(
                        "symmetry_quotient supplies three-momenta, but the gammaloop child \
                         expects unit-cube coordinates; set momentum_space = true on the child",
                    ));
                }
                let squared = (params.observable_components.iter())
                    .find(|(_, c)| c.projection == CombinationProjection::AbsSq);
                if let Some((name, _)) = squared {
                    return Err(EngineError::invalid_input(format!(
                        "symmetry_quotient cannot rescale observable component '{name}': its \
                         abs_sq projection squares the integrand before the quotient's \
                         Jacobian is applied; configure projection = \"real\" or \"abs\""
                    )));
                }
                Ok(())
            }
            EvaluatorConfig::Gammaloop { .. }
            | EvaluatorConfig::Unit { .. }
            | EvaluatorConfig::Symbolica { .. }
            | EvaluatorConfig::ProcessEvaluator { .. } => Ok(()),
        }
    }

    pub fn symmetry(&self) -> SymmetryMode {
        self.symmetry
    }

    /// The rotation axis, for [`SymmetryMode::So2`] only.
    pub fn axis(&self) -> Option<SymmetryAxis> {
        self.axis
    }

    pub fn projective_scale(&self) -> bool {
        self.projective_scale
    }

    pub fn radial_scale(&self) -> f64 {
        self.radial_scale
    }

    pub fn sphere_map(&self) -> SymmetrySphereMap {
        self.sphere_map
    }

    pub fn verify(&self) -> &SymmetryVerificationConfig {
        &self.verify
    }

    /// The evaluator of momenta.
    pub fn child(&self) -> &EvaluatorConfig {
        &self.child
    }

    fn quotient(&self) -> Quotient {
        Quotient {
            group: match (self.symmetry, self.axis) {
                (SymmetryMode::So2, Some(axis)) => {
                    Group::axial(axis.vector()).expect("validated symmetry axis")
                }
                (SymmetryMode::So3, _) => Group::Rotations,
                _ => Group::Trivial,
            },
            projective: self.projective_scale,
            radial_scale: self.radial_scale,
            sphere_map: self.sphere_map,
        }
    }

    /// The quotient's domain for a child with domain `child`.
    pub(crate) fn domain(&self, child: &Domain) -> Result<Domain, EngineError> {
        self.quotient().reduced_domain(child)
    }

    /// The child's domain behind the quotient's `domain`.
    pub(crate) fn child_domain(&self, domain: &Domain) -> Result<Domain, EngineError> {
        self.quotient().child_domain(domain)
    }

    /// The child's capabilities over the quotient's domain.
    pub(crate) fn descriptor(
        &self,
        child: EvaluatorDescriptor,
    ) -> Result<EvaluatorDescriptor, EngineError> {
        self.quotient().descriptor(child)
    }

    /// The child's metadata, nested so that it cannot describe the quotient's domain.
    /// Unchanged if nothing is divided out.
    pub(crate) fn metadata(&self, child: JsonValue) -> JsonValue {
        self.quotient().metadata(child)
    }

    /// See [`EvaluatorConfig::set_gammaloop_state_folder`]. Only the folder changes, so
    /// the child stays valid.
    pub(crate) fn set_gammaloop_state_folder(&mut self, folder: std::path::PathBuf) -> bool {
        self.child.set_gammaloop_state_folder(folder)
    }

    /// Caches a process child's discovery; see [`EvaluatorConfig::discover`].
    pub(crate) fn discover(&mut self) -> Result<EvaluatorDescriptor, EngineError> {
        let child = self.child.discover()?;
        self.descriptor(child)
    }
}

/// The configuration value of [`SymmetryMode`] that divides by `group`.
fn rotation_label(group: Group) -> &'static str {
    match group {
        Group::Trivial => SymmetryMode::None,
        Group::Axial(_) => SymmetryMode::So2,
        Group::Rotations => SymmetryMode::So3,
    }
    .label()
}

impl Quotient {
    fn reduced_domain(&self, child: &Domain) -> Result<Domain, EngineError> {
        map_continuous_dims(child, &|dims| {
            if !self.is_active() {
                return Ok(dims);
            }
            let loops = dims / 3;
            if loops == 0 || dims % 3 != 0 {
                return Err(EngineError::invalid_input(format!(
                    "symmetry_quotient needs 3L continuous coordinates, the components of \
                     L >= 1 three-momenta, on every branch; the child has {dims}"
                )));
            }
            if self.normalization(loops).is_none() {
                return Err(EngineError::invalid_input(format!(
                    "the measure of a symmetry_quotient of {dims} coordinates, radial_scale = \
                     {} to the power {dims} times the area of the unit sphere, is not \
                     representable",
                    self.radial_scale
                )));
            }
            Ok(self.reduced_dims(loops))
        })
    }

    fn child_domain(&self, domain: &Domain) -> Result<Domain, EngineError> {
        map_continuous_dims(domain, &|dims| {
            if !self.is_active() {
                return Ok(dims);
            }
            let loops = self.loops(dims).ok_or_else(|| {
                EngineError::invalid_input(format!(
                    "{dims} continuous coordinates do not chart a symmetry_quotient with \
                     symmetry = \"{}\" and projective_scale = {}",
                    rotation_label(self.group),
                    self.projective
                ))
            })?;
            Ok(3 * loops)
        })
    }

    fn descriptor(&self, child: EvaluatorDescriptor) -> Result<EvaluatorDescriptor, EngineError> {
        let descriptor = EvaluatorDescriptor {
            domain: self.reduced_domain(&child.domain)?,
            ..child
        };
        descriptor.validate().map_err(EngineError::build)?;
        Ok(descriptor)
    }

    /// An inactive quotient is the child, whose metadata then describe its own domain.
    fn metadata(&self, child: JsonValue) -> JsonValue {
        if !self.is_active() {
            return child;
        }
        json!({
            "kind": "symmetry_quotient",
            "symmetry": rotation_label(self.group),
            "axis": match self.group {
                Group::Axial([_, _, axis]) => Some(axis),
                Group::Trivial | Group::Rotations => None,
            },
            "projective_scale": self.projective,
            "radial_scale": self.radial_scale,
            "sphere_map": self.sphere_map,
            "child": child,
        })
    }
}

/// Replaces the continuous width of every leaf, keeping all discrete axes and labels.
/// Strata belong to the sampling domain, in front of the evaluator's.
fn map_continuous_dims(
    domain: &Domain,
    width: &dyn Fn(usize) -> Result<usize, EngineError>,
) -> Result<Domain, EngineError> {
    match domain {
        Domain::Rectangular {
            strata_dims: 0,
            discrete_cardinalities,
            continuous_dims,
        } => Ok(Domain::Rectangular {
            strata_dims: 0,
            discrete_cardinalities: discrete_cardinalities.clone(),
            continuous_dims: width(*continuous_dims)?,
        }),
        Domain::Discrete {
            axis_label,
            axis_role: DiscreteAxisRole::Integrand,
            branches,
        } => Ok(Domain::Discrete {
            axis_label: axis_label.clone(),
            axis_role: DiscreteAxisRole::Integrand,
            branches: branches
                .iter()
                .map(|branch| {
                    Ok(DomainBranch {
                        index: branch.index,
                        domain: Box::new(map_continuous_dims(&branch.domain, width)?),
                    })
                })
                .collect::<Result<_, EngineError>>()?,
        }),
        Domain::Rectangular { .. } | Domain::Discrete { .. } => Err(EngineError::invalid_input(
            "a symmetry_quotient domain cannot contain stratum axes",
        )),
    }
}

/// Evaluates the child on one representative of every orbit.
pub(crate) struct SymmetryQuotientEvaluator {
    quotient: Quotient,
    descriptor: EvaluatorDescriptor,
    /// Charts by their number of coordinates; empty for an inactive quotient.
    maps: BTreeMap<usize, QuotientMap>,
    child: Box<dyn Evaluator>,
    /// The startup check still to pass. Nothing is evaluated before it has.
    pending_verify: Option<SymmetryVerificationConfig>,
}

impl SymmetryQuotientEvaluator {
    /// Only [`EvaluatorConfig::build_native`] calls this, inside the build's one
    /// floating-point observation: building the child with its own observation would
    /// restore and discard what loading it changed. The symmetry is verified after that
    /// observation has restored the environment, in [`Evaluator::verify_startup`].
    pub(crate) fn new(params: &SymmetryQuotientParams) -> Result<Self, EngineError> {
        Self::unverified(
            params.quotient(),
            &params.verify,
            params.child.build_native()?,
        )
    }

    fn unverified(
        quotient: Quotient,
        verify: &SymmetryVerificationConfig,
        child: Box<dyn Evaluator>,
    ) -> Result<Self, EngineError> {
        let child_descriptor = child.descriptor();
        let descriptor = quotient.descriptor(child_descriptor.clone())?;
        let mut maps = BTreeMap::new();
        if quotient.is_active() {
            insert_maps(quotient, &child_descriptor.domain, &mut maps);
        }
        Ok(Self {
            quotient,
            descriptor,
            maps,
            child,
            pending_verify: (quotient.is_active() && verify.enabled).then(|| verify.clone()),
        })
    }

    #[cfg(test)]
    fn with_child(
        quotient: Quotient,
        verify: &SymmetryVerificationConfig,
        child: Box<dyn Evaluator>,
    ) -> Result<Self, EngineError> {
        let mut evaluator = Self::unverified(quotient, verify, child)?;
        evaluator.verify_startup()?;
        Ok(evaluator)
    }

    /// The child's points, weighted by `W · J`, and the densities `J`. Native stability
    /// checks and sparse observable fills thus see the full weight of each point.
    fn child_batch(&self, batch: &Batch) -> Result<(Batch, Vec<f64>), EngineError> {
        let mut points = Vec::with_capacity(batch.len());
        let mut jacobians = Vec::with_capacity(batch.len());
        for (index, point) in batch.points().iter().enumerate() {
            let fail = |message: String| {
                EngineError::eval(format!("symmetry_quotient sample {index}: {message}"))
            };
            self.descriptor
                .domain
                .validate_point_parts(&point.discrete, &point.continuous)
                .map_err(fail)?;
            // The width of a chart determines its number of momenta.
            let map = self
                .maps
                .get(&point.continuous.len())
                .expect("a chart for every leaf of the domain");
            let (momenta, jacobian) = map.map(&point.continuous).map_err(fail)?;
            // Losing a nonzero weight here would drop the observable contribution
            // while leaving the scalar one intact.
            let weight = point.total_weight();
            let scaled = weight * jacobian;
            if !scaled.is_finite() || (scaled == 0.0 && weight != 0.0 && jacobian > 0.0) {
                return Err(fail(format!(
                    "the weight {weight} times the Jacobian {jacobian} is not representable"
                )));
            }
            let mut weight_factors = Vec::with_capacity(point.weight_factors.len() + 1);
            weight_factors.extend_from_slice(&point.weight_factors);
            weight_factors.push(WeightFactor::new(JACOBIAN, jacobian));
            points.push(Point {
                continuous: momenta,
                discrete: point.discrete.clone(),
                weight_factors,
            });
            jacobians.push(jacobian);
        }
        Ok((Batch::new(points), jacobians))
    }
}

fn insert_maps(quotient: Quotient, domain: &Domain, maps: &mut BTreeMap<usize, QuotientMap>) {
    match domain {
        Domain::Rectangular {
            continuous_dims, ..
        } => {
            let loops = continuous_dims / 3;
            maps.entry(quotient.reduced_dims(loops))
                .or_insert_with(|| QuotientMap::new(quotient, loops).expect("validated domain"));
        }
        Domain::Discrete { branches, .. } => {
            for branch in branches {
                insert_maps(quotient, &branch.domain, maps);
            }
        }
    }
}

impl Evaluator for SymmetryQuotientEvaluator {
    fn descriptor(&self) -> EvaluatorDescriptor {
        self.descriptor.clone()
    }

    fn metadata(&self) -> JsonValue {
        self.quotient.metadata(self.child.metadata())
    }

    fn diagnostics(&mut self) -> JsonValue {
        self.child.diagnostics()
    }

    fn verification_components(&self) -> Vec<String> {
        self.child.verification_components()
    }

    fn has_complex_output(&self) -> bool {
        self.child.has_complex_output()
    }

    fn verify_startup(&mut self) -> Result<(), EngineError> {
        self.child.verify_startup()?;
        if let Some(verify) = &self.pending_verify {
            verify_symmetry(&self.quotient, &self.maps, verify, self.child.as_mut())?;
            self.pending_verify = None;
        }
        Ok(())
    }

    fn evaluate(
        &mut self,
        batch: &Batch,
        request: &EvaluationRequest,
        emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        if self.pending_verify.is_some() {
            return Err(EngineError::eval(
                "symmetry_quotient has not passed its startup check",
            ));
        }
        if !self.quotient.is_active() {
            return evaluate_requested(self.child.as_mut(), batch, request, emit);
        }
        request
            .validate(&self.descriptor)
            .map_err(EngineError::invalid_input)?;
        let (points, jacobians) = self.child_batch(batch)?;
        let mut jacobians = jacobians.into_iter().enumerate();
        evaluate_requested(self.child.as_mut(), &points, request, &mut |mut sample| {
            // `evaluate_requested` rejects surplus outputs before they arrive here.
            let (index, jacobian) = jacobians.next().expect("one output per point");
            apply_jacobian(&mut sample, jacobian).map_err(|err| {
                EngineError::eval(format!("symmetry_quotient sample {index}: {err}"))
            })?;
            emit(sample)
        })
    }
}

/// Multiplies the unweighted outputs of one sample by its density. The child has already
/// included it in a sparse observable contribution.
fn apply_jacobian(sample: &mut SampleOutput, jacobian: f64) -> Result<(), EngineError> {
    // A lost product would drop the value while the observables keep their weight.
    let scale = |what: &dyn std::fmt::Display, value: f64| {
        let scaled = value * jacobian;
        if !scaled.is_finite() || (scaled == 0.0 && value != 0.0 && jacobian > 0.0) {
            return Err(EngineError::eval(format!(
                "the {what} {value:e} times the Jacobian {jacobian:e} {}",
                if scaled == 0.0 {
                    "underflows"
                } else {
                    "overflows"
                }
            )));
        }
        Ok(scaled)
    };
    for value in &mut sample.values {
        *value = scale(&"value", *value)?;
    }
    if let Some(detail) = &mut sample.evaluation {
        let child = detail.parameterization_jacobian.unwrap_or(1.0);
        detail.parameterization_jacobian = Some(scale(&"parameterization Jacobian", child)?);
    }
    #[cfg(feature = "symbolica")]
    if let Some(bundle) = &mut sample.observables {
        // Rescaling a snapshot accepts a bin that underflows to zero.
        for (name, histogram) in &bundle.histograms {
            for (position, bin) in histograms::bins(histogram) {
                let what = format_args!("weight in the {position} of histogram '{name}'");
                scale(&what, bin.sum_weights)?;
            }
        }
        crate::evaluation::reduction::rescale_bundle(bundle, jacobian)?;
    }
    Ok(())
}
