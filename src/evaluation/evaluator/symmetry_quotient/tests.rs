use super::math::{
    Quadrant, complementary, cross, dot, log_unit_sphere_area, solve, unit_sphere_area,
};
use super::verify::{leaf_count, random_rotation, representative_leaves, rotate};
use super::*;
use crate::core::{AccumulatorConfig, SamplingConfig, TrainingProjection};
use crate::evaluation::evaluator::validation_cache::ValidationResources;
use crate::evaluation::{
    AccumulatorState, EvalBatchOptions, EvaluatorBatch, ObservableTrainingProjection,
    SampleEvaluation,
};
use rand::{Rng, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;
use std::f64::consts::{FRAC_1_SQRT_2, FRAC_PI_2, PI, TAU};
use std::sync::{Arc, Mutex};

// Fixtures.

fn params(settings: &str) -> SymmetryQuotientParams {
    let card = format!("{settings}\nchild = {{ kind = 'unit', continuous_dims = 3 }}");
    toml::from_str(&card).unwrap_or_else(|err| panic!("{card}: {err}"))
}

fn quotient(settings: &str) -> Quotient {
    params(settings).quotient()
}

fn wrap(
    settings: &str,
    child: impl Evaluator + 'static,
) -> Result<SymmetryQuotientEvaluator, EngineError> {
    let params = params(settings);
    SymmetryQuotientEvaluator::with_child(params.quotient(), &params.verify, Box::new(child))
}

fn error(result: Result<SymmetryQuotientEvaluator, EngineError>) -> String {
    match result {
        Ok(_) => panic!("expected the startup check to fail"),
        Err(err) => err.to_string(),
    }
}

type Integrand = dyn Fn(&[i64], &[[f64; 3]]) -> Vec<f64> + Send;

/// Evaluates a closure of the discrete path and the momenta, and records its batches.
struct Analytic {
    domain: Domain,
    components: Vec<&'static str>,
    integrand: Box<Integrand>,
    batches: Arc<Mutex<Vec<Batch>>>,
    /// A projection of a complex number declares `real` and `imag` as its parts.
    projection: Option<ObservableTrainingProjection>,
}

fn analytic(
    domain: Domain,
    components: &[&'static str],
    integrand: impl Fn(&[i64], &[[f64; 3]]) -> Vec<f64> + Send + 'static,
) -> Analytic {
    Analytic {
        domain,
        components: components.to_vec(),
        integrand: Box::new(integrand),
        batches: Arc::default(),
        projection: None,
    }
}

impl Analytic {
    fn complex(self) -> Self {
        Self {
            projection: Some(ObservableTrainingProjection::Abs),
            ..self
        }
    }
}

impl Evaluator for Analytic {
    fn descriptor(&self) -> EvaluatorDescriptor {
        EvaluatorDescriptor {
            scalar_projection: self.projection.clone(),
            ..EvaluatorDescriptor::values(self.domain.clone(), self.components.iter().copied())
        }
    }

    fn evaluate(
        &mut self,
        batch: &Batch,
        request: &EvaluationRequest,
        emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        batch
            .validate_domain(&self.domain)
            .map_err(EngineError::eval)?;
        self.batches.lock().unwrap().push(batch.clone());
        for point in batch.points() {
            let row = (self.integrand)(&point.discrete, point.continuous.as_chunks().0);
            emit(SampleOutput::values(
                (request.components.iter())
                    .map(|name| row[self.components.iter().position(|c| c == name).unwrap()])
                    .collect(),
            ))?;
        }
        Ok(())
    }
}

fn sampling(config: JsonValue) -> SamplingConfig {
    serde_json::from_value(config).unwrap()
}

fn draw(config: &SamplingConfig, domain: &Domain, samples: usize) -> Batch {
    let mut sampler = config.create(domain.clone(), None, json!({})).unwrap();
    let latent = sampler.generate(samples).unwrap().into_batch().unwrap();
    let mut materializer = config.build_materializer(domain, None).unwrap();
    materializer.materialize_batch(&latent).unwrap()
}

/// Mean and standard error of every component, from the host's own reduction.
fn reduce(evaluator: &mut dyn Evaluator, batch: &Batch) -> Vec<(f64, f64)> {
    let components = evaluator.descriptor().components;
    let config = AccumulatorConfig::vector(
        components.clone(),
        TrainingProjection::component(components[0].clone()),
    );
    let result = evaluator
        .eval_batch(batch, &config, EvalBatchOptions::default())
        .unwrap();
    let AccumulatorState::Vector(state) = result.accumulator else {
        panic!("vector accumulator")
    };
    (components.iter())
        .map(|name| {
            let scalar = &state.component(name).unwrap().state;
            (scalar.mean(), scalar.stderr().unwrap_or(0.0))
        })
        .collect()
}

fn naive(evaluator: &mut dyn Evaluator, samples: usize, seed: u64) -> Vec<(f64, f64)> {
    let config = sampling(json!({"kind": "naive_monte_carlo", "seed": seed}));
    let batch = draw(&config, &evaluator.domain(), samples);
    reduce(evaluator, &batch)
}

/// Unbiased within five standard errors, each below `precision` of the result.
fn assert_unbiased(label: &str, estimates: &[(f64, f64)], exact: &[f64], precision: f64) {
    assert_eq!(estimates.len(), exact.len());
    for (i, (&(mean, stderr), exact)) in estimates.iter().zip(exact).enumerate() {
        assert!(
            (mean - exact).abs() <= 5.0 * stderr + 1e-12 * exact.abs(),
            "{label}, component {i}: {mean} ± {stderr}, expected {exact}"
        );
        assert!(
            stderr <= precision * exact.abs(),
            "{label}, component {i}: relative error {}",
            stderr / exact
        );
    }
}

/// Gauss–Legendre nodes and weights on `[0, 1]`.
fn gauss_legendre(n: usize) -> Vec<(f64, f64)> {
    (0..n)
        .map(|i| {
            let mut x = (PI * (i as f64 + 0.75) / (n as f64 + 0.5)).cos();
            let mut slope = 0.0;
            for _ in 0..100 {
                let (mut previous, mut value) = (0.0, 1.0);
                for k in 0..n {
                    let k = k as f64;
                    let next = ((2.0 * k + 1.0) * x * value - k * previous) / (k + 1.0);
                    (previous, value) = (value, next);
                }
                slope = n as f64 * (x * value - previous) / (x * x - 1.0);
                let step = value / slope;
                x -= step;
                if step.abs() < 1e-16 {
                    break;
                }
            }
            (0.5 * (1.0 + x), 1.0 / ((1.0 - x * x) * slope * slope))
        })
        .collect()
}

fn norm(v: &[f64]) -> f64 {
    v.iter().map(|x| x * x).sum::<f64>().sqrt()
}

/// Interior points of the unit cube.
fn interior(dims: usize, count: usize) -> Vec<Vec<f64>> {
    let mut rng = Xoshiro256PlusPlus::seed_from_u64(0x51);
    (0..count)
        .map(|_| (0..dims).map(|_| rng.random_range(0.2..0.8)).collect())
        .collect()
}

const ACTIVE: [&str; 9] = [
    "projective_scale = true",
    "symmetry = 'so2'",
    "symmetry = 'so2'\naxis = 'x'",
    "symmetry = 'so2'\naxis = 'y'",
    "symmetry = 'so2'\naxis = [1, 2, 3]",
    "symmetry = 'so2'\naxis = [1, 2, 3]\nprojective_scale = true",
    "symmetry = 'so2'\nprojective_scale = true",
    "symmetry = 'so3'",
    "symmetry = 'so3'\nprojective_scale = true",
];
const SPHERE_MAPS: [&str; 2] = ["exact_measure", "smooth_angles"];

// Angular distributions.

/// The mass of `cos^κ φ sin^m φ` on `[0, angle]` or, with `from_top`, on the same
/// interval below `π/2`. Composite quadrature in `φ`, independent of the inversion.
fn angular_mass(cosine: i32, sine: i32, angle: f64, from_top: bool) -> f64 {
    let nodes = gauss_legendre(20);
    let panels = 8;
    let width = angle / panels as f64;
    (0..panels)
        .flat_map(|panel| nodes.iter().map(move |&(x, w)| (panel as f64 + x, w)))
        .map(|(x, w)| {
            let (sin, cos) = (x * width).sin_cos();
            let (sin, cos) = if from_top { (cos, sin) } else { (sin, cos) };
            w * width * cos.powi(cosine) * sin.powi(sine)
        })
        .sum()
}

/// Largest errors of an inverted quadrant: of the mass, absolute and relative to the
/// nearer end, with the fractions `below` and `above` of the total.
fn quadrant_errors(quadrant: &Quadrant, powers: (i32, i32), below: f64, above: f64) -> (f64, f64) {
    let (sin, cos) = quadrant.invert(below, above);
    assert!((sin.hypot(cos) - 1.0).abs() < 4e-16, "{sin} {cos}");
    let low = angular_mass(powers.0, powers.1, sin.atan2(cos), false) / quadrant.mass() - below;
    let high = angular_mass(powers.0, powers.1, cos.atan2(sin), true) / quadrant.mass() - above;
    let (error, tail) = if below < above {
        (low.abs(), below)
    } else {
        (high.abs(), above)
    };
    (error, error / tail)
}

fn cdf_arguments() -> Vec<f64> {
    let mut arguments = vec![1e-15, 1e-12, 1e-9, 1e-6, 1e-4, 1e-3, 0.01];
    arguments.extend((1..50).map(|i| i as f64 / 50.0));
    let upper: Vec<f64> = arguments[..7].iter().map(|u| 1.0 - u).collect();
    arguments.extend(upper);
    arguments
}

#[test]
fn inverse_distributions_of_every_angle_roundtrip_to_rounding() {
    let (mut absolute, mut relative) = (0.0_f64, 0.0_f64);
    for m in 1..=30 {
        let quadrant = Quadrant::new(0, m);
        for u in cdf_arguments() {
            // The half turn folds onto the quadrant, or uses a closed form.
            let (sin, cos) = quadrant.invert_half_turn(u);
            assert!((sin.hypot(cos) - 1.0).abs() < 1e-15, "m = {m}, u = {u}");
            let below = angular_mass(0, m as i32, sin.atan2(cos.abs()), false) / quadrant.mass();
            let tail = u.min(1.0 - u);
            assert_eq!(cos < 0.0, u > 0.5, "m = {m}, u = {u}");
            let error = (below / 2.0 - tail).abs();
            absolute = absolute.max(error);
            relative = relative.max(error / tail / (m + 1) as f64);
        }
        for (u, expected) in [(0.0, (0.0, 1.0)), (0.5, (1.0, 0.0)), (1.0, (0.0, -1.0))] {
            assert_eq!(quadrant.invert_half_turn(u), expected, "m = {m}, u = {u}");
        }
    }
    for b in 2..=30 {
        let quadrant = Quadrant::new(2, b);
        for u in cdf_arguments() {
            let (a, r) = quadrant_errors(&quadrant, (2, b as i32), u, 1.0 - u);
            absolute = absolute.max(a);
            relative = relative.max(r / (b + 1) as f64);
        }
        assert_eq!(quadrant.invert(0.0, 1.0), (0.0, 1.0));
        assert_eq!(quadrant.invert(1.0, 0.0), (1.0, 0.0));
    }
    // The mass near zero scales with sin^(m + 1) φ, which amplifies the rounding of sin φ.
    println!("inverse distributions: absolute {absolute:e}, relative per power {relative:e}");
    assert!(absolute < 2e-15, "{absolute:e}");
    assert!(relative < 2e-15, "{relative:e}");
}

/// `sin φ` and `cos φ` themselves against closed forms, not only the mass they enclose.
#[test]
fn inverse_distributions_match_closed_form_angles() {
    // For m = 3 the mass is (2 − 3c + c³)/4 and for κ = 2, m = 3 it is
    // (2 − 5c³ + 3c⁵)/2 relative to the total; for m = 2 it is (φ − sin φ cos φ)/π.
    // Near either end a rounding error of u moves the angle by its inverse density.
    for i in 1..200 {
        let phi = PI * i as f64 / 200.0;
        let (sin, cos) = phi.sin_cos();
        let u = (1.0 - cos).powi(2) * (2.0 + cos) / 4.0;
        let (s, c) = Quadrant::new(0, 3).invert_half_turn(u);
        let rounding = (4e-16 / sin.powi(3)).max(4e-15);
        assert!((s - sin).abs().max((c - cos).abs()) < rounding, "φ = {phi}");
        let u = (phi - sin * cos) / PI;
        let (s, c) = Quadrant::new(0, 2).invert_half_turn(u);
        let rounding = (4e-16 / sin.powi(2)).max(4e-15);
        assert!((s - sin).abs().max((c - cos).abs()) < rounding, "φ = {phi}");
    }
    for i in 1..100 {
        let phi = FRAC_PI_2 * i as f64 / 100.0;
        let (sin, cos) = phi.sin_cos();
        let above = cos.powi(3) * (5.0 - 3.0 * cos * cos) / 2.0;
        let (s, c) = Quadrant::new(2, 3).invert(1.0 - above, above);
        let rounding = 4e-16 / (cos * cos * sin.powi(3)).max(sin.powi(3) * cos);
        assert!(
            (s - sin).abs().max((c - cos).abs()) < rounding.max(1e-14),
            "φ = {phi}"
        );
    }
}

#[test]
fn both_expansions_agree_where_the_inversion_switches_between_them() {
    for (kappa, powers) in [(0, 1..=30), (2, 2..=30)] {
        for m in powers {
            let quadrant = Quadrant::new(kappa, m);
            let mass = quadrant.mass();
            let sum =
                quadrant.mass_below_sine(FRAC_1_SQRT_2) + quadrant.mass_above_cosine(FRAC_1_SQRT_2);
            assert!(
                (sum / mass - 1.0).abs() < 1e-14,
                "κ = {kappa}, m = {m}: {sum} vs {mass}"
            );
            // Step across the switch by one unit in the last place of the coordinate.
            let split = if m <= 11 {
                FRAC_1_SQRT_2
            } else {
                (-5.0 / (m - 1) as f64).exp2()
            };
            let below = quadrant.mass_below_sine(split) / mass;
            let points: Vec<_> = [
                below.next_down(),
                below,
                below.next_up(),
                below.next_up().next_up(),
            ]
            .iter()
            .map(|&u| quadrant.invert(u, 1.0 - u))
            .collect();
            for (sin, cos) in points {
                let jump = (sin - split)
                    .abs()
                    .max((cos - (1.0 - split * split).sqrt()).abs());
                assert!(jump < 1e-14, "κ = {kappa}, m = {m}: {jump:e}");
            }
        }
    }
}

#[test]
fn sphere_areas_match_their_closed_forms() {
    for (dims, expected) in [
        (1, 2.0),
        (2, 2.0 * PI),
        (3, 4.0 * PI),
        (4, 2.0 * PI.powi(2)),
        (5, 8.0 / 3.0 * PI.powi(2)),
        (6, PI.powi(3)),
        (9, 32.0 / 105.0 * PI.powi(4)),
        (12, PI.powi(6) / 60.0),
    ] {
        let area = unit_sphere_area(dims);
        assert!(
            (area / expected - 1.0).abs() < 1e-15,
            "{dims}: {area} vs {expected}"
        );
    }
}

/// Rounding at the end of a bracket once gave sines and cosines above one.
#[test]
fn inversions_stay_in_their_bracket() {
    let next_up = 1.0_f64.next_up();
    assert!(((1.0 - next_up) * (1.0 + next_up)).sqrt().is_nan());
    assert_eq!(complementary(next_up), 0.0);
    assert_eq!(complementary(1.0), 0.0);
    // The integral of one over [0, x], with targets at and just beyond that of the bound.
    for bound in [FRAC_1_SQRT_2, 1.0] {
        for target in [bound, bound.next_up(), bound * (1.0 + 1e-12)] {
            for power in [1, 2, 7] {
                let target = target.powi(power as i32) / power as f64;
                let root = solve(power, [target, 1.0], bound, |_| (1.0, 1.0));
                assert!((0.0..=bound).contains(&root), "{power} {target}: {root:e}");
                assert!(complementary(root) >= 0.0);
            }
        }
    }
    for m in 1..=60 {
        for quadrant in [
            Some(Quadrant::new(0, m)),
            (m > 1).then(|| Quadrant::new(2, m)),
        ] {
            let Some(quadrant) = quadrant else { continue };
            let split = quadrant.mass_below_sine(FRAC_1_SQRT_2) / quadrant.mass();
            let ends = [
                0.0,
                f64::MIN_POSITIVE,
                1e-16,
                split.next_down(),
                split,
                split.next_up(),
            ];
            for below in ends
                .into_iter()
                .chain([1.0 - f64::EPSILON, 1.0_f64.next_down(), 1.0])
            {
                let (sin, cos) = quadrant.invert(below, 1.0 - below);
                for x in [sin, cos] {
                    assert!(
                        (0.0..=1.0).contains(&x),
                        "m = {m}, u = {below:e}: {sin} {cos}"
                    );
                }
            }
        }
    }
}

/// The product of a tiny fraction with the mass underflows, but not its root, the angle.
/// The references are `I⁻¹` of the regularized incomplete beta function to 40 digits.
#[test]
fn the_smallest_fractions_keep_their_angle() {
    let tiny = f64::from_bits(1);
    let close = |value: f64, expected: f64| {
        assert!(
            (value / expected - 1.0).abs() < 1e-12,
            "{value:e} vs {expected:e}"
        );
    };
    for (loops, below, expected) in [
        (2, tiny, 1.427_727_310_985_866_8e-108),
        (2, 1e-300, 8.382_695_966_098_72e-101),
        (200, tiny, 0.285_968_290_636_836_1),
        (200, 1e-300, 0.312_869_465_661_92),
    ] {
        let (sin, cos) = Quadrant::new(2, 3 * loops - 4).invert(below, 1.0);
        close(sin, expected);
        assert_eq!(cos, complementary(sin));
    }
    let (sin, cos) = Quadrant::new(0, 598).invert_half_turn(tiny);
    close(sin, 0.290_542_604_291_081_1);
    assert_eq!(cos, complementary(sin));

    let settings = "symmetry = 'so3'\nprojective_scale = true\nradial_scale = 4.0";
    let chart = QuotientMap::new(quotient(settings), 200).unwrap();
    let mut u = vec![0.5; 596];
    u[0] = tiny;
    let (momenta, _) = chart.map(&u).unwrap();
    assert!(momenta[2] > 0.0);
    close(norm(&momenta[3..]) / 4.0, 0.285_968_290_636_836_1);
}

#[test]
fn logarithmic_sphere_areas_extend_the_representable_ones() {
    for dims in 1..=430 {
        let (area, log) = (unit_sphere_area(dims), log_unit_sphere_area(dims));
        assert!((log.exp() / area - 1.0).abs() < 1e-12, "{dims}: {log}");
    }
    // ln(2 π^(n/2) / Γ(n/2)), evaluated independently to more digits than a double has.
    for (dims, expected) in [
        (455, -744.2632127367947),
        (480, -798.103_988_111_217),
        (600, -1065.089954535032),
    ] {
        let log = log_unit_sphere_area(dims);
        assert!(
            (log - expected).abs() < 1e-12,
            "{dims}: {log} vs {expected}"
        );
    }
}

/// For many momenta `radial_scale^(3L)` and the area of the sphere leave the range of
/// numbers although the density, which has both as factors, does not.
#[test]
fn charts_of_many_momenta_have_a_representable_density_or_none() {
    let settings = "symmetry = 'so3'\nprojective_scale = true\nradial_scale = 4.0";
    let loops = 160;
    assert_eq!(unit_sphere_area(3 * loops), 0.0);
    let projective = quotient(settings);
    let domain = projective
        .reduced_domain(&Domain::continuous(3 * loops))
        .unwrap();
    assert_eq!(domain, Domain::continuous(3 * loops - 4));
    let chart = QuotientMap::new(projective, loops).unwrap();
    let (momenta, jacobian) = chart.map(&vec![0.3; 3 * loops - 4]).unwrap();
    assert!((norm(&momenta) / 4.0 - 1.0).abs() < 1e-13);
    assert!(jacobian.is_normal(), "{jacobian:e}");
    let expected = ((3 * loops) as f64 * 4.0_f64.ln() + log_unit_sphere_area(3 * loops)).exp();
    assert!(
        (jacobian / expected - 1.0).abs() < 1e-12,
        "{jacobian:e} vs {expected:e}"
    );
    // The same from an independent evaluation.
    let independent = 2.380333538247661e-58;
    assert!((jacobian / independent - 1.0).abs() < 1e-12, "{jacobian:e}");

    // Without a radius to compensate, the area alone is an error and not zero.
    for (loops, scale, map) in [
        (200, 1.0, "exact_measure"),
        (160, 1.0, "exact_measure"),
        (200, 1.0, "smooth_angles"),
        (200, 100.0, "smooth_angles"),
        (200, 100.0, "exact_measure"),
    ] {
        let quotient = quotient(&format!(
            "symmetry = 'so3'\nprojective_scale = true\nradial_scale = {scale}\n\
             sphere_map = '{map}'"
        ));
        assert!(
            QuotientMap::new(quotient, loops).is_none(),
            "{loops} {scale} {map}"
        );
        let error = quotient
            .reduced_domain(&Domain::continuous(3 * loops))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not representable"), "{error}");
    }

    // The radial power (1 − t)^(3L + 1) underflows from u = 0.336 on for 48 momenta.
    let loops = 48;
    let dims = (3 * loops) as f64;
    let chart = QuotientMap::new(quotient("symmetry = 'so3'\nradial_scale = 0.05"), loops).unwrap();
    let mut u = vec![0.5; 3 * loops - 3];
    let mut underflows = [false; 2];
    for i in 1..90 {
        u[0] = i as f64 / 100.0;
        let complement = -(u[0].ln() / dims).exp_m1();
        underflows[usize::from(complement.powi(3 * loops as i32 + 1).is_normal())] = true;
        let (_, jacobian) = chart.map(&u).unwrap();
        let expected = dims * 0.05_f64.ln() + log_unit_sphere_area(3 * loops)
            - dims.ln()
            - (dims + 1.0) * complement.ln();
        assert!(
            (jacobian.ln() - expected).abs() < 1e-10,
            "{} {jacobian:e}",
            u[0]
        );
    }
    assert_eq!(underflows, [true; 2], "both forms of the density");
}

/// The product of the densities of many smooth angles leaves the range of numbers before the
/// power of the radius that compensates it is multiplied.
#[test]
fn smooth_densities_of_many_momenta_are_combined_before_they_are_rounded() {
    let card = "symmetry = 'so2'\nprojective_scale = true\nradial_scale = 1e4\n\
                sphere_map = 'smooth_angles'";
    let smooth = quotient(card);
    let domain = smooth.reduced_domain(&Domain::continuous(72)).unwrap();
    assert_eq!(domain, Domain::continuous(70));
    let chart = QuotientMap::new(smooth, 24).unwrap();
    let (momenta, jacobian) = chart.map(&[0.25; 70]).unwrap();
    assert!((norm(&momenta) / 1e4 - 1.0).abs() < 1e-13);
    // 10^288 · 2π · π^70 · 2^(−2485/2), evaluated independently to 40 digits.
    let expected = 3.705_965_264_764_734e-51;
    assert!((jacobian / expected - 1.0).abs() < 1e-12, "{jacobian:e}");
    assert_eq!(FRAC_1_SQRT_2.powi(2485), 0.0, "the angular factor alone");
    let child = analytic(Domain::continuous(72), &["value"], |_, k| {
        vec![(norm(k.as_flattened()) / 1e4).powi(-72)]
    });
    let mut evaluator = wrap(card, child).unwrap();
    let batch = Batch::new(vec![Point::new(vec![0.25; 70], vec![], 1.0)]);
    let value = evaluator.eval_values(&batch, &["value".into()]).unwrap()[0];
    assert!((value / expected - 1.0).abs() < 1e-11, "{value:e}");

    // Only a factor of zero gives zero. Anything else out of range is an error.
    for i in [0, 35, 69] {
        for edge in [0.0, 1.0] {
            let mut u = [0.25; 70];
            u[i] = edge;
            assert_eq!(chart.map(&u).unwrap().1, 0.0, "coordinate {i} = {edge}");
        }
    }
    assert!(chart.map(&[0.1; 70]).unwrap_err().contains("underflows"));
    assert!(chart.map(&[0.5; 70]).unwrap_err().contains("overflows"));

    // The same with a radius, and with the squared cosine of the group of all rotations.
    let loops = 30;
    let radial = quotient("symmetry = 'so3'\nradial_scale = 0.3\nsphere_map = 'smooth_angles'");
    let chart = QuotientMap::new(radial, loops).unwrap();
    let (dims, count) = ((3 * loops) as f64, 3 * loops - 4);
    let mut underflows = 0;
    for x in [0.3, 0.4, 0.5] {
        let mut u = vec![x; count + 1];
        u[0] = 0.5;
        let complement = -(0.5_f64.ln() / dims).exp_m1();
        let (sin, cos) = (FRAC_PI_2 * x).sin_cos();
        let angles = 2.0 * cos.ln()
            + count as f64 * sin.ln()
            + ((1..count).sum::<usize>() as f64) * (PI * x).sin().ln();
        underflows += usize::from(angles.exp() == 0.0);
        let expected = dims * 0.3_f64.ln() - dims.ln() - (dims + 1.0) * complement.ln()
            + (8.0 * PI * PI * FRAC_PI_2).ln()
            + (count - 1) as f64 * PI.ln()
            + angles;
        let (_, jacobian) = chart.map(&u).unwrap();
        assert!((jacobian.ln() - expected).abs() < 1e-10, "{x} {jacobian:e}");
    }
    assert!((1..3).contains(&underflows), "{underflows}");
}

/// Half of the smallest coordinate is zero, and its product with `π` keeps one digit. Neither
/// makes the point one of the boundary, nor its density inaccurate.
#[test]
fn smooth_densities_next_to_the_boundary_are_exact() {
    let tiny = f64::from_bits(1);
    let close = |jacobian: f64, expected: f64| {
        let error = (jacobian / expected - 1.0).abs();
        assert!(error < 1e-12, "{jacobian:e} vs {expected:e}: {error:e}");
    };
    // References from the closed form in 60 digits, rounded to double precision.
    let smooth = quotient("symmetry = 'so3'\nradial_scale = 1e50\nsphere_map = 'smooth_angles'");
    let chart = QuotientMap::new(smooth, 2).unwrap();
    let radial = 1.0 - 2.0_f64.powi(-32);
    let (momenta, jacobian) = chart.map(&[radial, tiny, 0.5]).unwrap();
    close(jacobian, 2.951_855_409_582_760_3e-272);
    let radius = norm(&momenta);
    assert!((momenta[2] / radius - 1.0).abs() < 1e-15);
    // The angle itself is subnormal, but k₂ does not vanish.
    assert!(momenta[3] > 0.0 && momenta[3] < 1e-320 * radius);
    for (u, edge) in [
        ([radial, 0.0, 0.5], true),
        ([radial, 1.0, 0.5], true),
        ([radial, tiny, 0.0], true),
        ([radial, tiny, 1.0], true),
        ([0.5, 1.0_f64.next_down(), 0.5], false),
        ([0.5, 0.5, 1.0_f64.next_down()], false),
        ([0.5, 0.5, tiny], false),
    ] {
        let (_, jacobian) = chart.map(&u).unwrap();
        assert_eq!(jacobian == 0.0, edge, "{u:?}: {jacobian:e}");
    }
    // A density that is lost in the interior stays an error.
    let message = chart.map(&[0.5, tiny, 0.5]).unwrap_err();
    assert!(message.contains("underflows"), "{message}");

    // A single polar angle.
    let smooth = quotient(
        "symmetry = 'so2'\nprojective_scale = true\nradial_scale = 1e60\n\
         sphere_map = 'smooth_angles'",
    );
    let chart = QuotientMap::new(smooth, 1).unwrap();
    close(chart.map(&[tiny]).unwrap().1, 3.063_827_222_636_942_5e-142);

    // The two forms of the logarithm agree where they meet.
    for quotient in [
        smooth,
        quotient("symmetry = 'so3'\nsphere_map = 'smooth_angles'"),
    ] {
        let loops = if quotient.projective { 1 } else { 2 };
        let chart = QuotientMap::new(quotient, loops).unwrap();
        let at = |x: f64| {
            let mut u = vec![0.5; quotient.reduced_dims(loops)];
            u[usize::from(!quotient.projective)] = x;
            chart.map(&u).unwrap().1
        };
        close(at(1e-150_f64.next_down()), at(1e-150));
    }
}

/// A product of sines that is subnormal, or zero, on the unit sphere is not at the radius.
#[test]
fn momenta_next_to_the_boundary_are_scaled_before_they_are_rounded() {
    let tiny = f64::from_bits(1);
    let map = |settings: &str, loops, u: &[f64]| {
        let chart = QuotientMap::new(quotient(settings), loops).unwrap();
        chart.map(u).unwrap().0
    };
    let close = |value: f64, expected: f64| {
        let error = (value / expected - 1.0).abs();
        assert!(error < 1e-12, "{value:e} vs {expected:e}: {error:e}");
    };
    // References from the closed form in 70 digits, rounded to double precision.
    let radial = 1.0 - 2.0_f64.powi(-32);
    let so3 = "symmetry = 'so3'\nprojective_scale = false\nradial_scale = 1e50\n\
               sphere_map = 'smooth_angles'";
    let k = map(so3, 2, &[radial, tiny, 0.05]);
    close(k[2], 2.576_980_377_25e60);
    close(k[3], 3.128_585_922_780_800_7e-264);
    close(k[5], 1.975_311_410_874_83e-263);
    assert_eq!([k[0], k[1], k[4]], [0.0; 3]);

    // The radius is included once in both parts along the frame of an axial group.
    let so2 = "symmetry = 'so2'\nprojective_scale = true\nradial_scale = 1e60\n\
               sphere_map = 'smooth_angles'";
    let k = map(so2, 1, &[tiny]);
    close(k[0], 1.552_153_003_365_956_6e-263);
    assert_eq!(k[1..], [0.0, 1e60]);

    // Without rotations, also for a negative sine and a product of two small ones.
    for sphere_map in SPHERE_MAPS {
        let trivial = |scale: &str| {
            format!("projective_scale = true\nradial_scale = {scale}\nsphere_map = '{sphere_map}'")
        };
        let k = map(&trivial("1e60"), 1, &[0.5, tiny]);
        close(k[2], 3.104_306_006_731_913_3e-263);
        if sphere_map == "smooth_angles" {
            let k = map(&trivial("1e60"), 1, &[tiny, 0.75]);
            close(k[2], -1.552_153_003_365_956_6e-263);
            let k = map(&trivial("1e100"), 1, &[1e-170, 1e-170]);
            close(k[2], 1.973_920_880_217_871_6e-239);
        }
        // An exact zero stays one.
        let k = map(&trivial("1e60"), 1, &[0.5, 0.0]);
        assert_eq!(k[2], 0.0);
    }
}

// Charts.

#[test]
fn reduced_dimensions_are_as_documented_and_invertible() {
    let inactive = quotient("");
    assert!(!inactive.is_active());
    for loops in 1..=40 {
        let n = 3 * loops;
        for (settings, expected) in [
            ("projective_scale = true", n - 1),
            ("symmetry = 'so2'", n - 1),
            ("symmetry = 'so2'\nprojective_scale = true", n - 2),
            ("symmetry = 'so3'", if loops == 1 { 1 } else { n - 3 }),
            (
                "symmetry = 'so3'\nprojective_scale = true",
                if loops == 1 { 0 } else { n - 4 },
            ),
        ] {
            let quotient = quotient(settings);
            assert!(quotient.is_active());
            assert_eq!(
                quotient.reduced_dims(loops),
                expected,
                "{settings}, L = {loops}"
            );
            assert_eq!(
                quotient.loops(expected),
                Some(loops),
                "{settings}, L = {loops}"
            );
        }
    }
    for settings in ACTIVE {
        let quotient = quotient(settings);
        let charts: Vec<_> = (1..20).map(|loops| quotient.reduced_dims(loops)).collect();
        for dims in 0..50 {
            assert_eq!(
                quotient.loops(dims).is_some(),
                charts.contains(&dims),
                "{settings} {dims}"
            );
        }
    }
}

#[test]
fn frames_are_right_handed_and_cyclic() {
    let (x, y, z) = ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
    for (axis, frame) in [(z, [x, y, z]), (x, [y, z, x]), (y, [z, x, y])] {
        assert_eq!(Group::axial(axis), Some(Group::Axial(frame)));
        // The length of the axis is irrelevant, also where its square overflows.
        for scale in [3.0, 1e-200, 1e200] {
            assert_eq!(
                Group::axial(axis.map(|c| c * scale)),
                Some(Group::Axial(frame))
            );
        }
    }
    for axis in [
        [1.0, 2.0, 3.0],
        [-1.0, -1.0, -1.0],
        [0.0, -2.0, 1e-9],
        [5.0, 5.0, 0.0],
    ] {
        let Some(Group::Axial([e1, e2, a])) = Group::axial(axis) else {
            panic!("{axis:?}")
        };
        for (v, w, expected) in [
            (e1, e1, 1.0),
            (e2, e2, 1.0),
            (a, a, 1.0),
            (e1, e2, 0.0),
            (e2, a, 0.0),
            (e1, a, 0.0),
        ] {
            assert!((dot(v, w) - expected).abs() < 1e-15, "{axis:?}");
        }
        assert!((dot(cross(e1, e2), a) - 1.0).abs() < 1e-15);
        assert!((dot(a, axis) - norm(&axis)).abs() < 1e-15 * norm(&axis) * 4.0);
    }
    for axis in [[0.0; 3], [f64::NAN, 0.0, 1.0], [f64::INFINITY, 0.0, 0.0]] {
        assert_eq!(Group::axial(axis), None);
    }
}

#[test]
fn charts_keep_the_radius_and_land_on_their_slice() {
    for settings in ACTIVE {
        for map in SPHERE_MAPS {
            let quotient = quotient(&format!(
                "{settings}\nradial_scale = 2.5\nsphere_map = '{map}'"
            ));
            for loops in 1..=4 {
                let chart = QuotientMap::new(quotient, loops).unwrap();
                for u in interior(quotient.reduced_dims(loops), 50) {
                    let (momenta, jacobian) = chart.map(&u).unwrap();
                    assert_eq!(momenta.len(), 3 * loops);
                    assert!(jacobian.is_finite() && jacobian > 0.0);
                    let radius = if quotient.projective {
                        2.5
                    } else {
                        let t = u[0].powf(1.0 / (3 * loops) as f64);
                        2.5 * t / (1.0 - t)
                    };
                    let length = norm(&momenta);
                    assert!(
                        (length / radius - 1.0).abs() < 1e-14,
                        "{settings} {length} {radius}"
                    );
                    let k = momenta.as_chunks::<3>().0;
                    match quotient.group {
                        Group::Trivial => {}
                        Group::Axial([e1, e2, _]) => {
                            assert!(dot(k[0], e2).abs() < 1e-15 * radius);
                            assert!(dot(k[0], e1) >= 0.0);
                        }
                        Group::Rotations => {
                            assert_eq!(k[0][..2], [0.0, 0.0]);
                            assert!(k[0][2] >= 0.0);
                            if loops > 1 {
                                assert_eq!(k[1][1], 0.0);
                                assert!(k[1][0] >= 0.0);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn determinant(mut m: Vec<Vec<f64>>) -> f64 {
    let mut result = 1.0;
    for i in 0..m.len() {
        let pivot = (i..m.len())
            .max_by(|&a, &b| m[a][i].abs().total_cmp(&m[b][i].abs()))
            .unwrap();
        if pivot != i {
            m.swap(i, pivot);
            result = -result;
        }
        let row = m[i].clone();
        result *= row[i];
        for other in &mut m[i + 1..] {
            let factor = other[i] / row[i];
            for (x, y) in other.iter_mut().zip(&row).skip(i) {
                *x -= factor * y;
            }
        }
    }
    result
}

/// The density of a chart from the full `3L × 3L` Jacobian matrix of
/// `(u, rotation, scale) → scale · rotation · K(u)` and the volume of the rotations.
fn numerical_density(chart: &QuotientMap, quotient: &Quotient, loops: usize, u: &[f64]) -> f64 {
    let (x, y, z) = ([1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]);
    // Rotations R_z(α) R_y(β) R_z(γ) have the invariant measure sin β dα dβ dγ, and the
    // stabilizer of a single momentum along z removes γ.
    let (rotations, volume) = match quotient.group {
        Group::Trivial => (vec![], 1.0),
        Group::Axial([_, _, axis]) => (vec![(axis, 0.4)], TAU),
        Group::Rotations if loops == 1 => (vec![(y, FRAC_PI_2), (z, 0.3)], 4.0 * PI),
        Group::Rotations => (vec![(z, 0.7), (y, FRAC_PI_2), (z, 0.3)], 8.0 * PI * PI),
    };
    let _ = x;
    let mut point = u.to_vec();
    point.extend(rotations.iter().map(|(_, angle)| angle));
    point.extend(quotient.projective.then_some(0.0));
    let n = 3 * loops;
    assert_eq!(point.len(), n);
    let embed = |point: &[f64]| {
        let mut k = chart.map(&point[..u.len()]).unwrap().0;
        for ((axis, _), angle) in rotations.iter().zip(&point[u.len()..]) {
            k = rotate(&k, *axis, *angle);
        }
        if quotient.projective {
            k.iter_mut().for_each(|x| *x *= point[n - 1].exp());
        }
        k
    };
    let step = 1e-3;
    let rows = (0..n)
        .map(|i| {
            let shifted = |steps: f64| {
                let mut point = point.clone();
                point[i] += steps * step;
                embed(&point)
            };
            let (a, b, c, d) = (shifted(1.0), shifted(-1.0), shifted(2.0), shifted(-2.0));
            (0..n)
                .map(|j| (8.0 * (a[j] - b[j]) - (c[j] - d[j])) / (12.0 * step))
                .collect()
        })
        .collect();
    volume * determinant(rows).abs()
}

#[test]
fn jacobians_match_the_numerical_volume_of_orbits() {
    let mut worst = 0.0_f64;
    for settings in ACTIVE {
        for map in SPHERE_MAPS {
            let quotient = quotient(&format!(
                "{settings}\nradial_scale = 1.7\nsphere_map = '{map}'"
            ));
            for loops in 1..=4 {
                let chart = QuotientMap::new(quotient, loops).unwrap();
                for u in interior(quotient.reduced_dims(loops), 4) {
                    let (_, jacobian) = chart.map(&u).unwrap();
                    let expected = numerical_density(&chart, &quotient, loops, &u);
                    let error = (jacobian / expected - 1.0).abs();
                    assert!(
                        error < 1e-8,
                        "{settings}, {map}, L = {loops}, u = {u:?}: {jacobian} vs {expected}"
                    );
                    worst = worst.max(error);
                }
            }
        }
    }
    println!("numerical Jacobians: relative error {worst:e}");
}

#[test]
fn boundaries_are_finite_and_invalid_coordinates_are_rejected() {
    for settings in ACTIVE {
        for map in SPHERE_MAPS {
            let quotient = quotient(&format!("{settings}\nsphere_map = '{map}'"));
            for loops in 1..=4 {
                let chart = QuotientMap::new(quotient, loops).unwrap();
                let dims = quotient.reduced_dims(loops);
                let center = vec![0.5; dims];
                let (_, typical) = chart.map(&center).unwrap();
                let angles = usize::from(!quotient.projective);
                for i in 0..dims {
                    let at = |x: f64| {
                        let mut u = center.clone();
                        u[i] = x;
                        chart.map(&u)
                    };
                    for bad in [-1e-300, 1.0 + f64::EPSILON, f64::NAN, f64::INFINITY] {
                        assert!(at(bad).unwrap_err().contains("outside the unit interval"));
                    }
                    let edge = [0.0, f64::MIN_POSITIVE, 1e-16, 1.0 - 1e-16];
                    for x in edge.into_iter().chain((i >= angles).then_some(1.0)) {
                        let (momenta, jacobian) = match at(x) {
                            // The density is zero on the boundary, and lost next to it.
                            Err(err) if i >= angles && x == f64::MIN_POSITIVE => {
                                assert!(map == "smooth_angles" && err.contains("underflows"));
                                continue;
                            }
                            mapped => mapped.unwrap(),
                        };
                        assert!(momenta.iter().all(|k| k.is_finite()), "{settings} {i} {x}");
                        assert!(jacobian.is_finite() && jacobian >= 0.0);
                        // Degenerate orbits are no spike: in particular for ρ → 0.
                        if i >= angles {
                            assert!(jacobian <= 64.0 * typical, "{settings} {map} {i} {x}");
                        }
                    }
                }
                if !quotient.projective {
                    let mut u = center.clone();
                    u[0] = 0.0;
                    let (momenta, jacobian) = chart.map(&u).unwrap();
                    assert!(momenta.iter().all(|&k| k == 0.0));
                    let mut next = u.clone();
                    next[0] = 1e-300;
                    // The radial density is continuous at the origin.
                    let (_, nearby) = chart.map(&next).unwrap();
                    assert!((nearby / jacobian - 1.0).abs() < 1e-20_f64.max(1e-14) || loops > 1);
                    u[0] = 1.0;
                    assert!(chart.map(&u).unwrap_err().contains("boundary"));
                }
                assert!(chart.map(&vec![0.5; dims + 1]).is_err());
            }
        }
    }
    // The density grows like (1 − t)^−(3L + 1) and finally overflows, which is an error.
    let chart = QuotientMap::new(quotient("symmetry = 'so3'"), 8).unwrap();
    let mut u = vec![0.5; 21];
    u[0] = 1.0_f64.next_down();
    assert!(chart.map(&u).unwrap_err().contains("too close to one"));
    assert!(QuotientMap::new(quotient("symmetry = 'so3'\nradial_scale = 1e200"), 1).is_none());
    assert!(QuotientMap::new(quotient("symmetry = 'so3'\nradial_scale = 1e-200"), 1).is_none());
}

// Integrals with known values.

/// `Γ(n/2)`.
fn gamma_half(n: usize) -> f64 {
    match n {
        1 => PI.sqrt(),
        2 => 1.0,
        _ => (n - 2) as f64 / 2.0 * gamma_half(n - 2),
    }
}

fn unit(v: [f64; 3]) -> [f64; 3] {
    v.map(|x| x / norm(&v))
}

/// The symmetric matrix `δ_ij (1 + 0.4 i) + c` and its determinant.
fn coupling(loops: usize, c: f64) -> (impl Fn(usize, usize) -> f64 + Copy, f64) {
    let diagonal = |i: usize| 1.0 + 0.4 * i as f64;
    let product: f64 = (0..loops).map(diagonal).product();
    let inverse: f64 = (0..loops).map(|i| 1.0 / diagonal(i)).sum();
    (
        move |i, j| c + if i == j { diagonal(i) } else { 0.0 },
        product * (1.0 + c * inverse),
    )
}

/// Gaussian-damped integrands invariant under rotations about `axis` but not under all,
/// and their integrals. The last one is odd under reflections.
fn axial_gaussians(loops: usize, axis: [f64; 3]) -> (Analytic, Vec<f64>) {
    let axis = unit(axis);
    let (a, b, c, g): (f64, f64, f64, f64) = (1.3, 0.7, 0.6, 0.8);
    let integrand = move |_: &[i64], k: &[[f64; 3]]| {
        let along = |i: usize| dot(k[i], axis);
        let exponent: f64 = (0..k.len())
            .map(|i| a * (dot(k[i], k[i]) - along(i).powi(2)) + b * along(i).powi(2))
            .sum();
        let gaussian = (-exponent).exp();
        let shifted = gaussian * (1.0 + c * along(0));
        if k.len() == 1 {
            return vec![
                shifted,
                shifted * (1.0 + c * along(0)),
                gaussian * along(0).max(0.0),
            ];
        }
        let coupled = 1.0 + g * (dot(k[0], k[1]) - along(0) * along(1));
        let chiral = dot(axis, cross(k[0], k[1])).max(0.0);
        vec![
            shifted,
            shifted * (1.0 + c * along(0)) * coupled * coupled,
            gaussian * chiral,
        ]
    };
    let volume = (PI / a * (PI / b).sqrt()).powi(loops as i32);
    let (across, along) = (0.5 / a, 0.5 / b);
    let squared = volume * (1.0 + c * c * along);
    let exact = if loops == 1 {
        vec![volume, squared, volume * (along / TAU).sqrt()]
    } else {
        vec![
            volume,
            squared * (1.0 + 2.0 * (g * across).powi(2)),
            volume * across / 2.0,
        ]
    };
    let domain = Domain::continuous(3 * loops);
    (
        analytic(domain, &["shifted", "coupled", "chiral"], integrand),
        exact,
    )
}

/// Gaussian-damped integrands invariant under all rotations, and their integrals. For
/// three or more momenta the last one is odd under parity, so only proper rotations
/// leave it unchanged.
fn isotropic_gaussians(loops: usize) -> (Analytic, Vec<f64>) {
    let integrand = |_: &[i64], k: &[[f64; 3]]| {
        let gaussian = (-k.iter().map(|k| dot(*k, *k)).sum::<f64>()).exp();
        let coupled = if k.len() == 1 {
            1.0 + dot(k[0], k[0])
        } else {
            (1.0 + dot(k[0], k[1])).powi(2)
        };
        let last = if k.len() < 3 {
            norm(&k[0])
        } else {
            dot(k[0], cross(k[1], k[2])).max(0.0)
        };
        vec![gaussian, gaussian * coupled, gaussian * last]
    };
    let volume = PI.powf(1.5 * loops as f64);
    let exact = vec![
        volume,
        volume * if loops == 1 { 2.5 } else { 1.75 },
        volume / PI.sqrt() * if loops < 3 { 2.0 } else { 0.5 },
    ];
    let domain = Domain::continuous(3 * loops);
    (
        analytic(domain, &["gaussian", "coupled", "last"], integrand),
        exact,
    )
}

/// `(K·A K)^(−3L/2)` with a quadratic form of the given symmetry, whose integral over the
/// sphere is `Area/√det A`, and for three momenta under all rotations a parity-odd
/// companion. All are homogeneous of degree `−3L`.
fn homogeneous(symmetry: SymmetryMode, axis: [f64; 3], loops: usize) -> (Analytic, Vec<f64>) {
    let n = 3 * loops;
    let axis = unit(axis);
    let (across, across_determinant) = coupling(loops, 0.3);
    let (along, along_determinant) = coupling(loops, 0.9);
    let form = move |k: &[[f64; 3]]| -> f64 {
        let flat = k.as_flattened();
        match symmetry {
            SymmetryMode::None => (flat.iter().enumerate())
                .map(|(i, x)| (1.0 + 0.2 * i as f64) * x * x)
                .sum(),
            _ => (0..k.len())
                .flat_map(|i| (0..k.len()).map(move |j| (i, j)))
                .map(|(i, j)| {
                    let parallel = dot(k[i], axis) * dot(k[j], axis);
                    if symmetry == SymmetryMode::So2 {
                        across(i, j) * (dot(k[i], k[j]) - parallel) + along(i, j) * parallel
                    } else {
                        across(i, j) * dot(k[i], k[j])
                    }
                })
                .sum(),
        }
    };
    let determinant = match symmetry {
        SymmetryMode::None => (0..n).map(|i| 1.0 + 0.2 * i as f64).product(),
        SymmetryMode::So2 => across_determinant.powi(2) * along_determinant,
        SymmetryMode::So3 => across_determinant.powi(3),
    };
    let area = unit_sphere_area(n);
    let chiral = symmetry == SymmetryMode::So3 && loops == 3;
    let integrand = move |_: &[i64], k: &[[f64; 3]]| {
        let radius = norm(k.as_flattened());
        let odd = if chiral {
            dot(k[0], cross(k[1], k[2])).max(0.0) / radius.powi(n as i32 + 3)
        } else {
            radius.powi(-(n as i32))
        };
        vec![form(k).powf(-0.5 * n as f64), odd]
    };
    // For unit-variance Gaussian momenta the triple product averages to √(2/π) over its
    // positive part, and the radius is independent of the direction.
    let cube = 2.0_f64.powf(1.5) * gamma_half(n + 3) / gamma_half(n);
    let odd = if chiral {
        (2.0 / PI).sqrt() / cube
    } else {
        1.0
    };
    let exact = vec![area / f64::sqrt(determinant), area * odd];
    (
        analytic(Domain::continuous(n), &["form", "radial"], integrand),
        exact,
    )
}

const AXES: [(&str, [f64; 3]); 4] = [
    ("'x'", [1.0, 0.0, 0.0]),
    ("'y'", [0.0, 1.0, 0.0]),
    ("'z'", [0.0, 0.0, 1.0]),
    ("[1.0, 2.0, 3.0]", [1.0, 2.0, 3.0]),
];

/// Draws each angle from its own density, as a grid trained on the chart would, by
/// rejection from the uniform distribution. The flat angles of the smooth chart multiply
/// the variance by `∏ π∫sin^(2m)/(∫sin^m)²`, more than a thousand for four momenta, which
/// would hide a bias from a uniform sampler.
fn adapted(quotient: &Quotient, loops: usize, samples: usize, seed: u64) -> Batch {
    let n = 3 * loops as i32;
    // The powers of cos φ and sin φ of every angle.
    let powers: Vec<(i32, i32)> = match quotient.group {
        Group::Trivial => (0..n - 1).map(|j| (0, n - 2 - j)).collect(),
        Group::Axial(_) => (0..n - 2).map(|j| (0, n - 2 - j)).collect(),
        Group::Rotations if loops == 1 => vec![],
        Group::Rotations => (0..n - 4)
            .map(|j| (if j == 0 { 2 } else { 0 }, n - 4 - j))
            .collect(),
    };
    let means: Vec<f64> = powers
        .iter()
        .map(|&(cosine, sine)| angular_mass(cosine, sine, FRAC_PI_2, false) / FRAC_PI_2)
        .collect();
    let mut rng = Xoshiro256PlusPlus::seed_from_u64(seed);
    let points = (0..samples)
        .map(|_| {
            let mut weight = 1.0;
            let mut u: Vec<f64> = (0..usize::from(!quotient.projective))
                .map(|_| rng.random())
                .collect();
            for (&(cosine, sine), mean) in powers.iter().zip(&means) {
                let (x, density) = loop {
                    let x: f64 = rng.random();
                    // Only an angle without a factor cos² φ covers the half turn.
                    let (sin, cos) = (x * if cosine == 0 { PI } else { FRAC_PI_2 }).sin_cos();
                    let density = cos.powi(cosine) * sin.powi(sine);
                    if rng.random::<f64>() < density {
                        break (x, density);
                    }
                };
                u.push(x);
                weight *= mean / density;
            }
            Point::new(u, vec![], weight)
        })
        .collect();
    Batch::new(points)
}

/// Estimates with a sampler suited to the chart.
fn estimate(evaluator: &mut SymmetryQuotientEvaluator, loops: usize, seed: u64) -> Vec<(f64, f64)> {
    let quotient = evaluator.quotient;
    match quotient.sphere_map {
        SymmetrySphereMap::ExactMeasure => naive(evaluator, 20_000, seed),
        SymmetrySphereMap::SmoothAngles => {
            let batch = adapted(&quotient, loops, 20_000, seed);
            reduce(evaluator, &batch)
        }
    }
}

/// Half of the samples have `|K| < 3L radial_scale / ln 2`, which should be of the size
/// `√(3L/2)` of typical momenta of `exp(−K²)`.
fn gaussian_scale(loops: usize) -> f64 {
    0.6 / (loops + 1) as f64
}

fn check_axial_gaussians(loops: usize) {
    for (i, (name, axis)) in AXES.into_iter().enumerate() {
        let (child, exact) = axial_gaussians(loops, axis);
        // Every axis with one map, and the oblique one with both.
        for map in &SPHERE_MAPS[if i == 3 { 0..2 } else { i % 2..i % 2 + 1 }] {
            let (child, _) = (axial_gaussians(loops, axis).0, &child);
            let settings = format!(
                "symmetry = 'so2'\naxis = {name}\nsphere_map = '{map}'\nradial_scale = {}",
                gaussian_scale(loops)
            );
            let mut evaluator = wrap(&settings, child).unwrap();
            let estimates = estimate(&mut evaluator, loops, 11 + i as u64);
            assert_unbiased(
                &format!("L = {loops}, {settings}"),
                &estimates,
                &exact,
                0.05,
            );
        }
    }
}

#[test]
fn axial_integrals_of_one_momentum_are_unbiased() {
    check_axial_gaussians(1);
}

#[test]
fn axial_integrals_of_two_momenta_are_unbiased() {
    check_axial_gaussians(2);
}

#[test]
fn axial_integrals_of_three_momenta_are_unbiased() {
    check_axial_gaussians(3);
}

#[test]
fn axial_integrals_of_four_momenta_are_unbiased() {
    check_axial_gaussians(4);
}

#[test]
fn rotation_invariant_integrals_are_unbiased() {
    for loops in 1..=4 {
        for map in SPHERE_MAPS {
            let (child, exact) = isotropic_gaussians(loops);
            let settings = format!(
                "symmetry = 'so3'\nsphere_map = '{map}'\nradial_scale = {}",
                gaussian_scale(loops)
            );
            let mut evaluator = wrap(&settings, child).unwrap();
            let estimates = estimate(&mut evaluator, loops, 23);
            assert_unbiased(
                &format!("L = {loops}, {settings}"),
                &estimates,
                &exact,
                0.05,
            );
        }
    }
}

fn check_homogeneous(symmetry: &str, mode: SymmetryMode, axis: [f64; 3]) {
    for loops in 1..=4 {
        for map in SPHERE_MAPS {
            let (child, exact) = homogeneous(mode, axis, loops);
            let settings = format!(
                "{symmetry}\nprojective_scale = true\nradial_scale = 1.9\nsphere_map = '{map}'"
            );
            let mut evaluator = wrap(&settings, child).unwrap();
            let estimates = estimate(&mut evaluator, loops, 31);
            let label = format!("L = {loops}, {settings}");
            assert_unbiased(&label, &estimates, &exact, 0.05);
            if map == "exact_measure" && !(mode == SymmetryMode::So3 && loops == 3) {
                // The constant density reproduces a constant at every point.
                let dims = evaluator.domain().fixed_continuous_dims().unwrap();
                for u in interior(dims, 20) {
                    let batch = Batch::new(vec![Point::new(u, vec![], 1.0)]);
                    let value = evaluator.eval_values(&batch, &["radial".into()]).unwrap()[0];
                    assert!((value / exact[1] - 1.0).abs() < 1e-13, "{label}: {value}");
                }
            }
        }
    }
}

#[test]
fn projective_integrals_without_rotations_are_unbiased() {
    check_homogeneous("symmetry = 'none'", SymmetryMode::None, [0.0, 0.0, 1.0]);
}

#[test]
fn projective_axial_integrals_are_unbiased() {
    check_homogeneous(
        "symmetry = 'so2'\naxis = [1, 2, 3]",
        SymmetryMode::So2,
        [1.0, 2.0, 3.0],
    );
}

#[test]
fn projective_rotation_invariant_integrals_are_unbiased() {
    check_homogeneous("symmetry = 'so3'", SymmetryMode::So3, [0.0, 0.0, 1.0]);
}

/// Product quadrature in the coordinates of the smooth chart reproduces the integrals to
/// many digits, which a statistical test cannot.
#[test]
fn smooth_charts_reproduce_integrals_by_quadrature() {
    fn integrate(quotient: Quotient, loops: usize, child: &Analytic, points: usize) -> f64 {
        let chart = QuotientMap::new(quotient, loops).unwrap();
        let dims = quotient.reduced_dims(loops);
        let nodes = gauss_legendre(points);
        let n = 3 * loops as i32;
        (0..points.pow(dims as u32))
            .map(|mut index| {
                let mut weight = 1.0;
                let u: Vec<f64> = (0..dims)
                    .map(|i| {
                        let (x, w) = nodes[index % points];
                        index /= points;
                        weight *= w;
                        if i == 0 && !quotient.projective {
                            // u = x^(3L) removes the fractional power of the radial map.
                            weight *= n as f64 * x.powi(n - 1);
                            x.powi(n)
                        } else {
                            x
                        }
                    })
                    .collect();
                let (momenta, jacobian) = chart.map(&u).unwrap();
                let row = (child.integrand)(&[], momenta.as_chunks().0);
                weight * jacobian * row[if quotient.projective { 0 } else { 1 }]
            })
            .sum()
    }
    let axis = [1.0, 2.0, 3.0];
    let so2 = "symmetry = 'so2'\naxis = [1, 2, 3]";
    let projective = "projective_scale = true";
    for (settings, loops, points, (child, exact)) in [
        (so2.to_owned(), 1, 60, axial_gaussians(1, axis)),
        ("symmetry = 'so3'".to_owned(), 1, 80, isotropic_gaussians(1)),
        ("symmetry = 'so3'".to_owned(), 2, 40, isotropic_gaussians(2)),
        (
            projective.to_owned(),
            1,
            50,
            homogeneous(SymmetryMode::None, axis, 1),
        ),
        (
            format!("{so2}\n{projective}"),
            1,
            50,
            homogeneous(SymmetryMode::So2, axis, 1),
        ),
        (
            format!("{so2}\n{projective}"),
            2,
            20,
            homogeneous(SymmetryMode::So2, axis, 2),
        ),
        (
            format!("symmetry = 'so3'\n{projective}"),
            2,
            50,
            homogeneous(SymmetryMode::So3, axis, 2),
        ),
    ] {
        let quotient = quotient(&format!(
            "{settings}\nradial_scale = 1.4\nsphere_map = 'smooth_angles'"
        ));
        let value = integrate(quotient, loops, &child, points);
        let exact = exact[if quotient.projective { 0 } else { 1 }];
        let error = (value / exact - 1.0).abs();
        println!("{settings:?}, L = {loops}: relative error {error:e}");
        assert!(error < 1e-8, "{settings}, L = {loops}: {value} vs {exact}");
    }
}

#[test]
fn one_momentum_modulo_rotations_and_scale_is_a_single_evaluation() {
    let card = "symmetry = 'so3'\nprojective_scale = true\nradial_scale = 3.0";
    let child = analytic(Domain::continuous(3), &["value"], |_, k| {
        vec![1.0 / dot(k[0], k[0]).powf(1.5)]
    });
    let mut evaluator = wrap(card, child).unwrap();
    assert_eq!(evaluator.domain(), Domain::continuous(0));
    let batch = Batch::new(vec![Point::new(vec![], vec![], 1.0)]);
    let value = evaluator.eval_values(&batch, &["value".into()]).unwrap()[0];
    assert!((value / (4.0 * PI) - 1.0).abs() < 1e-15, "{value}");
    assert_eq!(naive(&mut evaluator, 1, 0)[0].0, value);
    // A grid needs a coordinate to train on.
    #[cfg(feature = "symbolica")]
    {
        let havana = sampling(json!({"kind": "havana_training", "seed": 1}));
        assert!(havana.create(evaluator.domain(), None, json!({})).is_err());
    }
}

// Startup verification.

fn gaussian_of(k: &[[f64; 3]]) -> f64 {
    (-k.iter().map(|k| dot(*k, *k)).sum::<f64>()).exp()
}

#[test]
fn integrands_without_the_assumed_symmetry_are_rejected_at_startup() {
    type Violation = fn(&[[f64; 3]]) -> f64;
    let cases: [(&str, &str, Violation); 6] = [
        ("symmetry = 'so2'", "symmetry = \"so2\"", |k| {
            k[0][0] * gaussian_of(k)
        }),
        ("symmetry = 'so2'\naxis = 'x'", "symmetry = \"so2\"", |k| {
            k[1][2] * gaussian_of(k)
        }),
        ("symmetry = 'so3'", "symmetry = \"so3\"", |k| {
            k[0][2] * gaussian_of(k)
        }),
        ("projective_scale = true", "projective_scale", gaussian_of),
        // A regulated integrand scales with its regulator, not with −3L.
        ("projective_scale = true", "projective_scale", |k| {
            let radius = norm(k.as_flattened());
            (-radius).exp() / radius.powi(6)
        }),
        // Both assumptions are tested when both are made.
        (
            "symmetry = 'so3'\nprojective_scale = true",
            "symmetry = \"so3\"",
            |k| k[0][2].abs() / norm(k.as_flattened()).powi(7),
        ),
    ];
    for (settings, claim, integrand) in cases {
        let child = || {
            analytic(Domain::continuous(6), &["value"], move |_, k| {
                vec![integrand(k)]
            })
        };
        let error = error(wrap(settings, child()));
        for part in [
            claim,
            "component 'value'",
            "probe 0",
            "discrete path []",
            "f(K) =",
            "absolute difference",
            "relative difference",
            "verify.atol",
            "verify.rtol",
        ] {
            assert!(error.contains(part), "{settings}: no {part:?} in {error}");
        }
        wrap(
            &format!("{settings}\nverify = {{ enabled = false }}"),
            child(),
        )
        .unwrap_or_else(|err| panic!("{settings}: an explicit opt-out was refused: {err}"));
    }
    let error = error(wrap(
        "projective_scale = true",
        analytic(Domain::continuous(6), &["value"], |_, k| {
            vec![gaussian_of(k)]
        }),
    ));
    assert!(error.contains("λ^6") && error.contains("h(R)"), "{error}");
}

/// The child is only ever evaluated on the slice of the chart. One that returns zero just
/// there is symmetric at generic momenta, and gives an integral of zero.
#[test]
fn children_that_degenerate_on_the_slice_are_rejected() {
    type Slice = fn(&[[f64; 3]]) -> bool;
    let projective = "projective_scale = true\nradial_scale = 2.0";
    let cases: [(String, usize, Slice); 6] = [
        ("symmetry = 'so3'".into(), 1, |k| k[0][..2] == [0.0; 2]),
        ("symmetry = 'so3'".into(), 2, |k| k[1][1] == 0.0),
        ("symmetry = 'so2'".into(), 1, |k| k[0][1] == 0.0),
        ("symmetry = 'so2'\naxis = 'x'".into(), 2, |k| k[0][2] == 0.0),
        (format!("symmetry = 'so3'\n{projective}"), 1, |k| {
            k[0] == [0.0, 0.0, 2.0]
        }),
        (projective.into(), 2, |k| {
            (norm(k.as_flattened()) / 2.0 - 1.0).abs() < 1e-12
        }),
    ];
    for (settings, loops, slice) in cases {
        let child = |degenerate: bool| {
            analytic(Domain::continuous(3 * loops), &["value"], move |_, k| {
                let value = norm(k.as_flattened()).powi(-3 * k.len() as i32);
                vec![if degenerate && slice(k) { 0.0 } else { value }]
            })
        };
        wrap(&settings, child(false)).unwrap();
        let message = error(wrap(&settings, child(true)));
        assert!(message.contains("f(K) = 0e0"), "{settings}: {message}");
    }
    // The isotropic Gaussian without its values on the axis.
    let child = analytic(Domain::continuous(3), &["value"], |_, k| {
        let axis = k[0][0] == 0.0 && k[0][1] == 0.0;
        vec![if axis { 0.0 } else { gaussian_of(k) }]
    });
    let message = error(wrap("symmetry = 'so3'", child));
    assert!(message.contains("violates symmetry = \"so3\""), "{message}");
}

/// Rotated images stay on the sphere, and rescaled ones on the slice. This integrand has both
/// symmetries there, and only an image that leaves both shows that it has neither elsewhere.
#[test]
fn rotations_and_scales_are_tested_together() {
    let value = |k: &[[f64; 3]]| {
        let square = k.iter().map(|k| dot(*k, *k)).sum::<f64>();
        square.powi(-3) * (1.0 + (square - 1.0).powi(2) * k[0][0].powi(2) / square)
    };
    let settings = "projective_scale = true\nradial_scale = 1.0";
    for seed in 0..20 {
        let child = analytic(Domain::continuous(6), &["value"], move |_, k| {
            vec![value(k)]
        });
        let verify = format!("verify = {{ samples = 1, seed = {seed} }}");
        let message = error(wrap(
            &format!("symmetry = 'so3'\n{settings}\n{verify}"),
            child,
        ));
        for part in [
            "symmetry = \"so3\" with projective_scale",
            "f(λ R K) = f(K)",
        ] {
            assert!(message.contains(part), "no {part:?} in {message}");
        }
    }
    let child = analytic(Domain::continuous(6), &["value"], move |_, k| {
        vec![value(k)]
    });
    error(wrap(&format!("symmetry = 'so3'\n{settings}"), child));
    // The same about an axis, for which k₁ᵧ vanishes on the slice.
    let child = analytic(Domain::continuous(6), &["value"], move |_, k| {
        let square = k.iter().map(|k| dot(*k, *k)).sum::<f64>();
        vec![square.powi(-3) * (1.0 + (square - 1.0).powi(2) * k[0][1].powi(2) / square)]
    });
    let message = error(wrap(&format!("symmetry = 'so2'\n{settings}"), child));
    assert!(message.contains("f(λ R K) = f(K)"), "{message}");
}

/// Every probe is a point of the chart, in the bulk of its coordinates, and every rotation
/// leads away from the slice.
#[test]
fn probes_are_representatives_and_their_rotations_are_not() {
    for settings in ACTIVE {
        for map in SPHERE_MAPS {
            for loops in 1..=4 {
                let settings = format!(
                    "{settings}\nradial_scale = 0.2\nsphere_map = '{map}'\n\
                     verify = {{ samples = 20 }}"
                );
                let quotient = quotient(&settings);
                let child = analytic(Domain::continuous(3 * loops), &["value"], |_, k| {
                    vec![norm(k.as_flattened()).powi(-3 * k.len() as i32)]
                });
                let batches = child.batches.clone();
                wrap(&settings, child).unwrap();
                let batches = batches.lock().unwrap();
                let rotations = usize::from(quotient.group != Group::Trivial);
                let scales = usize::from(quotient.projective);
                let images = rotations + scales + rotations * scales;
                let chart = QuotientMap::new(quotient, loops).unwrap();
                let bulk = if quotient.projective {
                    (0.2, 0.2)
                } else {
                    let radius = |u| chart.radius(u).unwrap().0;
                    (radius(0.2), radius(0.8))
                };
                assert_eq!(batches[0].len(), 20 * (1 + images));
                for probe in batches[0].points().chunks(1 + images) {
                    let base = &probe[0].continuous;
                    let radius = norm(base);
                    assert!(radius > bulk.0 * (1.0 - 1e-14) && radius < bulk.1 * (1.0 + 1e-14));
                    // The distance of the momenta from the slice, and whether it is zero.
                    let distance = |k: &[f64]| {
                        let k = k.as_chunks::<3>().0;
                        match quotient.group {
                            Group::Trivial => 0.0,
                            Group::Axial([e1, e2, _]) => {
                                assert!(dot(base.as_chunks::<3>().0[0], e1) > 0.0);
                                dot(k[0], e2).abs()
                            }
                            Group::Rotations => k[0][0].hypot(k[0][1]),
                        }
                    };
                    assert!(distance(base) <= 1e-15 * radius, "{settings}");
                    if rotations == 1 {
                        let image = &probe[1].continuous;
                        assert!(distance(image) > 1e-9 * radius, "{settings} {image:?}");
                    }
                    if rotations * scales == 1 {
                        // The last image leaves the slice and the sphere.
                        let image = &probe[3].continuous;
                        assert!(distance(image) > 1e-9 * radius, "{settings} {image:?}");
                        assert!((norm(image) / radius - 1.0).abs() > 0.19, "{settings}");
                    }
                }
            }
        }
    }
}

#[test]
fn every_component_and_branch_is_verified() {
    // The second component has a smaller symmetry than the first.
    let components = ["real", "imag"];
    let child = analytic(Domain::continuous(6), &components, |_, k| {
        vec![gaussian_of(k), 1e-3 * k[1][0] * gaussian_of(k)]
    });
    let message = error(wrap("symmetry = 'so3'", child));
    assert!(message.contains("component 'imag'"), "{message}");

    // Only the last of four branches breaks the symmetry. By default every branch is
    // probed, although verify.samples is three.
    let domain = Domain::rectangular_with_cardinalities(3, [2, 2]);
    let child = || {
        analytic(domain.clone(), &["value"], |path, k| {
            let broken = if path == [1, 1] { k[0][0] } else { 0.0 };
            vec![gaussian_of(k) * (1.0 + broken)]
        })
    };
    let message = error(wrap("symmetry = 'so3'", child()));
    assert!(message.contains("discrete path [1, 1]"), "{message}");
    assert!(message.contains("probe 3"), "{message}");
    // Fewer probes need an explicit opt-in, and then miss it.
    wrap(
        "symmetry = 'so3'\nverify = { allow_partial_branches = true }",
        child(),
    )
    .unwrap();
}

#[test]
fn more_branches_than_the_limit_need_an_explicit_choice() {
    let child = |branches: usize| {
        let domain = Domain::rectangular_with_cardinalities(3, [branches]);
        let child = analytic(domain, &["value"], |_, k| vec![gaussian_of(k)]);
        let batches = child.batches.clone();
        (child, batches)
    };
    // The discrete index of every probe, of two points each.
    let probed = |batches: &Arc<Mutex<Vec<Batch>>>| -> Vec<i64> {
        let batches = batches.lock().unwrap();
        let [batch] = &batches[..] else {
            panic!("{} batches", batches.len())
        };
        (batch.points().chunks(2).map(|pair| pair[0].discrete[0])).collect()
    };
    let (exact, batches) = child(64);
    wrap("symmetry = 'so3'", exact).unwrap();
    assert_eq!(probed(&batches), (0..64).collect::<Vec<_>>());

    let (many, batches) = child(65);
    let message = error(wrap("symmetry = 'so3'", many));
    for part in [
        "has 65",
        "verify.max_branches = 64",
        "verify.allow_partial_branches = true",
        "verify.enabled = false",
    ] {
        assert!(message.contains(part), "no {part:?} in {message}");
    }
    assert!(batches.lock().unwrap().is_empty(), "nothing is evaluated");

    for (verify, branches, expected) in [
        ("max_branches = 65", 65, (0..65).collect()),
        ("samples = 5", 2, vec![0, 1, 0, 1, 0]),
        // A few probes are spread over the domain.
        ("allow_partial_branches = true", 90, vec![0, 30, 60]),
        (
            "allow_partial_branches = true, max_branches = 2",
            90,
            vec![0, 45, 0],
        ),
        (
            "allow_partial_branches = true, samples = 4",
            2,
            vec![0, 1, 0, 1],
        ),
    ] {
        let (child, batches) = child(branches);
        wrap(&format!("symmetry = 'so3'\nverify = {{ {verify} }}"), child).unwrap();
        assert_eq!(probed(&batches), expected, "{verify}");
    }
}

/// A Gaussian of width `t0` and a regulator whose radial maximum lies near `t0`, as
/// `h(t)` in the Local Unitarity representation, which vanishes rapidly towards zero.
fn regulated(k: &[[f64; 3]], t0: f64) -> f64 {
    let t = norm(k.as_flattened()) / t0;
    (-t * t - 1.0 / (t * t)).exp()
}

/// With `radial_scale = Q/(4L)`, as the guide recommends, momenta of that size are deep in
/// the tail of a regulator at `Q`. The probes belong where the samples are.
#[test]
fn probes_reach_the_bulk_of_regulated_integrands() {
    for loops in 1..=4 {
        let radial_scale = 1.0 / (4 * loops) as f64;
        let settings = format!("symmetry = 'so3'\nradial_scale = {radial_scale}");
        let child = |anisotropy: f64| {
            analytic(Domain::continuous(3 * loops), &["value"], move |_, k| {
                let radius = norm(k.as_flattened());
                vec![regulated(k, 1.0) * (1.0 + anisotropy * (k[0][2] / radius).powi(2))]
            })
        };
        let symmetric = child(0.0);
        let batches = symmetric.batches.clone();
        wrap(&settings, symmetric).unwrap();
        let chart = QuotientMap::new(quotient(&settings), loops).unwrap();
        let radius = |u: f64| chart.radius(u).unwrap().0;
        // Half of the uniform samples are below 4.3 L s, which is about Q here.
        assert!((radius(0.5) - 1.0).abs() < 0.1);
        for point in batches.lock().unwrap()[0].points() {
            let length = norm(&point.continuous);
            assert!(
                (radius(0.19)..radius(0.81)).contains(&length),
                "{loops} {length}"
            );
            assert!(regulated(point.continuous.as_chunks().0, 1.0) > 1e-12);
        }
        // At the former radius the whole probe would be negligible.
        assert!(regulated(&[[radial_scale, 0.0, 0.0]], 1.0) < 1e-6);
        let message = error(wrap(&settings, child(1e-5)));
        assert!(message.contains("violates symmetry"), "{message}");
    }
}

#[test]
fn the_check_does_not_depend_on_the_size_of_the_integrand() {
    let projective = "symmetry = 'so3'\nprojective_scale = true";
    for size in [1e-250, 1e-18, 1.0, 1e200] {
        let child = |broken: bool| {
            analytic(Domain::continuous(6), &["value"], move |_, k| {
                let radius = norm(k.as_flattened());
                let angle = if broken { k[1][2] / radius } else { 0.0 };
                vec![size * radius.powi(-6) * (1.0 + 1e-3 * angle)]
            })
        };
        wrap(projective, child(false)).unwrap();
        let message = error(wrap(projective, child(true)));
        assert!(message.contains("violates symmetry"), "{size}: {message}");
    }
}

#[test]
fn rounding_of_a_complex_part_is_relative_to_the_modulus() {
    // Noise of the size of rounding, in a component that vanishes analytically.
    let named = |names: &[&'static str], noise: f64, size: f64| {
        analytic(Domain::continuous(6), names, move |_, k| {
            let radius = norm(k.as_flattened());
            let value = size * radius.powi(-6);
            vec![value, noise * value * k[0][0] / radius]
        })
    };
    let complex = |noise, size| named(&["real", "imag"], noise, size).complex();
    let settings = "symmetry = 'so3'\nprojective_scale = true";
    for size in [1e-18, 1.0] {
        wrap(settings, complex(1e-16, size)).unwrap();
        let swapped = analytic(Domain::continuous(6), &["imag", "real"], move |_, k| {
            let radius = norm(k.as_flattened());
            vec![
                1e-16 * size * k[0][0] / radius.powi(7),
                size * radius.powi(-6),
            ]
        });
        wrap(settings, swapped.complex()).unwrap();
        let message = error(wrap(settings, complex(1e-6, size)));
        assert!(message.contains("component 'imag'"), "{message}");
        // Components that are not parts of one number have their own scale, whatever they
        // are called.
        for names in [
            ["value", "other"],
            ["real", "other"],
            ["value", "imag"],
            ["real", "imag"],
        ] {
            let message = error(wrap(settings, named(&names, 1e-16, size)));
            assert!(
                message.contains(&format!("component '{}'", names[1])),
                "{message}"
            );
        }
    }
}

/// A projection that selects a component leaves `real` and `imag` independent.
#[test]
fn a_selected_component_is_not_a_part_of_a_complex_number() {
    let settings = "symmetry = 'so3'\nprojective_scale = true\nradial_scale = 1.0";
    let child = |projection| Analytic {
        projection,
        ..analytic(Domain::continuous(3), &["real", "imag"], |_, k| {
            let radius = norm(&k[0]);
            vec![1e12 / radius.powi(3), k[0][0] * k[0][0] / radius.powi(5)]
        })
    };
    let selected = ObservableTrainingProjection::Component("imag".into());
    for projection in [None, Some(selected)] {
        let child = child(projection);
        assert!(!child.has_complex_output());
        let message = error(wrap(settings, child));
        assert!(
            message.contains("component 'imag' of the child violates symmetry"),
            "{message}"
        );
    }
    // As parts of one number, the deviation is below the relative tolerance.
    for projection in [
        ObservableTrainingProjection::Real,
        ObservableTrainingProjection::Imag,
        ObservableTrainingProjection::Abs,
        ObservableTrainingProjection::AbsSq,
    ] {
        let child = child(Some(projection));
        assert!(child.has_complex_output());
        wrap(settings, child).unwrap();
    }
}

#[test]
fn absolute_tolerances_that_hide_deviations_are_rejected() {
    // The largest probed value is that at the smallest radius.
    let child = |second: f64| {
        let child = analytic(Domain::continuous(3), &["first", "second"], move |_, k| {
            let value = 1.0 / dot(k[0], k[0]);
            vec![value, second * value]
        });
        let batches = child.batches.clone();
        (child, batches)
    };
    let (reference, batches) = child(1.0);
    wrap("symmetry = 'so3'", reference).unwrap();
    let peak = (batches.lock().unwrap()[0].points().iter())
        .map(|point| norm(&point.continuous).powi(-2))
        .fold(0.0, f64::max);
    let settings = |atol: f64| format!("symmetry = 'so3'\nverify = {{ atol = {atol:e} }}");
    wrap(&settings(0.99e-3 * peak), child(1.0).0).unwrap();
    for atol in [1.01e-3 * peak, 1.0, 1e10] {
        let message = error(wrap(&settings(atol), child(1.0).0));
        assert!(message.contains("verify.atol"), "{message}");
        assert!(message.contains("component 'first'"), "{message}");
    }
    // Every component has its own scale, and one that vanishes has none.
    let message = error(wrap(&settings(0.5e-3 * peak), child(0.1).0));
    assert!(message.contains("component 'second'"), "{message}");
    wrap(&settings(0.5e-3 * peak), child(0.0).0).unwrap();
}

#[test]
fn a_child_that_vanishes_at_every_probe_is_not_verified() {
    let child = |cutoff: f64| {
        analytic(
            Domain::rectangular_with_cardinalities(3, [2]),
            &["real", "imag"],
            move |path, k| {
                let inside = path == [0] && norm(&k[0]) < cutoff;
                vec![if inside { 1.0 } else { 0.0 }, 0.0]
            },
        )
    };
    let message = error(wrap("symmetry = 'so3'", child(0.0)));
    for part in [
        "zero at every probe",
        "radial_scale",
        "verify.seed",
        "verify.allow_zero_probes = true",
        "verify.enabled = false",
    ] {
        assert!(message.contains(part), "no {part:?} in {message}");
    }
    wrap(
        "symmetry = 'so3'\nverify = { allow_zero_probes = true }",
        child(0.0),
    )
    .unwrap();
    // A nonzero value on one branch says nothing about the other.
    let message = error(wrap("symmetry = 'so3'", child(f64::INFINITY)));
    assert!(message.contains("discrete path [1]"), "{message}");
    assert!(!message.contains("discrete path [0]"), "{message}");
}

/// The second branch is odd under reflections and supported at small momenta only, which no
/// probe reaches. Its zeros agree, and the nonzero first branch must not hide that.
#[test]
fn a_branch_that_vanishes_at_every_probe_is_not_verified() {
    let child = || {
        let domain = Domain::rectangular_with_cardinalities(3, [2]);
        analytic(domain, &["value"], |path, k| {
            let radius = norm(&k[0]);
            vec![match path {
                [0] => gaussian_of(k),
                _ if radius < 1.0 => k[0][2] / radius,
                _ => 0.0,
            }]
        })
    };
    let message = error(wrap("symmetry = 'so3'", child()));
    assert!(
        message.contains("every component is zero at every probe on discrete path [1]"),
        "{message}"
    );
    assert!(!message.contains("discrete path [0]"), "{message}");
    wrap(
        "symmetry = 'so3'\nverify = { allow_zero_probes = true }",
        child(),
    )
    .unwrap();
    // Probes that reach it show the violation.
    let message = error(wrap("symmetry = 'so3'\nradial_scale = 0.2", child()));
    assert!(message.contains("violates symmetry"), "{message}");

    // Many such branches are summarized.
    let domain = Domain::rectangular_with_cardinalities(3, [30]);
    let child = analytic(domain, &["value"], |path, k| {
        vec![if path == [3] { gaussian_of(k) } else { 0.0 }]
    });
    let message = error(wrap("symmetry = 'so3'", child));
    assert!(message.contains("path [8]; and 21 more"), "{message}");
}

/// `inf <= inf` holds, so a product beyond the range of numbers once passed every test.
#[test]
fn images_that_overflow_or_underflow_are_rejected() {
    let constant =
        |value: f64| analytic(Domain::continuous(6), &["value"], move |_, _| vec![value]);
    let mut unrepresentable = 0;
    for seed in 0..16 {
        let settings =
            format!("projective_scale = true\nverify = {{ samples = 1, seed = {seed} }}");
        // λ^6 exceeds two for λ > 1, and the image is smaller than f(K) for λ < 1.
        let message = error(wrap(&settings, constant(1e308)));
        if message.contains("image = inf") {
            assert!(message.contains("is not representable"), "{message}");
            unrepresentable += 1;
        } else {
            assert!(message.contains("violates projective_scale"), "{message}");
        }
    }
    assert!((1..16).contains(&unrepresentable), "{unrepresentable}");

    // The complex modulus and the difference can overflow on their own.
    let child = analytic(Domain::continuous(6), &["real", "imag"], |_, _| {
        vec![1.5e308; 2]
    });
    let message = error(wrap("symmetry = 'so3'", child.complex()));
    assert!(message.contains("is not representable"), "{message}");
    let child = analytic(Domain::continuous(3), &["value"], |_, k| {
        vec![1.5e308 * k[0][2].signum()]
    });
    let message = error(wrap("symmetry = 'so3'\nverify = { samples = 16 }", child));
    assert!(message.contains("is not representable"), "{message}");

    // A product that is lost would equal a value of zero.
    for seed in 0..16 {
        let child = analytic(Domain::continuous(150), &["value"], |_, k| {
            let radius = norm(k.as_flattened());
            // Nonzero only at images with a small factor λ^150.
            vec![if radius < 0.9 { f64::from_bits(1) } else { 0.0 }]
        });
        let settings = format!(
            "projective_scale = true\n\
             verify = {{ samples = 1, seed = {seed}, allow_zero_probes = true }}"
        );
        if let Err(err) = wrap(&settings, child) {
            unrepresentable += 1;
            assert!(err.to_string().contains("is not representable"), "{err}");
        }
    }
    assert!(unrepresentable > 2, "{unrepresentable}");
}

/// The modulus of a complex number is the scale of its deviations, but must not hide that
/// one part of the image is lost.
#[test]
fn an_image_lost_in_one_part_of_a_complex_number_is_rejected() {
    let child = || {
        analytic(Domain::continuous(6), &["real", "imag"], |_, k| {
            vec![norm(k.as_flattened()).powi(-6), f64::from_bits(1)]
        })
        .complex()
    };
    let (mut lost, mut kept) = (0, 0);
    for seed in 0..16 {
        let settings =
            format!("projective_scale = true\nverify = {{ samples = 1, seed = {seed} }}");
        // λ^6 is below one half for the scale factors below one, such as 0.6.
        match wrap(&settings, child()) {
            Ok(_) => kept += 1,
            Err(err) => {
                let message = err.to_string();
                assert!(message.contains("component 'imag'"), "{message}");
                assert!(message.contains("underflows to zero"), "{message}");
                assert!(message.contains("for λ = 0."), "{message}");
                lost += 1;
            }
        }
    }
    assert!(lost > 0 && kept > 0, "{lost} {kept}");
}

#[test]
fn an_infinite_tolerance_is_rejected() {
    // The child is not symmetric, but any difference is below an infinite tolerance.
    let child = || {
        analytic(Domain::continuous(3), &["value"], |_, k| {
            vec![1e100 * k[0][2]]
        })
    };
    let settings = "symmetry = 'so3'\nverify = { rtol = 1e250 }";
    let message = error(wrap(settings, child()));
    assert!(
        message.contains("tolerance") && message.contains("not representable"),
        "{message}"
    );
}

#[test]
fn reflections_are_not_assumed() {
    let child = analytic(Domain::continuous(9), &["value"], |_, k| {
        vec![gaussian_of(k) * dot(k[0], cross(k[1], k[2]))]
    });
    wrap("symmetry = 'so3'", child).unwrap();
}

/// Reports one unreliable value without returning a nonfinite one.
struct Unstable;

impl Evaluator for Unstable {
    fn descriptor(&self) -> EvaluatorDescriptor {
        EvaluatorDescriptor {
            diagnostics: true,
            ..EvaluatorDescriptor::values(Domain::continuous(3), ["value"])
        }
    }

    fn evaluate(
        &mut self,
        batch: &Batch,
        request: &EvaluationRequest,
        emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        assert!(request.diagnostics, "the check must ask for diagnostics");
        for index in 0..batch.len() {
            let mut sample = SampleOutput::values(vec![0.0]);
            sample.diagnostics = Some(gammaboard_process::SampleDiagnostics {
                count_total: 1,
                count_nan_or_unstable: i64::from(index == 1),
                ..Default::default()
            });
            emit(sample)?;
        }
        Ok(())
    }
}

#[test]
fn unreliable_probes_are_rejected() {
    let message = error(wrap("symmetry = 'so3'", Unstable));
    assert!(message.contains("nonfinite or unstable"), "{message}");
    let child = analytic(Domain::continuous(3), &["value"], |_, _| vec![f64::NAN]);
    let message = error(wrap("symmetry = 'so3'", child));
    assert!(
        message.contains("could not evaluate the child"),
        "{message}"
    );
}

#[test]
fn probes_are_reproducible_and_cover_branches_evenly() {
    let domain = Domain::discrete(
        Some("graph".into()),
        [
            DomainBranch::new(3, Domain::rectangular_with_cardinalities(3, [2, 3])),
            DomainBranch::new(7, Domain::continuous(6)),
        ],
    );
    assert_eq!(leaf_count(&domain), 7);
    let all = representative_leaves(&domain, 20);
    let mut expected: Vec<_> = (0..6).map(|i| (vec![3, i / 3, i % 3], 3)).collect();
    expected.push((vec![7], 6));
    assert_eq!(all, expected);
    assert_eq!(
        representative_leaves(&domain, 3),
        [(vec![3, 0, 0], 3), (vec![3, 0, 2], 3), (vec![3, 1, 1], 3)]
    );
    // Far more leaves than could be listed.
    let huge = Domain::rectangular_with_cardinalities(3, vec![1000; 30]);
    assert_eq!(representative_leaves(&huge, 3).len(), 3);

    let settings = "symmetry = 'so3'\nradial_scale = 0.3";
    let batches = |seed: u64| {
        let child = analytic(domain.clone(), &["value"], |_, k| vec![gaussian_of(k)]);
        let recorded = child.batches.clone();
        let settings = format!("{settings}\nverify = {{ samples = 9, seed = {seed} }}");
        wrap(&settings, child).unwrap();
        let batches = recorded.lock().unwrap().clone();
        assert_eq!(batches.len(), 1, "the check is one batched evaluation");
        batches.into_iter().next().unwrap()
    };
    let batch = batches(5);
    assert_eq!(batch.len(), 18);
    assert_eq!(batch, batches(5));
    assert_ne!(batch, batches(6));
    for pair in batch.points().chunks(2) {
        assert_eq!(pair[0].discrete, pair[1].discrete);
        let (before, after) = (norm(&pair[0].continuous), norm(&pair[1].continuous));
        assert!((before / after - 1.0).abs() < 1e-14);
        let chart = QuotientMap::new(quotient(settings), pair[0].continuous.len() / 3).unwrap();
        let radius = |u: f64| chart.radius(u).unwrap().0;
        assert!((radius(0.2)..radius(0.8)).contains(&before));
        assert!(pair.iter().all(|point| point.total_weight() == 1.0));
    }
    // Every radius is on the sphere if the scale is divided out.
    let child = analytic(Domain::continuous(3), &["value"], |_, k| {
        vec![norm(&k[0]).powi(-3)]
    });
    let recorded = child.batches.clone();
    wrap("projective_scale = true\nradial_scale = 2.0", child).unwrap();
    for pair in recorded.lock().unwrap()[0].points().chunks(2) {
        assert!((norm(&pair[0].continuous) / 2.0 - 1.0).abs() < 1e-14);
    }
}

/// A library that is loaded with the child may switch the thread to flush-to-zero. The
/// check must see the arithmetic of the later evaluations, not that of the build.
#[cfg(target_arch = "x86_64")]
#[test]
fn the_check_runs_in_the_restored_floating_point_environment() {
    use crate::evaluation::evaluator::build_and_verify;
    use crate::utils::float_env::{
        FpControl,
        tests::{load_fast_math_library, on_default_thread},
    };
    let flushed = |control: FpControl| control.flush_to_zero() || control.denormals_are_zero();
    let params = params("symmetry = 'so3'");
    let seen = Arc::new(Mutex::new(Vec::new()));
    // Vanishes if the subnormal intermediate result is flushed to zero.
    let child = |recorded: Arc<Mutex<Vec<FpControl>>>| {
        analytic(Domain::continuous(3), &["value"], move |_, k| {
            recorded.lock().unwrap().push(FpControl::current().unwrap());
            let subnormal = std::hint::black_box(1e-155) * std::hint::black_box(1e-155);
            vec![subnormal * 1e300 * power_law(k)]
        })
    };
    let unverified = |recorded| {
        load_fast_math_library();
        SymmetryQuotientEvaluator::unverified(
            params.quotient(),
            params.verify(),
            Box::new(child(recorded)),
        )
    };
    on_default_thread(|| {
        // Such a build flushes the whole integrand, so that there is nothing to compare.
        let message = unverified(Arc::default())
            .unwrap()
            .verify_startup()
            .unwrap_err()
            .to_string();
        assert!(message.contains("zero at every probe"), "{message}");
    });
    on_default_thread(|| {
        let (built, report) =
            build_and_verify(|| Ok(Box::new(unverified(seen.clone())?)), |_| vec![]);
        built.unwrap();
        let change = report.float_environment_change.unwrap();
        assert!(flushed(change.after) && !flushed(change.before));
        let seen = seen.lock().unwrap();
        assert_eq!(*seen, [FpControl::IEEE_DEFAULT; 6]);
        assert_eq!(FpControl::current(), Some(FpControl::IEEE_DEFAULT));
    });
    // The same through a configuration.
    on_default_thread(|| {
        let config: EvaluatorConfig = toml::from_str(
            "kind = 'symmetry_quotient'\nsymmetry = 'so3'\n\
             child = { kind = 'unit', continuous_dims = 3, emulate_fast_math_library = true }",
        )
        .unwrap();
        let (built, report) = config.build_with_report();
        built.unwrap();
        assert!(flushed(report.float_environment_change.unwrap().after));
        assert_eq!(FpControl::current(), Some(FpControl::IEEE_DEFAULT));
    });
    // A check that changes the environment itself is reported, and undone.
    on_default_thread(|| {
        let loading = analytic(Domain::continuous(3), &["value"], |_, k| {
            load_fast_math_library();
            vec![power_law(k)]
        });
        let build = || {
            let evaluator = SymmetryQuotientEvaluator::unverified(
                params.quotient(),
                params.verify(),
                Box::new(loading),
            )?;
            Ok(Box::new(evaluator) as Box<dyn Evaluator>)
        };
        let (built, report) = build_and_verify(build, |_| vec![]);
        built.unwrap();
        assert!(flushed(report.float_environment_change.unwrap().after));
        assert_eq!(FpControl::current(), Some(FpControl::IEEE_DEFAULT));
    });
}

#[test]
fn nothing_is_evaluated_before_the_check_has_passed() {
    let params = params("symmetry = 'so3'");
    let batch = Batch::new(vec![Point::new(vec![0.5; 3], vec![], 1.0)]);
    for broken in [0.0, 1.0] {
        let child = analytic(Domain::continuous(6), &["value"], move |_, k| {
            vec![power_law(k) * (2.0 + broken * k[0][2] / norm(&k[0]))]
        });
        let mut evaluator = SymmetryQuotientEvaluator::unverified(
            params.quotient(),
            params.verify(),
            Box::new(child),
        )
        .unwrap();
        let mut evaluate = || evaluator.eval_values(&batch, &["value".into()]);
        assert!(
            evaluate()
                .unwrap_err()
                .to_string()
                .contains("startup check")
        );
        let verified = evaluator.verify_startup();
        assert_eq!(verified.is_ok(), broken == 0.0);
        let evaluated = evaluator.eval_values(&batch, &["value".into()]);
        assert_eq!(evaluated.is_ok(), broken == 0.0);
    }
}

#[test]
fn random_rotations_are_proper_and_nontrivial() {
    let mut rng = Xoshiro256PlusPlus::seed_from_u64(3);
    for _ in 0..200 {
        let (axis, angle) = random_rotation(&mut rng);
        assert!((0.9..2.75).contains(&angle));
        let basis = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        let image = rotate(&basis, axis, angle);
        let [a, b, c] = *image.as_chunks::<3>().0 else {
            panic!()
        };
        assert!((dot(a, cross(b, c)) - 1.0).abs() < 1e-14);
        assert!(dot(a, b).abs().max(dot(a, a) - 1.0) < 1e-14);
        // The trace of a rotation is 1 + 2 cos(angle).
        assert!((a[0] + b[1] + c[2] - 1.0 - 2.0 * angle.cos()).abs() < 1e-14);
    }
}

// Evaluation through the host.

#[test]
fn an_inactive_quotient_passes_everything_through_unchanged() {
    // The child's domain needs no momenta, and nothing is probed at startup.
    let child = analytic(
        Domain::rectangular_with_cardinalities(4, [3]),
        &["a", "b"],
        |path, k| vec![k[0][0] + path[0] as f64, f64::EPSILON * k[0][1]],
    );
    let recorded = child.batches.clone();
    let domain = child.domain.clone();
    let mut evaluator = wrap("symmetry = 'none'\nprojective_scale = false", child).unwrap();
    assert_eq!(evaluator.domain(), domain);
    assert!(recorded.lock().unwrap().is_empty());
    let mut point = Point::new(vec![0.1, 0.7, 0.3, 1.0 / 3.0], vec![2], 1.7);
    point.add_weight_factor("transform", 0.3);
    let batch = Batch::new(vec![point]);
    let values = evaluator
        .eval_values(&batch, &["b".into(), "a".into()])
        .unwrap();
    assert_eq!(values, [f64::EPSILON * 0.7, 2.1]);
    assert_eq!(*recorded.lock().unwrap(), [batch]);

    #[cfg(feature = "symbolica")]
    {
        let child = "kind = 'unit'\ncontinuous_dims = 4\nvalue_coordinate = 1\n\
                     observables = { histograms = 2, bins = 5, vary_weights = true }";
        let wrapped = format!("kind = 'symmetry_quotient'\n[child]\n{child}");
        let outputs = |card: &str| {
            let config: EvaluatorConfig = toml::from_str(card).unwrap();
            let mut evaluator = config.build().unwrap();
            let batch = draw(
                &sampling(json!({"kind": "naive_monte_carlo", "seed": 4})),
                &evaluator.domain(),
                64,
            );
            let mut rows = Vec::new();
            evaluator
                .eval_samples(&batch, &["value".into(), "real".into()], &mut |sample| {
                    rows.push(serde_json::to_string(&sample).unwrap());
                    Ok(())
                })
                .unwrap();
            (
                config.resolve_domain().unwrap(),
                evaluator.descriptor(),
                rows,
            )
        };
        assert_eq!(outputs(child), outputs(&wrapped));
    }
}

/// Channels of one and two momenta, with a nested cardinality axis.
fn channels() -> (Analytic, f64) {
    let domain = Domain::discrete(
        Some("channel".into()),
        [
            DomainBranch::new(2, Domain::continuous(3)),
            DomainBranch::new(
                5,
                Domain::discrete(
                    Some("orientation".into()),
                    [
                        DomainBranch::new(0, Domain::rectangular_with_cardinalities(6, [2])),
                        DomainBranch::new(4, Domain::continuous(9)),
                    ],
                ),
            ),
        ],
    );
    let weight = |path: &[i64]| match path {
        [2] => 1.0,
        [5, 0, i] => 0.1 * (1 + i) as f64,
        [5, 4] => 0.02,
        _ => panic!("unknown path {path:?}"),
    };
    let integrand = move |path: &[i64], k: &[[f64; 3]]| vec![weight(path) * gaussian_of(k)];
    let exact = PI.powf(1.5) + 0.3 * PI.powi(3) + 0.02 * PI.powf(4.5);
    (analytic(domain, &["value"], integrand), exact)
}

#[test]
fn discrete_branches_are_kept_and_may_differ_in_momenta() {
    let (child, exact) = channels();
    let domain = child.domain.clone();
    // At a scale of one the Gaussian of three momenta underflows at some of the probes.
    let mut evaluator = wrap("symmetry = 'so3'\nradial_scale = 0.3", child).unwrap();
    let Domain::Discrete {
        axis_label,
        axis_role,
        branches,
    } = evaluator.domain()
    else {
        panic!()
    };
    assert_eq!(axis_label.as_deref(), Some("channel"));
    assert_eq!(axis_role, DiscreteAxisRole::Integrand);
    assert_eq!(branches[0], DomainBranch::new(2, Domain::continuous(1)));
    assert_eq!(
        branches[1],
        DomainBranch::new(
            5,
            Domain::discrete(
                Some("orientation".into()),
                [
                    DomainBranch::new(0, Domain::rectangular_with_cardinalities(3, [2])),
                    DomainBranch::new(4, Domain::continuous(6)),
                ]
            )
        )
    );
    for settings in ACTIVE {
        let quotient = quotient(settings);
        let reduced = quotient.reduced_domain(&domain).unwrap();
        assert_eq!(
            quotient.child_domain(&reduced).unwrap(),
            domain,
            "{settings}"
        );
    }
    let estimates = naive(&mut evaluator, 40_000, 5);
    assert_unbiased("channels", &estimates, &[exact], 0.05);

    for (path, u, message) in [
        (vec![9], vec![0.5], "sample 0"),
        (vec![2], vec![0.5; 3], "expects 1 continuous"),
        (vec![5, 4], vec![1.0, 0.5, 0.5, 0.5, 0.5, 0.5], "boundary"),
        (vec![2], vec![f64::NAN], "outside the unit interval"),
    ] {
        let batch = Batch::new(vec![Point::new(u, path, 1.0)]);
        let error = evaluator
            .eval_values(&batch, &["value".into()])
            .unwrap_err()
            .to_string();
        assert!(error.contains(message), "{error}");
    }
}

#[test]
fn invalid_domains_are_rejected() {
    let so3 = quotient("symmetry = 'so3'");
    for domain in [
        Domain::continuous(0),
        Domain::continuous(4),
        Domain::discrete(
            None,
            [
                DomainBranch::new(0, Domain::continuous(6)),
                DomainBranch::new(1, Domain::continuous(7)),
            ],
        ),
    ] {
        let error = so3.reduced_domain(&domain).unwrap_err().to_string();
        assert!(error.contains("3L continuous coordinates"), "{error}");
    }
    for (settings, dims) in [("symmetry = 'so3'", 2), ("symmetry = 'so2'", 3)] {
        assert!(
            quotient(settings)
                .child_domain(&Domain::continuous(dims))
                .is_err()
        );
    }
    let strata = Domain::strata(vec![2])
        .with_integrand(&Domain::continuous(6))
        .unwrap();
    for settings in ["", "symmetry = 'so3'"] {
        let error = quotient(settings)
            .reduced_domain(&strata)
            .unwrap_err()
            .to_string();
        assert!(error.contains("stratum"), "{error}");
    }
    let huge = quotient("symmetry = 'so3'\nradial_scale = 1e60");
    huge.reduced_domain(&Domain::continuous(3)).unwrap();
    let error = huge
        .reduced_domain(&Domain::continuous(6))
        .unwrap_err()
        .to_string();
    assert!(error.contains("not representable"), "{error}");
}

/// Invariant under rotations, with tails whose squares stay in the range of numbers.
fn power_law(k: &[[f64; 3]]) -> f64 {
    (1.0 + k.iter().map(|k| dot(*k, *k)).sum::<f64>()).powi(-4)
}

/// A child with every output channel. Its histogram receives the value, in a sparse
/// weighted contribution or an unweighted snapshot.
struct Instrumented {
    value: fn(&[[f64; 3]]) -> f64,
    jacobian: Option<f64>,
    weights: Arc<Mutex<Vec<f64>>>,
    domain: Domain,
    #[cfg(feature = "symbolica")]
    histogram: Option<Histogram>,
}

/// The filled bins at some momenta, sorted, with their share of the value.
#[cfg(feature = "symbolica")]
type Fill = fn(&[[f64; 3]]) -> Vec<(usize, f64)>;

#[cfg(feature = "symbolica")]
#[derive(Clone)]
struct Histogram {
    definition: crate::evaluation::observables::ObservableBundleDefinition,
    sparse: bool,
    fill: Fill,
    /// The first discrete index with entries, if not all have some.
    branch: Option<i64>,
    nonfinite_entries: usize,
    /// Applied to every snapshot, which keeps its definition.
    edit: fn(&mut crate::evaluation::observables::ObservableSnapshotBundle),
}

/// One observable `h`.
#[cfg(feature = "symbolica")]
fn histogram(settings: JsonValue, sparse: bool, fill: Fill) -> Histogram {
    use crate::evaluation::observables::ObservableBundleDefinition;
    let settings = json!({
        "quantities": {
            "x": {"type": "particle", "pdgs": [1], "quantity": "Px"},
            "id": {"type": "graph_id"},
        },
        "observables": {"h": settings}
    });
    Histogram {
        definition: ObservableBundleDefinition::new(&serde_json::from_value(settings).unwrap())
            .unwrap(),
        sparse,
        fill,
        branch: None,
        nonfinite_entries: 0,
        edit: |_| (),
    }
}

fn instrumented(jacobian: Option<f64>) -> Instrumented {
    Instrumented {
        value: power_law,
        jacobian,
        weights: Arc::default(),
        domain: Domain::continuous(6),
        #[cfg(feature = "symbolica")]
        histogram: None,
    }
}

impl Evaluator for Instrumented {
    fn descriptor(&self) -> EvaluatorDescriptor {
        EvaluatorDescriptor {
            details: true,
            diagnostics: true,
            #[cfg(feature = "symbolica")]
            observables: self.histogram.is_some(),
            ..EvaluatorDescriptor::complex(self.domain.clone(), ObservableTrainingProjection::AbsSq)
        }
    }

    fn metadata(&self) -> JsonValue {
        json!({"name": "instrumented"})
    }

    fn evaluate(
        &mut self,
        batch: &Batch,
        request: &EvaluationRequest,
        emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        for point in batch.points() {
            let momenta = point.continuous.as_chunks().0;
            let value = (self.value)(momenta);
            self.weights.lock().unwrap().push(point.total_weight());
            let mut sample = SampleOutput::values(
                (request.components.iter())
                    .map(|name| if name == "real" { value } else { -2.0 * value })
                    .collect(),
            );
            sample.evaluation = request.details.then(|| SampleEvaluation {
                integrand_value_re: value / self.jacobian.unwrap_or(1.0),
                integrand_value_im: -2.0 * value / self.jacobian.unwrap_or(1.0),
                parameterization_jacobian: self.jacobian,
            });
            sample.diagnostics = request.diagnostics.then(Default::default);
            #[cfg(feature = "symbolica")]
            if let (true, Some(histogram)) = (request.observables, &self.histogram) {
                use crate::evaluation::observables::*;
                let weight = if histogram.sparse {
                    point.total_weight()
                } else {
                    1.0
                };
                let fills = match histogram.branch {
                    Some(branch) if point.discrete[0] != branch => vec![],
                    _ => (histogram.fill)(momenta),
                };
                let bins = (fills.iter())
                    .map(|&(index, share)| BinContribution {
                        index,
                        weight: value * share * weight,
                        entry_count: 1,
                        mitigated_fill_count: 0,
                    })
                    .collect();
                let bin_count = histogram.definition.histograms().next().unwrap().1.n_bins;
                let contribution = ObservableSample::new(
                    &histogram.definition,
                    vec![HistogramSample {
                        observable_index: 0,
                        bins,
                        statistics: HistogramStatisticsSnapshot {
                            in_range_entry_count: (fills.iter())
                                .filter(|(index, _)| *index < bin_count)
                                .count(),
                            nan_value_count: histogram.nonfinite_entries,
                            ..Default::default()
                        },
                    }],
                )
                .unwrap();
                if histogram.sparse {
                    sample.observable_sample = Some(SampleContribution {
                        definition: histogram.definition.clone(),
                        sample: contribution,
                    });
                } else {
                    let mut receiver = histogram.definition.accumulator();
                    receiver.accumulate_sample(&contribution).unwrap();
                    let mut bundle = receiver.snapshot_bundle();
                    for histogram in bundle.histograms.values_mut() {
                        // Largest bin first, where the definition asks for it.
                        if let Some(ordering) = histogram.discrete_ordering {
                            histogram.change_bin_ordering(ordering).unwrap();
                        }
                    }
                    (histogram.edit)(&mut bundle);
                    sample.observables = Some(bundle);
                }
            }
            emit(sample)?;
        }
        Ok(())
    }
}

#[test]
fn outputs_and_child_weights_carry_the_density_once() {
    let settings = "symmetry = 'so3'\nsphere_map = 'smooth_angles'";
    let u = vec![0.4, 0.3, 0.6];
    let (momenta, jacobian) = QuotientMap::new(quotient(settings), 2)
        .unwrap()
        .map(&u)
        .unwrap();
    let value = power_law(momenta.as_chunks().0);
    for child_jacobian in [None, Some(0.25)] {
        let child = instrumented(child_jacobian);
        let weights = child.weights.clone();
        let mut evaluator = wrap(settings, child).unwrap();
        assert_eq!(
            evaluator.metadata()["child"],
            json!({"name": "instrumented"})
        );
        assert_eq!(evaluator.metadata()["kind"], "symmetry_quotient");
        // Probes carry a finite, positive weight as well.
        assert_eq!(*weights.lock().unwrap(), [1.0; 6]);
        weights.lock().unwrap().clear();
        let batch = Batch::new(vec![Point::new(u.clone(), vec![], 3.0)]);
        let mut rows = Vec::new();
        evaluator
            .eval_samples(
                &batch,
                &["imag".into(), "real".into(), "value".into()],
                &mut |sample| {
                    rows.push(sample);
                    Ok(())
                },
            )
            .unwrap();
        let [sample] = &rows[..] else {
            panic!("one row")
        };
        // The host projects the rescaled components, so |f J|² and not |f|² J.
        let (re, im) = (value * jacobian, -2.0 * value * jacobian);
        assert_eq!(sample.values, [im, re, re * re + im * im]);
        let detail = sample.evaluation.unwrap();
        let density = child_jacobian.unwrap_or(1.0) * jacobian;
        assert_eq!(detail.parameterization_jacobian, Some(density));
        assert!((detail.integrand_value_re * density / re - 1.0).abs() < 1e-15);
        assert_eq!(sample.diagnostics, Some(Default::default()));
        assert_eq!(*weights.lock().unwrap(), [3.0 * jacobian]);
    }
}

#[test]
fn unrepresentable_weights_and_values_fail() {
    let child = || analytic(Domain::continuous(3), &["value"], |_, _| vec![1e300]);
    let settings = "symmetry = 'so3'\nradial_scale = 1e10\nverify = { enabled = false }";
    let mut evaluator = wrap(settings, child()).unwrap();
    for (weight, message) in [
        (1e300, "not representable"),
        (f64::INFINITY, "not representable"),
        (1.0, "overflows"),
    ] {
        let batch = Batch::new(vec![Point::new(vec![0.5], vec![], weight)]);
        let error = evaluator
            .eval_values(&batch, &["value".into()])
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(message) && error.contains("sample 0"),
            "{error}"
        );
    }
    let mut evaluator = wrap(
        "symmetry = 'so3'\nradial_scale = 1e-10\nverify = { enabled = false }",
        child(),
    )
    .unwrap();
    for (weight, accepted) in [(1e-300, false), (0.0, true)] {
        let batch = Batch::new(vec![Point::new(vec![0.5], vec![], weight)]);
        let result = evaluator.eval_values(&batch, &["value".into()]);
        assert_eq!(result.is_ok(), accepted, "{weight}");
    }
}

/// A product `f J` that is lost to underflow is an error. Its observable contribution
/// `f J W` may be of ordinary size, and would survive without the value.
#[test]
fn values_lost_to_underflow_fail() {
    let constant =
        |value: f64| analytic(Domain::continuous(3), &["value"], move |_, _| vec![value]);
    let settings = "symmetry = 'so3'\nprojective_scale = true\nradial_scale = 1e-100\n\
                    verify = { enabled = false }";
    let batch = Batch::new(vec![Point::new(vec![], vec![], 1e300)]);
    let mut evaluator = wrap(settings, constant(1e-30)).unwrap();
    let error = evaluator
        .eval_values(&batch, &["value".into()])
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("sample 0") && error.contains("underflows"),
        "{error}"
    );
    // Nothing is lost with a value of zero, or one of ordinary size.
    for value in [0.0, 1.0] {
        let mut evaluator = wrap(settings, constant(value)).unwrap();
        let result = evaluator.eval_values(&batch, &["value".into()]).unwrap();
        assert_eq!(result[0] != 0.0, value != 0.0);
    }

    // The same for the density that details report.
    let mut sample = SampleOutput::values(vec![0.0]);
    sample.evaluation = Some(SampleEvaluation {
        integrand_value_re: 0.0,
        integrand_value_im: 0.0,
        parameterization_jacobian: Some(1e-30),
    });
    let error = apply_jacobian(&mut sample, 1e-300).unwrap_err().to_string();
    assert!(
        error.contains("parameterization Jacobian") && error.contains("underflows"),
        "{error}"
    );
    apply_jacobian(&mut sample, 1e-200).unwrap();
    let density = sample.evaluation.unwrap().parameterization_jacobian;
    assert!((density.unwrap() / 1e-230 - 1.0).abs() < 1e-15);
}

// Histograms at startup.

#[cfg(feature = "symbolica")]
mod histograms {
    use super::*;

    /// Two bins for the sign of `k₁_z`, which no rotation but one about `z` preserves.
    fn hemisphere(k: &[[f64; 3]]) -> Vec<(usize, f64)> {
        vec![(usize::from(k[0][2] >= 0.0), 1.0)]
    }

    /// Bins of width two in `|k₁|`, and the overflow bin 9 behind the underflow bin 8.
    fn radial(k: &[[f64; 3]]) -> Vec<(usize, f64)> {
        let bin = (norm(&k[0]) / 2.0) as usize;
        vec![(if bin < 8 { bin } else { 9 }, 1.0)]
    }

    fn continuous(bins: usize) -> JsonValue {
        json!({"quantity": "x", "x_min": 0.0, "x_max": 1.0, "n_bins": bins})
    }

    fn child(histogram: Histogram) -> Instrumented {
        Instrumented {
            value: gaussian_of,
            histogram: Some(histogram),
            ..instrumented(None)
        }
    }

    /// The components are an isotropic Gaussian in every test. Only its histograms differ.
    const SO3: &str = "symmetry = 'so3'\nradial_scale = 0.3";

    #[test]
    fn histograms_without_the_assumed_symmetry_are_rejected() {
        for sparse in [true, false] {
            let split = || child(histogram(continuous(2), sparse, hemisphere));
            let message = error(wrap(SO3, split()));
            for part in [
                "observable 0",
                "histogram 'h'",
                "bin 0",
                "symmetry = \"so3\"",
                "probe 0",
                "discrete path []",
                "f(K) =",
                "image =",
                "fixed direction",
            ] {
                assert!(
                    message.contains(part),
                    "sparse = {sparse}: no {part:?} in {message}"
                );
            }
            // The same histogram is symmetric about the z axis.
            wrap("symmetry = 'so2'\nradial_scale = 0.3", split()).unwrap();
            let message = error(wrap(
                "symmetry = 'so2'\naxis = 'x'\nradial_scale = 0.3",
                split(),
            ));
            assert!(message.contains("histogram 'h'"), "{message}");

            wrap(SO3, child(histogram(continuous(8), sparse, radial))).unwrap();
        }
    }

    /// One probe suffices for any seed: its images lie on both sides of every plane.
    #[test]
    fn a_split_of_any_momentum_is_detected_for_every_seed() {
        let splits: [Fill; 4] = [
            hemisphere,
            |k| vec![(usize::from(k[1][0] >= 0.0), 1.0)],
            |k| vec![(usize::from(k[0][1] + 0.3 * k[1][1] >= 0.0), 1.0)],
            |k| vec![(usize::from(k[0][0] - k[1][0] + 2.0 * k[1][1] >= 0.0), 1.0)],
        ];
        for seed in 0..50 {
            let verify = format!("verify = {{ samples = 1, seed = {seed} }}");
            for (i, split) in splits.into_iter().enumerate() {
                let check = |symmetry: &str| {
                    let child = child(histogram(continuous(2), seed % 2 == 0, split));
                    wrap(&format!("{symmetry}\nradial_scale = 0.2\n{verify}"), child)
                };
                let message = error(check("symmetry = 'so3'"));
                assert!(message.contains("histogram 'h'"), "{i} {seed}: {message}");
                // The first split is symmetric about z.
                assert_eq!(check("symmetry = 'so2'").is_ok(), i == 0, "{i} {seed}");
            }
        }
    }

    /// Every matrix of a half turn is symmetric. With `k₁` along `z` and `k₂` in the `x-z`
    /// plane, so are the directions `e₃` and `e₁` of their images, up to this difference.
    #[test]
    fn half_turns_are_accompanied_by_a_generic_rotation() {
        fn asymmetry(k: &[[f64; 3]]) -> f64 {
            let e3 = unit(k[0]);
            let along = dot(k[1], e3);
            let e1 = unit([0, 1, 2].map(|i| k[1][i] - along * e3[i]));
            (e3[0] - e1[2]).powi(2)
        }
        let slice = [0.0, 0.0, 0.7, 0.4, 0.0, -0.2];
        let mut rng = Xoshiro256PlusPlus::seed_from_u64(8);
        for _ in 0..20 {
            let (axis, angle) = random_rotation(&mut rng);
            let at = |angle| asymmetry(rotate(&slice, axis, angle).as_chunks().0);
            assert!(at(PI) < 1e-28 && at(angle) > 1e-8, "{axis:?} {angle}");
        }
        for sparse in [true, false] {
            for seed in 0..20 {
                let child = Instrumented {
                    value: |k| gaussian_of(k) * (1.0 + asymmetry(k)),
                    ..child(histogram(continuous(8), sparse, radial))
                };
                let verify = format!("verify = {{ seed = {seed} }}");
                let message = error(wrap(&format!("{SO3}\n{verify}"), child));
                assert!(
                    message.contains("component 'real' of the child violates symmetry"),
                    "{message}"
                );
            }
        }
    }

    /// The histogram is symmetric on the sphere and on the slice, where `k₁_z` is positive.
    #[test]
    fn histograms_are_tested_under_rotations_and_scales_together() {
        let split = |k: &[[f64; 3]]| {
            let sphere = (norm(k.as_flattened()) - 1.0).abs() < 1e-9;
            vec![(usize::from(sphere || k[0][2] >= 0.0), 1.0)]
        };
        for seed in 0..50 {
            let child = Instrumented {
                value: |k| norm(k.as_flattened()).powi(-6),
                ..child(histogram(continuous(2), seed % 2 == 0, split))
            };
            let settings = format!(
                "symmetry = 'so3'\nprojective_scale = true\n\
                 verify = {{ samples = 1, seed = {seed} }}"
            );
            let message = error(wrap(&settings, child));
            for part in ["histogram 'h'", "f(λ R K) = f(K)", "fixed direction"] {
                assert!(message.contains(part), "no {part:?} in {message}");
            }
        }
    }

    #[test]
    fn flow_bins_are_compared() {
        let flow = |k: &[[f64; 3]]| vec![(if k[0][2] < 0.0 { 2 } else { 3 }, 1.0)];
        for sparse in [true, false] {
            let message = error(wrap(SO3, child(histogram(continuous(2), sparse, flow))));
            assert!(message.contains("underflow bin"), "{message}");
            let radial = |k: &[[f64; 3]]| vec![(if norm(&k[0]) < 1.0 { 2 } else { 3 }, 1.0)];
            wrap(SO3, child(histogram(continuous(2), sparse, radial))).unwrap();
        }
    }

    /// Snapshots may list the largest discrete bin first, which would hide which one it is.
    #[test]
    fn discrete_bins_are_compared_by_identifier() {
        for ordering in ["ascending_bin_id", "value_descending"] {
            for sparse in [true, false] {
                let settings = json!({
                    "quantity": "id", "kind": "discrete", "ordering": ordering,
                    "domain": {"type": "explicit_range", "min": 3, "max": 4}
                });
                let message = error(wrap(
                    SO3,
                    child(histogram(settings.clone(), sparse, hemisphere)),
                ));
                assert!(
                    message.contains("histogram 'h', bin"),
                    "{ordering} {sparse}: {message}"
                );
                let radial = |k: &[[f64; 3]]| vec![(usize::from(norm(&k[0]) < 1.0), 1.0)];
                wrap(SO3, child(histogram(settings, sparse, radial))).unwrap();
            }
        }
    }

    #[test]
    fn histograms_must_be_homogeneous_with_the_integrand() {
        let homogeneous = |k: &[[f64; 3]]| norm(k.as_flattened()).powi(-6);
        let ratio = |k: &[[f64; 3]]| vec![(usize::from(norm(&k[0]) < norm(&k[1])), 1.0)];
        // Bins in absolute units, also far from the sphere that is probed.
        let scales: [Fill; 3] = [
            |k| vec![(usize::from(norm(k.as_flattened()) < 1.0), 1.0)],
            |k| vec![(usize::from(norm(k.as_flattened()) < 80.0), 1.0)],
            |k| vec![(usize::from(norm(k.as_flattened()) < 0.01), 1.0)],
        ];
        for sparse in [true, false] {
            let child = |fill| Instrumented {
                value: homogeneous,
                histogram: Some(histogram(continuous(2), sparse, fill)),
                ..instrumented(None)
            };
            for seed in 0..20 {
                // No edge lies on the sphere, where rounding would decide the bin.
                let settings = format!(
                    "symmetry = 'so3'\nprojective_scale = true\nradial_scale = 1.5\n\
                     verify = {{ samples = 1, seed = {seed} }}"
                );
                wrap(&settings, child(ratio)).unwrap();
                for scale in scales {
                    let message = error(wrap(&settings, child(scale)));
                    assert!(message.contains("violates projective_scale"), "{message}");
                    assert!(message.contains("overall scale"), "{message}");
                }
            }
        }
    }

    #[test]
    fn nonfinite_entries_and_absolute_tolerances_are_rejected() {
        for sparse in [true, false] {
            let nonfinite = Histogram {
                nonfinite_entries: 2,
                ..histogram(continuous(8), sparse, radial)
            };
            let message = error(wrap(SO3, child(nonfinite)));
            assert!(
                message.contains("histogram 'h' has 2 nonfinite entries"),
                "{message}"
            );
            // The bins are a thousand times smaller than the components.
            let small = |k: &[[f64; 3]]| vec![(usize::from(k[0][2] >= 0.0), 1e-3)];
            let peaks = child(histogram(continuous(2), sparse, small));
            let message = error(wrap(
                "symmetry = 'so3'\nradial_scale = 0.1\nverify = { atol = 1e-5 }",
                peaks,
            ));
            assert!(message.contains("histogram 'h'"), "{message}");
            assert!(message.contains("verify.atol"), "{message}");
        }
    }

    const ALLOW_ZERO: &str = "verify = { allow_zero_probes = true }";

    /// The components are symmetric and nonzero, while the histogram depends on a direction
    /// where no probe reaches it. Equal zeros are no evidence.
    #[test]
    fn a_histogram_that_no_probe_fills_is_not_verified() {
        let hidden = |k: &[[f64; 3]]| {
            if norm(k.as_flattened()) < 1e-3 {
                hemisphere(k)
            } else {
                vec![]
            }
        };
        let weightless = |k: &[[f64; 3]]| vec![(usize::from(k[0][2] >= 0.0), 0.0)];
        for sparse in [true, false] {
            for fill in [hidden as Fill, weightless] {
                let child = || child(histogram(continuous(2), sparse, fill));
                let message = error(wrap(SO3, child()));
                for part in [
                    "histogram 'h' is empty at every probe on discrete path []",
                    "verify.samples",
                    "verify.allow_zero_probes = true",
                    "verify.enabled = false",
                ] {
                    assert!(message.contains(part), "no {part:?} in {message}");
                }
                assert!(!message.contains("every component"), "{message}");
                wrap(&format!("{SO3}\n{ALLOW_ZERO}"), child()).unwrap();
            }
            // One filled bin at one momentum is enough, as the others are compared with it.
            let radial = |k: &[[f64; 3]]| {
                let inside = norm(k.as_flattened()) < 1.5;
                if inside { vec![(1, 1.0)] } else { vec![] }
            };
            let settings = format!("{SO3}\nverify = {{ samples = 20 }}");
            wrap(&settings, child(histogram(continuous(2), sparse, radial))).unwrap();
        }
    }

    #[test]
    fn a_histogram_must_be_filled_on_every_branch() {
        for sparse in [true, false] {
            let child = |branch| Instrumented {
                domain: Domain::rectangular_with_cardinalities(6, [3]),
                ..child(Histogram {
                    branch,
                    ..histogram(continuous(8), sparse, radial)
                })
            };
            wrap(SO3, child(None)).unwrap();
            let message = error(wrap(SO3, child(Some(1))));
            for (path, named) in [(0, true), (1, false), (2, true)] {
                let part =
                    format!("histogram 'h' is empty at every probe on discrete path [{path}]");
                assert_eq!(message.contains(&part), named, "{message}");
            }
            wrap(&format!("{SO3}\n{ALLOW_ZERO}"), child(Some(1))).unwrap();
        }
    }

    /// A Gaussian of one momentum with arbitrary observables.
    struct Observed<F> {
        domain: Domain,
        observe: F,
    }

    fn observed(
        observe: impl Fn(&[[f64; 3]], &mut SampleOutput) + Send,
    ) -> Observed<impl Fn(&Point, &mut SampleOutput) + Send> {
        Observed {
            domain: Domain::continuous(3),
            observe: move |point: &Point, sample: &mut SampleOutput| {
                observe(point.continuous.as_chunks().0, sample)
            },
        }
    }

    impl<F: Fn(&Point, &mut SampleOutput) + Send> Evaluator for Observed<F> {
        fn descriptor(&self) -> EvaluatorDescriptor {
            EvaluatorDescriptor {
                observables: true,
                ..EvaluatorDescriptor::values(self.domain.clone(), ["value"])
            }
        }

        fn evaluate(
            &mut self,
            batch: &Batch,
            request: &EvaluationRequest,
            emit: &mut dyn FnMut(SampleOutput) -> Result<(), EngineError>,
        ) -> Result<(), EngineError> {
            assert!(request.observables);
            for point in batch.points() {
                let momenta = point.continuous.as_chunks().0;
                let mut sample = SampleOutput::values(vec![gaussian_of(momenta)]);
                (self.observe)(point, &mut sample);
                emit(sample)?;
            }
            Ok(())
        }
    }

    /// GammaLoop offers observables whether or not any is configured. Then there is nothing
    /// to fill, which the definition states. An output without a definition does not.
    #[test]
    fn children_without_histograms_must_say_so() {
        use crate::evaluation::observables::*;
        let definition = ObservableBundleDefinition::default();
        let contribution = SampleContribution {
            sample: ObservableSample::new(&definition, vec![]).unwrap(),
            definition: definition.clone(),
        };
        wrap(
            SO3,
            observed(move |_: &[[f64; 3]], sample: &mut SampleOutput| {
                sample.observable_sample = Some(contribution.clone());
            }),
        )
        .unwrap();
        let unbound = |definition: Option<ObservableBundleDefinition>| {
            observed(move |_: &[[f64; 3]], sample: &mut SampleOutput| {
                sample.observables = Some(ObservableSnapshotBundle {
                    definition: definition.clone(),
                    ..Default::default()
                });
            })
        };
        wrap(SO3, unbound(Some(definition))).unwrap();
        let message = error(wrap(SO3, unbound(None)));
        assert!(
            message.contains("neither a histogram nor a definition"),
            "{message}"
        );
        wrap(&format!("{SO3}\n{ALLOW_ZERO}"), unbound(None)).unwrap();
    }

    /// A snapshot of one draw that fills the first bin, without its definition.
    fn unbound(
        settings: &JsonValue,
        bin: usize,
        weight: f64,
    ) -> crate::evaluation::observables::ObservableSnapshotBundle {
        use crate::evaluation::observables::*;
        let Histogram { definition, .. } = histogram(settings.clone(), false, |_| vec![]);
        let in_range = bin < definition.histograms().next().unwrap().1.n_bins;
        let contribution = ObservableSample::new(
            &definition,
            vec![HistogramSample {
                observable_index: 0,
                bins: vec![BinContribution {
                    index: bin,
                    weight,
                    entry_count: 1,
                    mitigated_fill_count: 0,
                }],
                statistics: HistogramStatisticsSnapshot {
                    in_range_entry_count: usize::from(in_range),
                    ..Default::default()
                },
            }],
        )
        .unwrap();
        let mut receiver = definition.accumulator();
        receiver.accumulate_sample(&contribution).unwrap();
        ObservableSnapshotBundle {
            definition: None,
            ..receiver.snapshot_bundle()
        }
    }

    /// Without a definition only the snapshots themselves tell what their bins mean.
    #[test]
    fn unbound_snapshots_with_different_bins_are_rejected() {
        let base = json!({"quantity": "x", "x_min": 0.0, "x_max": 1.0, "n_bins": 1});
        let with = |changes: JsonValue| {
            let mut settings = base.clone();
            let changes = changes.as_object().unwrap().clone();
            settings.as_object_mut().unwrap().extend(changes);
            settings
        };
        let discrete = |min: i64| {
            json!({
                "quantity": "id", "kind": "discrete", "ordering": "ascending_bin_id",
                "domain": {"type": "explicit_range", "min": min, "max": min}
            })
        };
        // The first bin has the same weight in all of them.
        let check = |first: JsonValue, second: JsonValue| {
            let bundles = [first, second].map(|settings| unbound(&settings, 0, 1.0));
            for bundle in &bundles {
                bundle.validate().unwrap();
            }
            let child = observed(move |k: &[[f64; 3]], sample: &mut SampleOutput| {
                let slice = k[0][0] == 0.0 && k[0][1] == 0.0;
                sample.observables = Some(bundles[usize::from(!slice)].clone());
            });
            wrap(SO3, child)
        };
        check(base.clone(), base.clone()).unwrap();
        check(discrete(3), discrete(3)).unwrap();
        for (first, second) in [
            (base.clone(), with(json!({"x_min": -1.0, "x_max": 0.0}))),
            (base.clone(), with(json!({"x_max": 1.0_f64.next_up()}))),
            (base.clone(), with(json!({"phase": "imag"}))),
            (base.clone(), with(json!({"value_transform": "log10"}))),
            (base.clone(), with(json!({"include_upper_edge": true}))),
            (base.clone(), with(json!({"n_bins": 2}))),
            (discrete(3), discrete(4)),
            (base.clone(), discrete(0)),
        ] {
            let message = error(check(first, second.clone()));
            assert!(
                message.contains("definition or binning differs"),
                "{second}: {message}"
            );
        }
    }

    /// Snapshots that agree in every bin may still record different joint moments, which the
    /// host cannot add. The check and the host accept the same pairs.
    #[test]
    fn unbound_snapshots_with_different_covariances_are_rejected() {
        use crate::evaluation::GammaLoopAccumulatorState;
        let statistics = [
            json!({}),
            json!({"covariance": {"type": "full"}}),
            json!({"covariance": {"type": "banded", "max_bin_distance": 1}}),
            json!({"covariance": {"type": "banded", "max_bin_distance": 2}}),
            json!({"covariance": {"type": "dyadic"}}),
            json!({"misbinning_max_normalized_distance": 0.25}),
            json!({"misbinning_max_normalized_distance": 0.5}),
        ];
        let bundles = statistics.map(|changes| {
            let mut settings = continuous(3);
            let changes = changes.as_object().unwrap().clone();
            settings.as_object_mut().unwrap().extend(changes);
            let bundle = unbound(&settings, 0, 1.0);
            bundle.validate().unwrap();
            bundle
        });
        for (i, first) in bundles.iter().enumerate() {
            for (j, second) in bundles.iter().enumerate() {
                assert_eq!(first.histograms["h"].bins, second.histograms["h"].bins);
                let mut receiver = GammaLoopAccumulatorState::empty_layout(first, false).unwrap();
                assert_eq!(receiver.merge_in_place(second).is_ok(), i == j, "{i} {j}");
                let branches = [first.clone(), second.clone()];
                let child = Observed {
                    domain: Domain::rectangular_with_cardinalities(3, [2]),
                    observe: move |point: &Point, sample: &mut SampleOutput| {
                        sample.observables = Some(branches[point.discrete[0] as usize].clone());
                    },
                };
                let result = wrap(SO3, child);
                if i == j {
                    result.unwrap();
                    continue;
                }
                let message = error(result);
                for part in [
                    "the covariance that they record",
                    "probe 0, discrete path [0]",
                    "probe 1, discrete path [1]",
                ] {
                    assert!(message.contains(part), "{i} {j}: no {part:?} in {message}");
                }
            }
        }
    }

    /// One bin with the given weight in each of the named histograms, without a definition.
    fn bundle(weights: &[(&str, f64)]) -> crate::evaluation::observables::ObservableSnapshotBundle {
        let mut bundle = crate::evaluation::observables::ObservableSnapshotBundle::default();
        for &(name, weight) in weights {
            let one_bin = json!({"quantity": "x", "x_min": 0.0, "x_max": 1.0, "n_bins": 1});
            let mut single = unbound(&one_bin, 0, weight);
            let histogram = single.histograms.remove("h").unwrap();
            bundle.histograms.insert(name.into(), histogram);
        }
        bundle
    }

    /// Every branch is consistent by itself and fills all the histograms that it returns.
    #[test]
    fn branches_with_different_histograms_are_rejected() {
        let check = |settings: &str, weights: [&[(&str, f64)]; 2]| {
            let bundles = weights.map(bundle);
            let child = Observed {
                domain: Domain::rectangular_with_cardinalities(3, [2]),
                observe: move |point: &Point, sample: &mut SampleOutput| {
                    sample.observables = Some(bundles[point.discrete[0] as usize].clone());
                },
            };
            wrap(&format!("{SO3}\n{settings}"), child)
        };
        let (a, b) = (("a", 1.0), ("b", 1.0));
        check("", [&[a, b], &[a, b]]).unwrap();
        for weights in [[&[a][..], &[b]], [&[a, b], &[a]], [&[a], &[a, b]]] {
            for settings in ["", ALLOW_ZERO] {
                let message = error(check(settings, weights));
                for part in [
                    "definition or binning differs",
                    "probe 0, discrete path [0]",
                    "probe 1, discrete path [1]",
                ] {
                    assert!(message.contains(part), "no {part:?} in {message}");
                }
            }
        }
        // A histogram that one branch leaves empty is named there.
        let empty: [&[(&str, f64)]; 2] = [&[a, b], &[a, ("b", 0.0)]];
        let message = error(check("", empty));
        let part = "histogram 'b' is empty at every probe on discrete path [1]";
        assert!(message.contains(part), "{message}");
        for other in ["histogram 'a'", "path [0]"] {
            assert!(!message.contains(other), "{message}");
        }
        check(ALLOW_ZERO, empty).unwrap();
    }

    /// The histogram of one probe says nothing about another that returns none.
    #[test]
    fn a_probe_without_any_histogram_is_not_hidden_by_another() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        // A probe is a point with four rotated images.
        for missing in [0..5, 5..10, 10..15, 7..8] {
            for settings in ["", ALLOW_ZERO] {
                let (missing, calls) = (missing.clone(), AtomicUsize::new(0));
                let filled = bundle(&[("h", 1.0)]);
                let child = observed(move |_: &[[f64; 3]], sample: &mut SampleOutput| {
                    let call = calls.fetch_add(1, Ordering::Relaxed);
                    sample.observables = Some(if missing.contains(&call) {
                        Default::default()
                    } else {
                        filled.clone()
                    });
                });
                let message = error(wrap(&format!("{SO3}\n{settings}"), child));
                assert!(
                    message.contains("neither a histogram nor a definition"),
                    "{message}"
                );
            }
        }
    }

    /// The definition announces a histogram that no contribution contains.
    #[test]
    fn defined_histograms_that_are_missing_count_as_empty() {
        use crate::evaluation::observables::*;
        let Histogram { definition, .. } = histogram(continuous(2), true, |_| vec![]);
        let child = || {
            let contribution = SampleContribution {
                sample: ObservableSample::new(&definition, vec![]).unwrap(),
                definition: definition.clone(),
            };
            observed(move |_: &[[f64; 3]], sample: &mut SampleOutput| {
                sample.observable_sample = Some(contribution.clone());
            })
        };
        let message = error(wrap(SO3, child()));
        assert!(message.contains("histogram 'h' is empty"), "{message}");
        wrap(&format!("{SO3}\n{ALLOW_ZERO}"), child()).unwrap();
    }

    /// The host derives its receiver from the definition, whatever the histograms are. The
    /// check rejects at startup what the first batch could not add.
    #[test]
    fn bound_snapshots_that_differ_from_their_definition_are_rejected() {
        use crate::evaluation::observables::ObservableSnapshotBundle;
        // Rebinning needs the covariance of the bins.
        let mut settings = continuous(2);
        settings["covariance"] = json!({"type": "full"});
        let incompatible = Some("incompatible histogram layout for 'h'");
        let edits: [(fn(&mut ObservableSnapshotBundle), _); 4] = [
            (|_| (), None),
            (
                |bundle| {
                    let histogram = bundle.histograms.get_mut("h").unwrap();
                    *histogram = histogram.rebin(2).unwrap();
                    assert_eq!(histogram.bins.len(), 1);
                },
                incompatible,
            ),
            (
                |bundle| bundle.histograms.get_mut("h").unwrap().title.push('!'),
                incompatible,
            ),
            (|bundle| bundle.histograms.clear(), Some("")),
        ];
        for (edit, reason) in edits {
            let child = || {
                child(Histogram {
                    edit,
                    ..histogram(settings.clone(), false, |_| vec![(0, 1.0)])
                })
            };
            let mut unverified =
                wrap(&format!("{SO3}\nverify = {{ enabled = false }}"), child()).unwrap();
            let batch = Batch::new(vec![Point::new(vec![0.5; 3], vec![], 1.0)]);
            let accumulated = unverified.eval_batch(
                &batch,
                &AccumulatorConfig::Gammaloop,
                EvalBatchOptions::default(),
            );
            let verified =
                [SO3.to_owned(), format!("{SO3}\n{ALLOW_ZERO}")].map(|s| wrap(&s, child()));
            let Some(reason) = reason else {
                accumulated.unwrap();
                verified
                    .into_iter()
                    .for_each(|result| drop(result.unwrap()));
                continue;
            };
            let message = accumulated.unwrap_err().to_string();
            assert!(message.contains(reason), "no {reason:?} in {message}");
            for message in verified.map(error) {
                for part in ["the host cannot accumulate the histograms", reason] {
                    assert!(message.contains(part), "no {part:?} in {message}");
                }
            }
        }
    }

    /// A product of a bin with the density that is lost is an error, as for a value. The
    /// host would multiply the remaining zero by the weight, here `1e300`.
    #[test]
    fn snapshot_weights_lost_to_underflow_or_overflow_fail() {
        let one_bin = json!({"quantity": "x", "x_min": 0.0, "x_max": 1.0, "n_bins": 1});
        let point = |u: Vec<f64>, weight| Batch::new(vec![Point::new(u, vec![], weight)]);
        for (bin, name) in [(0, "bin 0"), (1, "underflow bin"), (2, "overflow bin")] {
            for (weight, scale, outcome) in [
                (1e-30, 1e-100, Some("underflows")),
                (-1e-30, 1e-100, Some("underflows")),
                (1e150, 1e60, Some("overflows")),
                (0.0, 1e-100, None),
                (1.0, 1e-20, None),
            ] {
                let bundle = unbound(&one_bin, bin, weight);
                let child = observed(move |_: &[[f64; 3]], sample: &mut SampleOutput| {
                    sample.values = vec![1.0];
                    sample.observables = Some(bundle.clone());
                });
                let settings = format!(
                    "symmetry = 'so3'\nprojective_scale = true\nradial_scale = {scale:e}\n\
                     verify = {{ enabled = false }}"
                );
                let mut evaluator = wrap(&settings, child).unwrap();
                let batch = point(vec![], if scale < 1.0 { 1e300 } else { 1.0 });
                let request = EvaluationRequest {
                    components: vec!["value".into()],
                    observables: true,
                    details: false,
                    diagnostics: false,
                };
                let mut weights = Vec::new();
                let result = evaluate_requested(&mut evaluator, &batch, &request, &mut |sample| {
                    let histogram = &sample.observables.unwrap().histograms["h"];
                    let bins = (histogram.bins.iter())
                        .chain([&histogram.underflow_bin, &histogram.overflow_bin]);
                    weights.extend(bins.map(|bin| bin.sum_weights));
                    Ok(())
                });
                let Some(outcome) = outcome else {
                    result.unwrap();
                    let expected = weight * 4.0 * PI * f64::powi(scale, 3);
                    assert!((weights[bin] - expected).abs() <= 1e-14 * expected);
                    continue;
                };
                let message = result.unwrap_err().to_string();
                let what = format!("weight in the {name} of histogram 'h'");
                for part in ["sample 0", &what, outcome] {
                    assert!(message.contains(part), "no {part:?} in {message}");
                }
            }
        }
    }

    /// The factor λ^3 of an image below one turns the smallest weight into zero, which would
    /// equal the empty bin on the sphere.
    #[test]
    fn a_bin_of_an_image_lost_to_underflow_is_rejected() {
        let one_bin = json!({"quantity": "x", "x_min": 0.0, "x_max": 1.0, "n_bins": 1});
        let mut lost = 0;
        for seed in 0..8 {
            let bundles = [0.0, f64::from_bits(1)].map(|weight| unbound(&one_bin, 0, weight));
            let child = observed(move |k: &[[f64; 3]], sample: &mut SampleOutput| {
                let radius = norm(&k[0]);
                sample.values = vec![radius.powi(-3)];
                sample.observables = Some(bundles[usize::from(radius < 0.9)].clone());
            });
            let settings =
                format!("projective_scale = true\nverify = {{ samples = 1, seed = {seed} }}");
            let message = error(wrap(&settings, child));
            assert!(message.contains("histogram 'h', bin 0"), "{message}");
            lost += usize::from(message.contains("underflows to zero"));
        }
        assert!(lost > 0);
    }

    #[test]
    fn snapshots_whose_squares_underflow_fail_instead_of_losing_weight() {
        // The square of this weight is subnormal, and has lost most of its digits.
        let tiny = |_: &[[f64; 3]]| 1.3e-159;
        for (sparse, accepted) in [(true, true), (false, false)] {
            let child = Instrumented {
                value: tiny,
                histogram: Some(histogram(continuous(1), sparse, |_| vec![(0, 1.0)])),
                ..instrumented(None)
            };
            let mut evaluator = wrap("symmetry = 'so3'", child).unwrap();
            let batch = Batch::new(vec![Point::new(vec![0.5; 3], vec![], 1.0)]);
            let result = evaluator.eval_batch(
                &batch,
                &AccumulatorConfig::Gammaloop,
                EvalBatchOptions::default(),
            );
            assert_eq!(result.is_ok(), accepted, "sparse = {sparse}");
        }
    }
}

#[cfg(feature = "symbolica")]
#[test]
fn sparse_and_snapshot_observables_receive_the_same_weight() {
    let batch = draw(
        &sampling(json!({"kind": "naive_monte_carlo", "seed": 8})),
        &Domain::continuous(3),
        500,
    );
    for sparse in [true, false] {
        let child = Instrumented {
            histogram: Some(histogram(
                json!({"quantity": "x", "x_min": 0.0, "x_max": 1.0, "n_bins": 1}),
                sparse,
                |_| vec![(0, 1.0)],
            )),
            ..instrumented(None)
        };
        let mut evaluator = wrap("symmetry = 'so3'", child).unwrap();
        let values = evaluator.eval_values(&batch, &["real".into()]).unwrap();
        let weighted: Vec<f64> = values
            .iter()
            .zip(batch.weights())
            .map(|(v, w)| v * w)
            .collect();
        let result = evaluator
            .eval_batch(
                &batch,
                &AccumulatorConfig::Gammaloop,
                EvalBatchOptions::default(),
            )
            .unwrap();
        let bundle = result
            .accumulator
            .gammaloop()
            .unwrap()
            .snapshot_bundle()
            .unwrap();
        let histogram = &bundle.histograms["h"];
        assert_eq!(histogram.sample_count, 500);
        for (actual, expected) in [
            (histogram.bins[0].sum_weights, weighted.iter().sum::<f64>()),
            (
                histogram.bins[0].sum_weights_squared,
                weighted.iter().map(|x| x * x).sum(),
            ),
        ] {
            assert!(
                (actual / expected - 1.0).abs() < 1e-12,
                "sparse = {sparse}: {actual} {expected}"
            );
        }
    }
}

#[cfg(feature = "symbolica")]
#[test]
fn havana_trains_restores_and_infers_on_the_quotient() {
    use crate::StageHandoff;
    // A shell in the relative momentum: smooth, but far from uniform on the cube.
    let integrand = |_: &[i64], k: &[[f64; 3]]| {
        let difference = [0, 1, 2].map(|i| k[0][i] - k[1][i]);
        vec![(-dot(k[0], k[0]) - 6.0 * dot(difference, difference)).exp()]
    };
    // The quadratic form [[7, −6], [−6, 6]] has determinant 6.
    let exact = PI.powi(3) / 6.0_f64.powf(1.5);
    let evaluator = || {
        wrap(
            "symmetry = 'so3'",
            analytic(Domain::continuous(6), &["value"], integrand),
        )
        .unwrap()
    };
    let mut evaluator = evaluator();
    let domain = evaluator.domain();
    let training = sampling(json!({
        "kind": "havana_training", "seed": 3, "bins": 24, "samples_for_update": 4000,
        "initial_training_rate": 1.0, "final_training_rate": 1.0
    }));
    let mut sampler = training
        .create(domain.clone(), Some(40_000), json!({}))
        .unwrap();
    let mut materializer = training.build_materializer(&domain, None).unwrap();
    for window in 0..10 {
        let latent = sampler.generate(4000).unwrap().into_batch().unwrap();
        let batch = materializer.materialize_batch(&latent).unwrap();
        let options = EvalBatchOptions {
            require_training_values: true,
            stratification: None,
        };
        let result = evaluator
            .eval_batch(&batch, &AccumulatorConfig::scalar(), options)
            .unwrap();
        sampler.feedback(&result.feedback.unwrap()).unwrap();
        if window == 4 {
            let saved = training.snapshot(&mut *sampler).unwrap();
            let saved =
                serde_json::from_value::<crate::SavedSampler>(serde_json::to_value(saved).unwrap())
                    .unwrap();
            sampler = saved.restore(&domain, json!({})).unwrap();
        }
    }
    let saved = training.snapshot(&mut *sampler).unwrap();
    let inference = sampling(json!({"kind": "havana_inference", "seed": 9}));
    let handoff = StageHandoff {
        sampler_snapshot: Some(&saved),
        observable_state: None,
    };
    let mut frozen = inference.from_stage(&domain, handoff).unwrap();
    let mut materializer = inference
        .build_materializer(&domain, Some(handoff))
        .unwrap();
    let latent = frozen.generate(20_000).unwrap().into_batch().unwrap();
    let batch = materializer.materialize_batch(&latent).unwrap();
    let trained = reduce(&mut evaluator, &batch);
    assert_unbiased("havana", &trained, &[exact], 0.02);
    let untrained = naive(&mut evaluator, 20_000, 9);
    assert_unbiased("naive", &untrained, &[exact], 0.1);
    assert!(
        trained[0].1 < 0.5 * untrained[0].1,
        "{trained:?} vs {untrained:?}"
    );
}

/// Nothing wraps the metadata of a child that is passed through, neither those resolved from
/// the configuration nor those of the evaluator.
#[test]
fn an_inactive_quotient_returns_the_metadata_of_its_child() {
    let child = "kind = 'unit'\ncontinuous_dims = 4\nvalue_coordinate = 1";
    let direct: EvaluatorConfig = toml::from_str(child).unwrap();
    let expected = direct.resolve_metadata().unwrap();
    assert_eq!(expected["kind"], "unit");
    let same = |metadata: JsonValue| {
        assert_eq!(metadata, expected);
        assert_eq!(metadata.to_string(), expected.to_string());
    };
    for settings in ["", "symmetry = 'none'\nprojective_scale = false"] {
        let card = format!("kind = 'symmetry_quotient'\n{settings}\n[child]\n{child}");
        let config: EvaluatorConfig = toml::from_str(&card).unwrap();
        same(config.resolve_metadata().unwrap());
        same(config.build().unwrap().metadata());
    }
    let inactive = wrap("symmetry = 'none'", instrumented(None)).unwrap();
    assert_eq!(inactive.metadata(), json!({"name": "instrumented"}));
}

/// `real` and `imag` of named expressions are unrelated, so the size of one must not hide
/// that the other is not symmetric.
#[cfg(feature = "symbolica")]
#[test]
fn named_expressions_called_real_and_imag_are_verified_separately() {
    let args = ["k1x", "k1y", "k1z"];
    let build = |source: JsonValue| {
        let config: EvaluatorConfig = serde_json::from_value(json!({
            "kind": "symmetry_quotient", "symmetry": "so3", "radial_scale": 0.1,
            "child": {"kind": "symbolica", "args": args, "source": source}
        }))
        .unwrap();
        config.build()
    };
    let gaussian = "exp(-(k1x^2+k1y^2+k1z^2))";
    let named = |factor: &str| {
        let exprs = [
            format!("1000000000000*{gaussian}"),
            format!("{factor}*{gaussian}"),
        ];
        json!({"kind": "expressions", "components": ["real", "imag"], "exprs": exprs})
    };
    let symmetric = build(named("(k1x^2+k1y^2+k1z^2)")).unwrap();
    assert!(!symmetric.has_complex_output());
    let message = build(named("k1x^2")).err().unwrap().to_string();
    assert!(
        message.contains("component 'imag' of the child violates symmetry"),
        "{message}"
    );
    // One complex expression does have a common scale.
    let complex = format!("(1000000000000+i*k1x^2)*{gaussian}");
    let complex = build(json!({"kind": "expression", "expr": complex})).unwrap();
    assert!(complex.has_complex_output());
}

#[cfg(feature = "symbolica")]
#[test]
fn symbolica_expressions_of_momenta_are_integrated() {
    let build = |factor: &str| {
        let config: EvaluatorConfig = serde_json::from_value(json!({
            "kind": "symmetry_quotient", "symmetry": "so3",
            "child": {
                "kind": "symbolica", "args": ["ax", "ay", "az", "bx", "by", "bz"],
                "source": {"kind": "expression", "expr":
                    format!("exp(-(ax^2+ay^2+az^2+bx^2+by^2+bz^2))*{factor}")}
            }
        }))
        .unwrap();
        assert_eq!(config.resolve_domain().unwrap(), Domain::continuous(3));
        config.build()
    };
    let mut evaluator = build("(1+ax*bx+ay*by+az*bz)^2").unwrap();
    let estimates = naive(evaluator.as_mut(), 20_000, 2);
    assert_unbiased("symbolica", &estimates[..1], &[1.75 * PI.powi(3)], 0.05);
    let message = build("az").err().expect("a broken symmetry").to_string();
    assert!(message.contains("component 'real'"), "{message}");
}

/// `value` of a complex expression is an error, so the check must compare its two parts.
#[cfg(feature = "symbolica")]
#[test]
fn complex_symbolica_expressions_are_verified_and_integrated() {
    let build = |source: JsonValue| {
        let config: EvaluatorConfig = serde_json::from_value(json!({
            "kind": "symmetry_quotient", "symmetry": "so3", "radial_scale": 0.3,
            "child": {"kind": "symbolica", "args": ["x", "y", "z"], "source": source}
        }))
        .unwrap();
        config.build()
    };
    let gaussian = |factor: &str| json!({"kind": "expression", "expr": format!("({factor})*exp(-(x^2+y^2+z^2))")});
    let mut evaluator = build(gaussian("1+i")).unwrap();
    assert_eq!(evaluator.verification_components(), ["real", "imag"]);
    assert_eq!(evaluator.descriptor().components, ["value", "real", "imag"]);
    let batch = draw(
        &sampling(json!({"kind": "naive_monte_carlo", "seed": 2})),
        &evaluator.domain(),
        20_000,
    );
    let parts = ["real".to_owned(), "imag".to_owned()];
    let config = AccumulatorConfig::vector(parts.to_vec(), TrainingProjection::Norm);
    let result = evaluator
        .eval_batch(&batch, &config, EvalBatchOptions::default())
        .unwrap();
    let AccumulatorState::Vector(state) = result.accumulator else {
        panic!("vector accumulator")
    };
    let estimates = parts.each_ref().map(|name| {
        let scalar = &state.component(name).unwrap().state;
        (scalar.mean(), scalar.stderr().unwrap())
    });
    assert_unbiased("complex", &estimates, &[PI.powf(1.5); 2], 0.02);
    assert!(evaluator.eval_values(&batch, &["value".into()]).is_err());

    for (factor, part) in [("1+i*x", "imag"), ("1+x+i", "real"), ("1+i*z", "imag")] {
        let message = build(gaussian(factor)).err().unwrap().to_string();
        let part = format!("component '{part}' of the child violates symmetry");
        assert!(message.contains(&part), "{factor}: {message}");
    }
    // Named expressions are independent of each other, also one called `value`.
    let vector = |value: &str| {
        let exprs = [value, "x^2+y^2+z^2", "1"];
        json!({"kind": "expressions", "components": ["value", "real", "imag"], "exprs": exprs})
    };
    build(vector("1/(1+x^2+y^2+z^2)")).unwrap();
    let message = build(vector("x^2")).err().unwrap().to_string();
    assert!(message.contains("component 'value'"), "{message}");
}

// Configuration.

fn process_config(settings: &str, args: &str) -> EvaluatorConfig {
    let python = std::env::var("GAMMABOARD_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/momentum_evaluator.py"
    );
    toml::from_str(&format!(
        "kind = 'symmetry_quotient'\n{settings}\n[child]\nkind = 'process_evaluator'\n\
         command = [{python:?}, '-u', {fixture:?}]\nargs = {{ {args} }}"
    ))
    .unwrap()
}

#[test]
fn process_evaluators_are_discovered_built_and_integrated() {
    let mut config = process_config("symmetry = 'so3'", "");
    let reduced = Domain::discrete(
        Some("loops".into()),
        [
            DomainBranch::new(0, Domain::continuous(1)),
            DomainBranch::new(1, Domain::continuous(3)),
        ],
    );
    assert!(config.needs_discovery());
    assert_eq!(config.declared_descriptor(&reduced).unwrap(), None);
    let descriptor = config.discover().unwrap();
    assert_eq!(descriptor.domain, reduced);
    assert_eq!(descriptor.components, ["value", "coupled"]);
    // The probe is cached in the child, with the child's own domain.
    let EvaluatorConfig::SymmetryQuotient { params } = &config else {
        panic!()
    };
    let EvaluatorConfig::ProcessEvaluator { params: child } = params.child() else {
        panic!()
    };
    let cached = child.descriptor.as_ref().unwrap();
    assert_eq!(child.domain.as_ref(), Some(&cached.domain));
    assert_eq!(params.child_domain(&reduced).unwrap(), cached.domain);
    assert_eq!(
        config.declared_descriptor(&reduced).unwrap(),
        Some(descriptor.clone())
    );
    assert_eq!(
        config.descriptor_for_domain(reduced.clone()).unwrap(),
        descriptor
    );
    assert_eq!(config.resolve_domain().unwrap(), reduced);
    assert_eq!(
        config.resolve_metadata().unwrap()["child"],
        json!({"space": "momenta"})
    );

    let mut evaluator = config.build().unwrap();
    assert_eq!(evaluator.metadata(), config.resolve_metadata().unwrap());
    let (one, two) = (PI.powf(1.5), PI.powi(3));
    let estimates = naive(evaluator.as_mut(), 20_000, 6);
    assert_unbiased("process", &estimates, &[one + two, one + 1.75 * two], 0.05);

    let message = process_config("symmetry = 'so3'", "broken = true")
        .build()
        .err()
        .unwrap()
        .to_string();
    assert!(message.contains("component 'coupled'"), "{message}");
}

/// A process worker gets `W J` with each observable request and applies it to its own
/// contributions. Other requests carry no weights in this protocol.
#[test]
fn process_workers_receive_the_weight_of_every_point() {
    let observables = cfg!(feature = "symbolica");
    // The worker returns snapshots without a histogram or a definition.
    let unspecified = process_config("symmetry = 'so3'", "channels = true").build();
    assert_eq!(unspecified.is_err(), observables);
    let settings = "symmetry = 'so3'\nverify = { allow_zero_probes = true }";
    let mut evaluator = process_config(settings, "channels = true").build().unwrap();
    assert!(evaluator.descriptor().diagnostics);

    let points = [
        (vec![0], vec![0.3], 2.5),
        (vec![1], vec![0.7, 0.2, 0.9], 1e-3),
        (vec![1], vec![0.1, 0.5, 0.4], 0.0),
        (vec![0], vec![0.6], -4.0),
    ];
    let batch = Batch::new(
        (points.iter().cloned())
            .map(|(discrete, u, weight)| {
                let mut point = Point::new(u, discrete, weight);
                // The worker sees the product of all factors.
                point.add_weight_factor("transform", 3.0);
                point
            })
            .collect(),
    );
    let (mut expected, mut weights) = (Vec::new(), Vec::new());
    for (discrete, u, weight) in &points {
        let chart = QuotientMap::new(quotient(settings), 1 + discrete[0] as usize).unwrap();
        let (momenta, jacobian) = chart.map(u).unwrap();
        expected.push((gaussian_of(momenta.as_chunks().0) * jacobian, jacobian));
        weights.push((weight * 3.0 * jacobian).to_bits() as i64);
    }
    let requests = [
        (false, false, false),
        (false, true, true),
        (observables, true, true),
        (observables, false, false),
    ];
    for (observables, details, diagnostics) in requests {
        let request = EvaluationRequest {
            components: vec!["value".into()],
            observables,
            details,
            diagnostics,
        };
        let mut rows = Vec::new();
        evaluate_requested(evaluator.as_mut(), &batch, &request, &mut |sample| {
            rows.push(sample);
            Ok(())
        })
        .unwrap();
        assert_eq!(rows.len(), points.len());
        for (row, (value, jacobian)) in rows.iter().zip(&expected) {
            // Python sums the squares in another order.
            assert!(
                (row.values[0] - value).abs() <= 1e-12 * value,
                "{row:?} {value}"
            );
            let density = row.evaluation.map(|e| e.parameterization_jacobian.unwrap());
            assert_eq!(density, details.then_some(*jacobian));
            assert_eq!(row.diagnostics, diagnostics.then(Default::default));
            #[cfg(feature = "symbolica")]
            assert_eq!(row.observables.is_some(), observables);
        }
    }

    let log = evaluator.diagnostics();
    let log: Vec<Option<Vec<i64>>> = serde_json::from_value(log["weights"].clone()).unwrap();
    // The startup check is the first request: three probes with four images each.
    let probes = observables.then(|| vec![1.0_f64.to_bits() as i64; 15]);
    let weights = observables.then_some(weights);
    assert_eq!(log, [probes, None, None, weights.clone(), weights]);
}

#[test]
fn run_preparation_discovers_and_probes_wrapped_process_evaluators() {
    let python = std::env::var("GAMMABOARD_TEST_PYTHON").unwrap_or_else(|_| "python3".into());
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/momentum_evaluator.py"
    );
    let run = |broken: bool| {
        crate::api::runs::parse_run_add_config_toml(&format!(
            "name = 'quotient'\n[evaluator]\nkind = 'symmetry_quotient'\nsymmetry = 'so3'\n\
             [evaluator.child]\nkind = 'process_evaluator'\ncommand = [{python:?}, '-u', {fixture:?}]\n\
             args = {{ broken = {broken} }}\n\
             [[task_queue]]\nkind = 'sample'\nstop_condition = {{ max_samples = 100 }}\n\
             accumulator = {{ config = {{ kind = 'vector', components = ['value', 'coupled'] }} }}\n\
             sampler = {{ config = {{ kind = 'naive_monte_carlo' }} }}\n"
        ))
        .unwrap()
    };
    let prepared = crate::preprocess::prepare_run(run(false)).unwrap();
    assert_eq!(
        prepared
            .domain
            .continuous_dims_at_discrete_path(&[1])
            .unwrap(),
        3
    );
    let stored = serde_json::to_value(prepared.integration_params.evaluator.unwrap()).unwrap();
    assert!(stored["child"]["descriptor"].is_object(), "{stored}");
    let validated = crate::api::runs::validate_run(run(false), true).unwrap();
    assert_eq!(validated.runtime_probes, 1);
    let error = crate::api::runs::validate_run(run(true), true)
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("symmetry_quotient") && error.contains("'coupled'"),
        "{error}"
    );
}

#[test]
fn configurations_roundtrip_with_their_defaults() {
    let minimal: EvaluatorConfig = toml::from_str(
        "kind = 'symmetry_quotient'\nchild = { kind = 'unit', continuous_dims = 5 }",
    )
    .unwrap();
    let EvaluatorConfig::SymmetryQuotient { params } = &minimal else {
        panic!()
    };
    assert_eq!(params.symmetry(), SymmetryMode::None);
    assert_eq!(params.axis(), None);
    assert!(!params.projective_scale());
    assert_eq!(params.radial_scale(), 1.0);
    assert_eq!(params.sphere_map(), SymmetrySphereMap::ExactMeasure);
    let verify = params.verify();
    assert!(verify.enabled);
    assert_eq!((verify.samples, verify.rtol, verify.atol), (3, 1e-8, 0.0));
    assert_eq!(verify.max_branches, 64);
    assert!(!verify.allow_partial_branches && !verify.allow_zero_probes);
    assert_eq!(verify.seed.to_be_bytes(), *b"SYMQUOTI");
    assert_eq!(minimal.resolve_domain().unwrap(), Domain::continuous(5));

    for (card, axis) in [
        ("", "z"),
        ("axis = 'x'\nprojective_scale = true", "x"),
        (
            "axis = [1, 2, -3.5]\nradial_scale = 2\nsphere_map = 'smooth_angles'",
            "",
        ),
        (
            "verify = { enabled = false, samples = 0, max_branches = 0, rtol = 0.0, seed = 7 }",
            "z",
        ),
        (
            "verify = { max_branches = 7, allow_partial_branches = true, allow_zero_probes = true }",
            "z",
        ),
    ] {
        let config: EvaluatorConfig = toml::from_str(&format!(
            "kind = 'symmetry_quotient'\nsymmetry = 'so2'\n{card}\n\
             child = {{ kind = 'unit', continuous_dims = 6 }}"
        ))
        .unwrap();
        let stored = serde_json::to_value(&config).unwrap();
        assert_eq!(stored["kind"], "symmetry_quotient");
        if !axis.is_empty() {
            assert_eq!(stored["axis"], axis);
        }
        assert_eq!(
            serde_json::from_value::<EvaluatorConfig>(stored).unwrap(),
            config
        );
        let written = toml::to_string(&config).unwrap();
        assert_eq!(
            toml::from_str::<EvaluatorConfig>(&written).unwrap(),
            config,
            "{written}"
        );
    }
}

#[test]
fn documented_cards_are_valid() {
    let guide = concat!(env!("CARGO_MANIFEST_DIR"), "/docs/symmetry-quotient.md");
    let guide = std::fs::read_to_string(guide).unwrap();
    let configs: Vec<EvaluatorConfig> = (guide.split("```toml\n").skip(1))
        .map(|block| block.split("```").next().unwrap())
        .map(|card| {
            let card: toml::Table = card.parse().unwrap_or_else(|err| panic!("{card}: {err}"));
            (card["evaluator"].clone().try_into()).unwrap_or_else(|err| panic!("{card}: {err}"))
        })
        .collect();
    let [symbolic, native] = &configs[..] else {
        panic!("{} cards", configs.len())
    };
    assert!(native.gammaloop_params().unwrap().momentum_space);
    let EvaluatorConfig::SymmetryQuotient { params } = symbolic else {
        panic!()
    };
    assert_eq!(params.axis(), Some(SymmetryAxis::Named(NamedAxis::Z)));
    assert_eq!(params.verify(), &SymmetryVerificationConfig::default());
    #[cfg(feature = "symbolica")]
    assert_eq!(
        symbolic.build().unwrap().domain(),
        Domain::continuous(3 * 2 - 1)
    );
}

#[test]
fn invalid_configurations_are_rejected_with_a_reason() {
    let unit = "child = { kind = 'unit', continuous_dims = 6 }";
    let gammaloop = |settings: &str| {
        format!("symmetry = 'so3'\nchild = {{ kind = 'gammaloop', state_folder = 's'{settings} }}")
    };
    let component = |projection: &str| {
        gammaloop(&format!(
            ", momentum_space = true, observable_components = \
             {{ c = {{ observable = 'h', bins = [[0, 1.0]], projection = '{projection}' }} }}"
        ))
    };
    for (card, message) in [
        (
            format!("symmetry = 'so3'\naxis = 'z'\n{unit}"),
            "axis applies to",
        ),
        (format!("axis = 'z'\n{unit}"), "axis applies to"),
        (
            format!("symmetry = 'so2'\naxis = [0, 0, 0]\n{unit}"),
            "nonzero vector",
        ),
        (
            format!("symmetry = 'so2'\naxis = [0, nan, 1]\n{unit}"),
            "nonzero vector",
        ),
        (
            format!("symmetry = 'so2'\naxis = 'w'\n{unit}"),
            "a symmetry axis is",
        ),
        (
            format!("symmetry = 'so2'\naxis = [1, 2]\n{unit}"),
            "a symmetry axis is",
        ),
        (format!("symmetry = 'o3'\n{unit}"), "o3"),
        (format!("sphere_map = 'linear'\n{unit}"), "linear"),
        (format!("radial_scale = 0\n{unit}"), "radial_scale"),
        (format!("radial_scale = -1.0\n{unit}"), "radial_scale"),
        (format!("radial_scale = inf\n{unit}"), "radial_scale"),
        (
            format!("verify = {{ samples = 0 }}\n{unit}"),
            "verify.samples",
        ),
        (
            format!("verify = {{ max_branches = 0 }}\n{unit}"),
            "verify.max_branches",
        ),
        (format!("verify = {{ rtol = -1.0 }}\n{unit}"), "verify.rtol"),
        (format!("verify = {{ atol = nan }}\n{unit}"), "verify.atol"),
        (format!("verify = {{ sample = 2 }}\n{unit}"), "sample"),
        (format!("symetry = 'so3'\n{unit}"), "symetry"),
        ("symmetry = 'so3'".into(), "child"),
        (
            format!("child = {{ kind = 'symmetry_quotient', {unit} }}"),
            "cannot wrap another",
        ),
        (gammaloop(""), "momentum_space = true"),
        (component("abs_sq"), "abs_sq projection"),
    ] {
        let card = format!("kind = 'symmetry_quotient'\n{card}");
        let error = match toml::from_str::<EvaluatorConfig>(&card) {
            Ok(_) => panic!("accepted {card}"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains(message), "{card}: {error}");
    }
    for projection in ["real", "abs"] {
        let card = format!("kind = 'symmetry_quotient'\n{}", component(projection));
        toml::from_str::<EvaluatorConfig>(&card).unwrap_or_else(|err| panic!("{card}: {err}"));
    }
    // Nothing is mapped or rescaled without a symmetry.
    toml::from_str::<EvaluatorConfig>(
        "kind = 'symmetry_quotient'\nchild = { kind = 'gammaloop', state_folder = 's' }",
    )
    .unwrap();
}

#[test]
fn a_wrapped_gammaloop_state_is_found_like_a_direct_one() {
    let card = |folder: &str| {
        format!(
            "kind = 'symmetry_quotient'\nsymmetry = 'so3'\nchild = {{ kind = 'gammaloop', \
             momentum_space = true, state_folder = '{folder}' }}"
        )
    };
    let mut config: EvaluatorConfig = toml::from_str(&card("/missing/recorded")).unwrap();
    assert_eq!(
        config.gammaloop_params().unwrap().state_folder,
        std::path::Path::new("/missing/recorded")
    );
    // The child's state is fingerprinted, so a missing one is an error.
    assert!(ValidationResources::default().include(&config).is_err());
    assert!(!config.needs_discovery());
    assert!(config.set_gammaloop_state_folder("/missing/other".into()));
    assert_eq!(config, toml::from_str(&card("/missing/other")).unwrap());

    let mut other = EvaluatorConfig::SymmetryQuotient {
        params: params("symmetry = 'so3'"),
    };
    assert!(other.gammaloop_params().is_none());
    assert!(!other.set_gammaloop_state_folder("/missing/other".into()));
    assert_eq!(other.process_restart_reason().unwrap(), None);
    assert!(other.state_warnings(None).is_empty());
    ValidationResources::default().include(&other).unwrap();
}
