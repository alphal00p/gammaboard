//! The startup check of the assumed symmetries.
//!
//! The child is evaluated in one batch at random momenta `K` and at their images `R K`,
//! `λ K` and, if both symmetries are assumed, `λ R K`, each with weight one. Every output
//! component and every histogram bin must agree between the two, after multiplying by
//! `λ^(3L)` for a rescaled point. Whatever leaves the claim untested is an error as well,
//! unless the configuration accepts it.
//!
//! `K` is a representative that the chart itself produces, and its rotated images are
//! generic. The comparison thus also covers the slice, the only momenta at which the child is
//! evaluated later: there `k₁` lies on an axis or in a half plane, and `|K| = radial_scale` if
//! the scale is divided out. A child that vanishes or takes another branch there is rejected.
//! `R K` stays on that sphere and `λ K` on the slice, so that only `λ R K` leaves both.
//!
//! One random image shows that a component varies. A histogram is a step function of the
//! momenta: with two bins, half of all rotations leave the filled one unchanged. A child
//! with histograms is therefore compared at several images that cannot all agree by
//! chance; see `rotations` and `scales`.

#[cfg(feature = "symbolica")]
use super::histograms::Histograms;
use super::math::{Group, Quotient, QuotientMap, cross, dot};
use super::{SymmetryVerificationConfig, rotation_label};
use crate::Domain;
use crate::core::EngineError;
use crate::evaluation::{Batch, EvaluationRequest, Evaluator, Point, evaluate_requested};
use rand::{Rng, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;
use std::collections::BTreeMap;
use std::f64::consts::{PI, TAU};

/// How to proceed if the check cannot decide.
const OPT_OUT: &str = "set verify.enabled = false only if the symmetry is established otherwise";

/// Compares the child at random momenta with its value at their images.
///
/// # Errors
/// Any component or histogram bin of any probed branch that deviates by more than the
/// tolerance, and any probe that is not reliable. Also a check that would say nothing:
/// untested discrete branches, a branch on which every component or a whole histogram
/// vanishes at every probe, outputs that do not all have the same histograms, and an
/// absolute tolerance of the size of the probed values.
pub(super) fn verify_symmetry(
    quotient: &Quotient,
    maps: &BTreeMap<usize, QuotientMap>,
    config: &SymmetryVerificationConfig,
    child: &mut dyn Evaluator,
) -> Result<(), EngineError> {
    let descriptor = child.descriptor();
    // Without this feature the host cannot decode or accumulate histograms.
    let observables = cfg!(feature = "symbolica") && descriptor.observables;
    let probes = probes(quotient, maps, config, &descriptor.domain, observables)?;
    let components = child.verification_components();
    let complex = child.has_complex_output();
    let request = EvaluationRequest {
        components: components.clone(),
        observables,
        details: false,
        diagnostics: descriptor.diagnostics,
    };
    let outputs = evaluate(child, &probes, &request)?;
    #[cfg(feature = "symbolica")]
    check_layouts(&probes, &outputs)?;

    let mut peaks = Peaks::default();
    let mut branches: BTreeMap<&[i64], Coverage> = BTreeMap::new();
    let mut outputs = outputs.iter();
    for (index, probe) in probes.iter().enumerate() {
        let coverage = branches.entry(&probe.discrete).or_default();
        let base = outputs.next().expect("one output per point");
        coverage.include(base);
        for image in &probe.images {
            let output = outputs.next().expect("one output per point");
            coverage.include(output);
            Comparison {
                config,
                complex,
                probe: index,
                discrete: &probe.discrete,
                image,
            }
            .outputs(&components, base, output, &mut peaks)?;
        }
    }
    peaks.check_atol(config)?;
    check_coverage(&branches, config)
}

/// What the probes of one discrete branch say about the child. Zeros at a point and its
/// image agree without testing anything.
#[derive(Default)]
struct Coverage {
    /// Whether any component was nonzero.
    components: bool,
    /// Whether any bin of each histogram was nonzero, by name.
    #[cfg(feature = "symbolica")]
    histograms: BTreeMap<String, bool>,
    /// Whether an output neither had a histogram nor stated that there is none.
    #[cfg(feature = "symbolica")]
    unspecified: bool,
}

impl Coverage {
    fn include(&mut self, output: &Output) {
        self.components |= output.values.iter().any(|&value| value != 0.0);
        #[cfg(feature = "symbolica")]
        if let Some(histograms) = &output.histograms {
            self.unspecified |= histograms.unspecified();
            for (name, filled) in histograms.filled() {
                *self.histograms.entry(name.into()).or_default() |= filled;
            }
        }
    }

    /// Descriptions of the outputs that no probe tested.
    fn untested(&self) -> Vec<String> {
        #[cfg_attr(not(feature = "symbolica"), allow(unused_mut))]
        let mut untested = Vec::new();
        if !self.components {
            untested.push("every component is zero".to_owned());
        }
        #[cfg(feature = "symbolica")]
        {
            let empty = (self.histograms.iter()).filter(|(_, filled)| !**filled);
            untested.extend(empty.map(|(name, _)| format!("histogram '{name}' is empty")));
            if self.unspecified {
                untested.push("the observables have neither a histogram nor a definition".into());
            }
        }
        untested
    }
}

/// Rejects outputs that do not all have the histograms of the first one. Neither could the
/// host add them, nor would a histogram that one branch or probe lacks be missed there.
#[cfg(feature = "symbolica")]
fn check_layouts(probes: &[Probe], outputs: &[Output]) -> Result<(), EngineError> {
    let Some(first) = outputs
        .first()
        .and_then(|output| output.histograms.as_ref())
    else {
        return Ok(());
    };
    let points = (probes.iter().enumerate())
        .flat_map(|(index, probe)| (0..=probe.images.len()).map(move |i| (index, probe, i)));
    for ((index, probe, image), output) in points.zip(outputs) {
        let Some(histograms) = &output.histograms else {
            continue;
        };
        if first.same_layout(histograms) {
            continue;
        }
        let [start, path] = [&probes[0].discrete, &probe.discrete];
        let at = match image {
            0 => "",
            _ => "an image of ",
        };
        let cause = if first.unspecified() || histograms.unspecified() {
            "one of them has neither a histogram nor a definition"
        } else {
            "their definition or binning differs, or the covariance that they record,"
        };
        return Err(EngineError::build(format!(
            "symmetry_quotient could not verify the child's histograms: {cause} between probe \
             0, discrete path {start:?}, and {at}probe {index}, discrete path {path:?}. Every \
             output must describe the same histograms, also those that it leaves empty"
        )));
    }
    Ok(())
}

/// Rejects branches whose symmetry no probe tested, unless the configuration accepts them.
fn check_coverage(
    branches: &BTreeMap<&[i64], Coverage>,
    config: &SymmetryVerificationConfig,
) -> Result<(), EngineError> {
    /// Enough to recognize a pattern among thousands of branches.
    const LISTED: usize = 8;
    let untested: Vec<String> = (branches.iter())
        .flat_map(|(path, coverage)| {
            (coverage.untested().into_iter())
                .map(move |what| format!("{what} at every probe on discrete path {path:?}"))
        })
        .collect();
    if untested.is_empty() {
        return Ok(());
    }
    let mut summary = untested[..untested.len().min(LISTED)].join("; ");
    if untested.len() > LISTED {
        summary += &format!("; and {} more", untested.len() - LISTED);
    }
    if config.allow_zero_probes {
        tracing::warn!("symmetry_quotient could not verify the child's symmetry: {summary}");
        return Ok(());
    }
    Err(EngineError::build(format!(
        "symmetry_quotient could not verify the child's symmetry: {summary}. Adjust \
         radial_scale or verify.seed, or raise verify.samples, to probe momenta where they do \
         not vanish, or set verify.allow_zero_probes = true if they vanish identically; {OPT_OUT}"
    )))
}

/// What the child returned for one point of weight one.
struct Output {
    values: Vec<f64>,
    #[cfg(feature = "symbolica")]
    histograms: Option<Histograms>,
}

fn evaluate(
    child: &mut dyn Evaluator,
    probes: &[Probe],
    request: &EvaluationRequest,
) -> Result<Vec<Output>, EngineError> {
    let batch: Batch = probes
        .iter()
        .flat_map(|probe| {
            [&probe.momenta]
                .into_iter()
                .chain(probe.images.iter().map(|image| &image.momenta))
                .map(|momenta| Point::new(momenta.clone(), probe.discrete.clone(), 1.0))
        })
        .collect();
    let mut outputs = Vec::with_capacity(batch.len());
    evaluate_requested(child, &batch, request, &mut |sample| {
        let point = &batch.points()[outputs.len()];
        let fail = |message: &str| {
            EngineError::eval(format!(
                "{message} at discrete path {:?}, momenta {:?}",
                point.discrete, point.continuous
            ))
        };
        // Some evaluators return a finite placeholder for an invalid value.
        if let Some(d) = &sample.diagnostics
            && (d.count_nan > 0 || d.count_nan_or_unstable > 0)
        {
            return Err(fail("the child reports a nonfinite or unstable value"));
        }
        outputs.push(Output {
            #[cfg(feature = "symbolica")]
            histograms: Histograms::of(&sample).map_err(|message| fail(&message))?,
            values: sample.values,
        });
        Ok(())
    })
    .map_err(|err| {
        EngineError::build(format!(
            "symmetry_quotient could not evaluate the child to verify its symmetry: {err}; \
             change verify.seed or radial_scale to probe other momenta; {OPT_OUT}"
        ))
    })?;
    Ok(outputs)
}

/// The largest probed size of every component and histogram, including rescaled images.
#[derive(Default)]
struct Peaks {
    components: BTreeMap<String, f64>,
    histograms: BTreeMap<String, f64>,
}

impl Peaks {
    /// Rejects an absolute tolerance that hides deviations of a relevant size.
    fn check_atol(&self, config: &SymmetryVerificationConfig) -> Result<(), EngineError> {
        for (kind, peaks) in [
            ("component", &self.components),
            ("histogram", &self.histograms),
        ] {
            for (name, &peak) in peaks {
                if config.atol > 0.0 && peak > 0.0 && config.atol >= 1e-3 * peak {
                    return Err(EngineError::build(format!(
                        "symmetry_quotient could not verify the child's symmetry: verify.atol = \
                         {:e} hides deviations of {kind} '{name}', whose largest probed value is \
                         {peak:e}. Use the default verify.atol = 0, or a value below a \
                         thousandth of that; {OPT_OUT}",
                        config.atol
                    )));
                }
            }
        }
        Ok(())
    }
}

fn raise(peaks: &mut BTreeMap<String, f64>, name: &str, sizes: impl IntoIterator<Item = f64>) {
    let peak = peaks.entry(name.into()).or_default();
    *peak = sizes.into_iter().fold(*peak, |peak, x| peak.max(x.abs()));
}

/// The output at one probe against the output at one of its images.
struct Comparison<'a> {
    config: &'a SymmetryVerificationConfig,
    /// Whether `real` and `imag` are the parts of one number.
    complex: bool,
    probe: usize,
    discrete: &'a [i64],
    image: &'a Image,
}

impl Comparison<'_> {
    fn outputs(
        &self,
        components: &[String],
        base: &Output,
        image: &Output,
        peaks: &mut Peaks,
    ) -> Result<(), EngineError> {
        self.components(components, &base.values, &image.values, peaks)?;
        #[cfg(feature = "symbolica")]
        if let (Some(base), Some(image)) = (&base.histograms, &image.histograms) {
            self.histograms(base, image, peaks)?;
        }
        Ok(())
    }

    fn components(
        &self,
        names: &[String],
        base: &[f64],
        image: &[f64],
        peaks: &mut Peaks,
    ) -> Result<(), EngineError> {
        let scaled: Vec<f64> = image.iter().map(|x| x * self.image.factor).collect();
        // Rounding of one part of a complex number is relative to its modulus. Independent
        // components of these names have their own scales, which the other must not hide.
        let at = |name: &str| names.iter().position(|component| component == name);
        let parts = at("real").zip(at("imag")).filter(|_| self.complex);
        let complex = parts.map(|(re, im)| {
            let modulus = |row: &[f64]| row[re].hypot(row[im]);
            ([re, im], modulus(base).max(modulus(&scaled)))
        });
        for (i, name) in names.iter().enumerate() {
            let scale = match complex {
                Some((parts, modulus)) if parts.contains(&i) => modulus,
                _ => base[i].abs().max(scaled[i].abs()),
            };
            self.check(
                &|| format!("component '{name}' of the child"),
                self.image.symmetry.component_hint(),
                [base[i], image[i]],
                scale,
            )?;
            raise(&mut peaks.components, name, [base[i], scaled[i]]);
        }
        Ok(())
    }

    #[cfg(feature = "symbolica")]
    fn histograms(
        &self,
        base: &Histograms,
        image: &Histograms,
        peaks: &mut Peaks,
    ) -> Result<(), EngineError> {
        for (index, (name, [base, image])) in base.pairs(image).enumerate() {
            for (bin, weights) in Histograms::bins(base, image) {
                let [weight, scaled] = [weights[0], weights[1] * self.image.factor];
                self.check(
                    &|| format!("observable {index}, histogram '{name}', {bin} of the child"),
                    self.image.symmetry.histogram_hint(),
                    weights,
                    weight.abs().max(scaled.abs()),
                )?;
                raise(&mut peaks.histograms, name, [weight, scaled]);
            }
        }
        Ok(())
    }

    /// Compares a value with its `image` times the factor, relative to their `scale`.
    fn check(
        &self,
        what: &dyn Fn() -> String,
        hint: &str,
        [value, image]: [f64; 2],
        scale: f64,
    ) -> Result<(), EngineError> {
        let Self {
            config,
            probe,
            discrete,
            image: Image {
                factor, symmetry, ..
            },
            ..
        } = self;
        let scaled = image * factor;
        let difference = (value - scaled).abs();
        let at = || {
            format!(
                "{} at probe {probe}, discrete path {discrete:?}: f(K) = {value:e}, image = \
                 {scaled:e}",
                symmetry.claim()
            )
        };
        let tolerance = config.atol + config.rtol * scale;
        // An image that is lost to underflow would equal a vanishing value, also if the
        // other part of a complex number sets the scale. An infinite tolerance would accept
        // any difference.
        let problem = if image != 0.0 && scaled == 0.0 {
            Some("underflows to zero and is not representable")
        } else if [value, scaled, difference, scale]
            .iter()
            .any(|x| !x.is_finite())
        {
            Some("or its difference from f(K), is not representable")
        } else if !tolerance.is_finite() {
            Some("has a tolerance verify.atol + verify.rtol · scale that is not representable")
        } else {
            None
        };
        if let Some(problem) = problem {
            return Err(EngineError::build(format!(
                "symmetry_quotient could not verify {}, {}. The value {image:e} at the image \
                 times the factor {factor:e}, {problem}. Change radial_scale or verify.seed to \
                 probe other momenta; {OPT_OUT}",
                what(),
                at()
            )));
        }
        if difference <= tolerance {
            return Ok(());
        }
        Err(EngineError::build(format!(
            "symmetry_quotient: {} violates {}, absolute difference {difference:e}, relative \
             difference {:e} (verify.atol {:e}, verify.rtol {:e}). {hint}",
            what(),
            at(),
            difference / scale,
            config.atol,
            config.rtol
        )))
    }
}

/// An assumed symmetry with the element that one image tests.
enum Symmetry {
    Rotation {
        label: &'static str,
    },
    Scale {
        lambda: f64,
        dims: usize,
    },
    /// A rotation followed by a change of scale.
    Both {
        label: &'static str,
        lambda: f64,
        dims: usize,
    },
}

impl Symmetry {
    fn claim(&self) -> String {
        match self {
            Self::Rotation { label } => format!("symmetry = \"{label}\", f(R K) = f(K)"),
            Self::Scale { lambda, dims } => {
                format!("projective_scale, λ^{dims} f(λ K) = f(K) for λ = {lambda}")
            }
            Self::Both {
                label,
                lambda,
                dims,
            } => format!(
                "symmetry = \"{label}\" with projective_scale, λ^{dims} f(λ R K) = f(K) for λ = \
                 {lambda}"
            ),
        }
    }

    fn component_hint(&self) -> &'static str {
        match self {
            Self::Rotation { .. } => {
                "Every component must be unchanged when all momenta rotate together: check the \
                 axis, external momenta, polarizations and cuts, or use a smaller symmetry. Set \
                 verify.enabled = false only if the symmetry is established otherwise"
            }
            Self::Scale { .. } => {
                "Every component must be homogeneous in the momenta: check that a radial \
                 regulator h(R) is omitted or divided out and that no mass or external scale \
                 remains. Otherwise use projective_scale = false"
            }
            Self::Both { .. } => {
                "Every component must be homogeneous in the momenta in every orientation, not \
                 only where the wrapper evaluates it: check for a dependence on both the \
                 overall scale and a fixed direction, or divide out only one of them"
            }
        }
    }

    #[cfg(feature = "symbolica")]
    fn histogram_hint(&self) -> &'static str {
        match self {
            Self::Rotation { .. } => {
                "Every histogram must be unchanged when all momenta rotate together: remove \
                 observables and selectors that refer to a fixed direction, or use a smaller \
                 symmetry"
            }
            Self::Scale { .. } => {
                "Every histogram must be homogeneous in the momenta: remove observables and \
                 selectors that depend on their overall scale, or use projective_scale = false"
            }
            Self::Both { .. } => {
                "Every histogram must be homogeneous in the momenta in every orientation: remove \
                 observables and selectors that depend on both their overall scale and a fixed \
                 direction, or divide out only one of them"
            }
        }
    }
}

/// The momenta of a probe under one element of an assumed symmetry.
struct Image {
    symmetry: Symmetry,
    momenta: Vec<f64>,
    /// Multiplies the value at the image to give the value at the probe.
    factor: f64,
}

/// One random point and its images under the assumed symmetries.
struct Probe {
    discrete: Vec<i64>,
    momenta: Vec<f64>,
    images: Vec<Image>,
}

/// `verify.samples` probes, and at least one on every discrete branch unless the
/// configuration accepts less. They have more images if `histograms` are compared.
fn probes(
    quotient: &Quotient,
    maps: &BTreeMap<usize, QuotientMap>,
    config: &SymmetryVerificationConfig,
    domain: &Domain,
    histograms: bool,
) -> Result<Vec<Probe>, EngineError> {
    let partial = config.allow_partial_branches;
    let branches = leaf_count(domain);
    if !partial && branches > config.max_branches as u64 {
        return Err(EngineError::build(format!(
            "symmetry_quotient could not verify the symmetry on every discrete branch: the \
             child's domain has {branches}, more than verify.max_branches = {}. Raise \
             verify.max_branches to probe all of them, or set verify.allow_partial_branches = \
             true to probe {} only; {OPT_OUT}",
            config.max_branches, config.samples
        )));
    }
    let (leaves, count) = if partial {
        // Spread the few probes over the domain instead of its first branches.
        let leaves = representative_leaves(domain, config.samples.min(config.max_branches));
        (leaves, config.samples)
    } else {
        let leaves = representative_leaves(domain, config.max_branches);
        let count = config.samples.max(leaves.len());
        (leaves, count)
    };
    let mut rng = Xoshiro256PlusPlus::seed_from_u64(config.seed);
    (leaves.iter().cycle().take(count))
        .map(|(discrete, dims)| {
            let map = &maps[&quotient.reduced_dims(dims / 3)];
            let (momenta, images) =
                probe(quotient, map, *dims, histograms, &mut rng).map_err(|message| {
                    EngineError::build(format!(
                        "symmetry_quotient could not probe the child at discrete path \
                         {discrete:?}: {message}"
                    ))
                })?;
            Ok(Probe {
                discrete: discrete.clone(),
                momenta,
                images,
            })
        })
        .collect()
}

/// The representative of a random orbit, as the chart produces it, and its images.
fn probe(
    quotient: &Quotient,
    map: &QuotientMap,
    dims: usize,
    histograms: bool,
    rng: &mut Xoshiro256PlusPlus,
) -> Result<(Vec<f64>, Vec<Image>), String> {
    let momenta = loop {
        let (momenta, _) = map.map(&coordinates(quotient, dims / 3, rng))?;
        if moves_off_slice(quotient.group, &momenta) {
            break momenta;
        }
    };
    let label = rotation_label(quotient.group);
    let mut images: Vec<Image> = (rotations(quotient.group, histograms, rng).into_iter())
        .map(|(axis, angle)| Image {
            symmetry: Symmetry::Rotation { label },
            momenta: rotate(&momenta, axis, angle),
            factor: 1.0,
        })
        .collect();
    if quotient.projective {
        for lambda in scales(dims, histograms, rng) {
            images.push(rescaled(
                &momenta,
                lambda,
                Symmetry::Scale { lambda, dims },
            )?);
        }
        // Independent elements, so that no image repeats a momentum of the others. There is
        // none for the trivial group.
        let turns = rotations(quotient.group, histograms, rng);
        let scales = scales(dims, histograms, rng);
        for ((axis, angle), &lambda) in turns.into_iter().zip(scales.iter().cycle()) {
            images.push(rescaled(
                &rotate(&momenta, axis, angle),
                lambda,
                Symmetry::Both {
                    label,
                    lambda,
                    dims,
                },
            )?);
        }
    }
    Ok((momenta, images))
}

/// The image `lambda · momenta` with its factor `λ^(3L)`.
fn rescaled(momenta: &[f64], lambda: f64, symmetry: Symmetry) -> Result<Image, String> {
    let dims = momenta.len();
    let factor = lambda.powi(dims as i32);
    if !factor.is_normal() {
        return Err(format!(
            "the factor λ^{dims} for λ = {lambda} is not representable; change verify.seed"
        ));
    }
    Ok(Image {
        symmetry,
        momenta: momenta.iter().map(|x| x * lambda).collect(),
        factor,
    })
}

/// Random coordinates in the bulk of the samples, away from the boundary of the cube.
///
/// A regulated integrand can vanish to all digits far inside the sampled radii, as at
/// `radial_scale` itself. No angle is degenerate, where rotations would test nothing.
fn coordinates(quotient: &Quotient, loops: usize, rng: &mut impl Rng) -> Vec<f64> {
    (0..quotient.reduced_dims(loops))
        .map(|i| {
            if i == 0 && !quotient.projective {
                rng.random_range(0.2..0.8)
            } else {
                rng.random_range(0.15..0.85)
            }
        })
        .collect()
}

/// Whether rotations about an axis move the representative off its slice, for which `k₁`
/// needs a part transverse to the axis, and change the momenta noticeably.
fn moves_off_slice(group: Group, momenta: &[f64]) -> bool {
    let Group::Axial([_, _, axis]) = group else {
        return true;
    };
    let transverse = |k: &[f64; 3]| {
        let across = cross(axis, *k);
        dot(across, across)
    };
    let square = momenta.iter().map(|x| x * x).sum::<f64>();
    let momenta = momenta.as_chunks::<3>().0;
    cross(axis, momenta[0]) != [0.0; 3]
        && momenta.iter().map(transverse).sum::<f64>() > 0.01 * square
}

/// Axes and angles of random elements of `group`, all well away from the identity. The
/// first one is generic.
///
/// For `histograms` any vector and its images under the half turns, or for an axial group
/// the transverse parts of the images alone, add up to zero. They cannot all lie on one side
/// of a plane through the origin, so one probe detects bins that distinguish the sides. Half
/// turns alone are not enough: their matrices are symmetric, which hides a dependence on
/// the antisymmetric part of a rotation.
fn rotations(group: Group, histograms: bool, rng: &mut impl Rng) -> Vec<([f64; 3], f64)> {
    match group {
        Group::Trivial => vec![],
        Group::Axial([_, _, axis]) if histograms => {
            let start = rng.random_range(0.4..TAU / 3.0 - 0.4);
            [0.0, 1.0, 2.0]
                .map(|i| (axis, start + i * TAU / 3.0))
                .into()
        }
        Group::Axial([_, _, axis]) => vec![(axis, rng.random_range(0.4..TAU - 0.4))],
        Group::Rotations if histograms => {
            let generic = random_rotation(rng);
            // Half turns about the axes of an independent random frame.
            let (axis, angle) = random_rotation(rng);
            let frame = rotate(&[1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0], axis, angle);
            let half_turns = frame.as_chunks::<3>().0.iter().map(|&axis| (axis, PI));
            [generic].into_iter().chain(half_turns).collect()
        }
        Group::Rotations => vec![random_rotation(rng)],
    }
}

/// Random scale factors, all well away from one.
///
/// For `histograms` two of them are as far as possible, up to three decades, so that bins
/// in absolute units are crossed also if they are not near `radial_scale`. The limit keeps
/// `λ^dims` within some 36 decades.
fn scales(dims: usize, histograms: bool, rng: &mut impl Rng) -> Vec<f64> {
    let mut scales = vec![if rng.random::<bool>() {
        rng.random_range(0.55..0.8)
    } else {
        rng.random_range(1.3..2.2)
    }];
    if histograms {
        let decades = (36.0 / dims as f64).clamp(0.35, 3.0);
        for sign in [1.0, -1.0] {
            scales.push(10.0_f64.powf(sign * decades * rng.random_range(0.8..1.0)));
        }
    }
    scales
}

/// Box–Muller.
fn gaussian(rng: &mut impl Rng) -> f64 {
    let radius = (-2.0 * (1.0 - rng.random::<f64>()).ln()).sqrt();
    radius * (TAU * rng.random::<f64>()).cos()
}

/// Axis and angle of a Haar-random rotation, conditioned on an angle between 0.9 and 2.74,
/// well away from the identity and from half turns.
pub(super) fn random_rotation(rng: &mut impl Rng) -> ([f64; 3], f64) {
    loop {
        let [w, x, y, z] = [(); 4].map(|()| gaussian(rng));
        let vector = dot([x, y, z], [x, y, z]).sqrt();
        // The normalized quaternion is uniform on the three-sphere. Its real part is the
        // cosine of half the angle.
        if (0.2..=0.9).contains(&(w.abs() / w.hypot(vector))) {
            let angle = 2.0 * vector.atan2(w.abs());
            return ([x, y, z].map(|component| component / vector), angle);
        }
    }
}

/// Rodrigues' rotation of every three-momentum about the unit vector `axis`.
pub(super) fn rotate(momenta: &[f64], axis: [f64; 3], angle: f64) -> Vec<f64> {
    let (sin, cos) = angle.sin_cos();
    (momenta.as_chunks::<3>().0.iter())
        .flat_map(|&k| {
            let (across, along) = (cross(axis, k), dot(axis, k) * (1.0 - cos));
            [0, 1, 2].map(|i| k[i] * cos + across[i] * sin + axis[i] * along)
        })
        .collect()
}

/// Up to `count` distinct leaves, evenly spaced in lexicographic order, with their
/// continuous widths. Nothing is enumerated, so large discrete domains are cheap.
pub(super) fn representative_leaves(domain: &Domain, count: usize) -> Vec<(Vec<i64>, usize)> {
    let total = leaf_count(domain);
    let picked = total.min(count as u64);
    (0..picked)
        .map(|i| {
            let mut path = Vec::new();
            let rank = (u128::from(i) * u128::from(total) / u128::from(picked)) as u64;
            let dims = leaf_at(domain, rank, &mut path);
            (path, dims)
        })
        .collect()
}

/// Saturates, in which case only the leading leaves are ever picked.
pub(super) fn leaf_count(domain: &Domain) -> u64 {
    match domain {
        Domain::Rectangular {
            discrete_cardinalities,
            ..
        } => (discrete_cardinalities.iter()).fold(1, |n: u64, &c| n.saturating_mul(c as u64)),
        Domain::Discrete { branches, .. } => branches.iter().fold(0, |n: u64, branch| {
            n.saturating_add(leaf_count(&branch.domain))
        }),
    }
}

/// Appends the discrete path of the leaf with lexicographic index `rank`, and returns
/// its continuous width.
fn leaf_at(domain: &Domain, mut rank: u64, path: &mut Vec<i64>) -> usize {
    match domain {
        Domain::Rectangular {
            discrete_cardinalities,
            continuous_dims,
            ..
        } => {
            let start = path.len();
            for &cardinality in discrete_cardinalities.iter().rev() {
                path.push((rank % cardinality as u64) as i64);
                rank /= cardinality as u64;
            }
            path[start..].reverse();
            *continuous_dims
        }
        Domain::Discrete { branches, .. } => {
            for branch in branches {
                let leaves = leaf_count(&branch.domain);
                if rank < leaves {
                    path.push(branch.index as i64);
                    return leaf_at(&branch.domain, rank, path);
                }
                rank -= leaves;
            }
            unreachable!("the rank is below the number of leaves")
        }
    }
}
