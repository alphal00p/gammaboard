//! Coordinates on momentum space modulo rotations and an overall scale.
//!
//! Write `K = (k₁, …, k_L) ∈ R^N`, `N = 3L`. A rotation group `G` acts on all momenta
//! together, and every orbit meets a slice on which the remaining coordinates form a
//! Euclidean cone `y ∈ R^d` with `|y| = |K|`. Integrating over the orbit leaves a
//! monomial weight `w(y)`:
//!
//! | `G` | `d` | `y` | slice | `w` |
//! | --- | --- | --- | --- | --- |
//! | trivial | `3L` | `K` | everything | `1` |
//! | `SO(2)` | `3L − 1` | `(z₁, k₂, …, k_L, ρ₁)` | `k₁ = ρ₁ e₁ + z₁ a` | `2π ρ₁` |
//! | `SO(3)`, `L = 1` | `1` | `(r₁)` | `k₁ = (0, 0, r₁)` | `4π r₁²` |
//! | `SO(3)`, `L ≥ 2` | `3L − 3` | `(r₁, z₂, k₃, …, k_L, ρ₂)` | `k₁ = (0, 0, r₁)`, `k₂ = (ρ₂, 0, z₂)` | `8π² r₁² ρ₂` |
//!
//! In hyperspherical angles `y_j = R cos φ_j ∏_{i<j} sin φ_i`, with the remaining
//! `y_{d−1} = R ∏ sin φ_i`, each weight factorizes into one density per angle. The
//! coordinate `y_{d−1} ≥ 0` of a nontrivial group needs no periodic angle, so the unit
//! cube charts the quotient without an artificial boundary inside it.

use super::SymmetrySphereMap;
use std::f64::consts::{FRAC_1_SQRT_2, FRAC_PI_2, PI, TAU};

/// Rotations acting on all momenta together.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Group {
    Trivial,
    /// Rotations about the third vector of a right-handed orthonormal frame.
    Axial([[f64; 3]; 3]),
    Rotations,
}

impl Group {
    /// Rotations about `axis`, or `None` unless it is finite and nonzero.
    pub(super) fn axial(axis: [f64; 3]) -> Option<Self> {
        // Divide by the largest component first, so that squares cannot overflow.
        let largest = axis.iter().fold(0.0, |m: f64, x| m.max(x.abs()));
        if !axis.iter().all(|x| x.is_finite()) || largest == 0.0 {
            return None;
        }
        let axis = normalized(axis.map(|x| x / largest));
        // The reference vector follows the dominant direction cyclically. It gives
        // (x, y, z), (y, z, x) and (z, x, y) for the axes z, x and y.
        let dominant = (1..3).fold(0, |i, j| if axis[j].abs() > axis[i].abs() { j } else { i });
        let (next, after) = ((dominant + 1) % 3, (dominant + 2) % 3);
        let mut reference = [0.0; 3];
        reference[if axis[after].abs() < axis[next].abs() {
            after
        } else {
            next
        }] = 1.0;
        let along = dot(reference, axis);
        let first = normalized([0, 1, 2].map(|i| reference[i] - along * axis[i]));
        Some(Self::Axial([first, cross(axis, first), axis]))
    }
}

pub(super) fn dot(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub(super) fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalized(v: [f64; 3]) -> [f64; 3] {
    let norm = dot(v, v).sqrt();
    v.map(|x| x / norm)
}

/// The quotient to chart and the maps charting it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Quotient {
    pub(super) group: Group,
    /// Also divide by the overall scale, evaluating on the sphere `|K| = radial_scale`.
    pub(super) projective: bool,
    pub(super) radial_scale: f64,
    pub(super) sphere_map: SymmetrySphereMap,
}

impl Quotient {
    /// Whether any coordinate is removed. Otherwise the child is passed through.
    pub(super) fn is_active(&self) -> bool {
        self.projective || self.group != Group::Trivial
    }

    /// Dimension of the cone of `loops ≥ 1` momenta.
    fn cone_dims(&self, loops: usize) -> usize {
        match self.group {
            Group::Trivial => 3 * loops,
            Group::Axial(_) => 3 * loops - 1,
            Group::Rotations if loops == 1 => 1,
            Group::Rotations => 3 * loops - 3,
        }
    }

    /// Unit-cube coordinates charting the quotient of `loops ≥ 1` momenta: one per
    /// angle, and one for the radius unless the scale is divided out.
    pub(super) fn reduced_dims(&self, loops: usize) -> usize {
        self.cone_dims(loops) - usize::from(self.projective)
    }

    /// The constant factors of the density for `loops ≥ 1` momenta, or `None` if the
    /// measure of the whole sphere, or its density at the origin, is not representable.
    pub(super) fn normalization(&self, loops: usize) -> Option<Normalization> {
        let dims = loops.checked_mul(3)?;
        let (volume, area) = (
            self.radial_scale.powi(i32::try_from(dims).ok()?),
            unit_sphere_area(dims),
        );
        let log_volume = dims as f64 * self.radial_scale.ln();
        let log_measure = log_volume + log_unit_sphere_area(dims);
        // The product is precise to rounding. For many momenta one factor leaves the
        // range of numbers although their product does not.
        let measure = if volume.is_normal() && area.is_normal() {
            volume * area
        } else {
            log_measure.exp()
        };
        let smallest = if self.projective {
            measure
        } else {
            measure / dims as f64
        };
        (measure.is_normal() && smallest.is_normal()).then_some(Normalization {
            measure,
            log_measure,
            log_volume,
        })
    }

    /// Inverts [`Self::reduced_dims`], which is strictly increasing in `loops`.
    pub(super) fn loops(&self, reduced: usize) -> Option<usize> {
        // Between zero and four of the 3L coordinates are removed.
        (reduced.div_ceil(3).max(1)..=reduced / 3 + 2)
            .find(|&loops| self.reduced_dims(loops) == reduced)
    }
}

/// The constant factors of the density.
#[derive(Debug, Clone, Copy)]
pub(super) struct Normalization {
    /// `radial_scale^N` times the area of the unit sphere in `R^N`, the constant density
    /// of [`SymmetrySphereMap::ExactMeasure`] without a radius.
    measure: f64,
    log_measure: f64,
    /// Logarithm of `radial_scale^N`, which may itself be out of range. It multiplies
    /// the density of [`SymmetrySphereMap::SmoothAngles`].
    log_volume: f64,
}

/// A point of the cone.
struct ConePoint {
    /// The coordinates `y_j`, including the radius.
    cone: Vec<f64>,
    /// Logarithm of the density of the sphere's area integrated over its orbit, for
    /// [`SymmetrySphereMap::SmoothAngles`]. A product over many angles leaves the range of
    /// numbers long before its product with the radial density does.
    log_density: f64,
    /// Whether a factor of that density is zero, because its coordinate is zero or one.
    exact_zero: bool,
}

/// One angle `φ` of the unit sphere, with density `cos^κ φ sin^m φ`.
#[derive(Debug, Clone, Copy)]
enum Angle {
    /// `φ ∈ [0, π]`, `κ = 0`, `m ≥ 1`.
    Polar(Quadrant),
    /// `φ ∈ [0, π/2]`, `κ = 2`, `m ≥ 2`.
    SquaredCosine(Quadrant),
    /// `φ ∈ [0, 2π)`, `κ = m = 0`.
    Periodic,
}

/// A chart of the quotient of `loops` momenta by the unit cube.
#[derive(Debug, Clone)]
pub(super) struct QuotientMap {
    quotient: Quotient,
    loops: usize,
    normalization: Normalization,
    angles: Vec<Angle>,
}

impl QuotientMap {
    /// The chart for `loops ≥ 1` momenta, or `None` without a [`Quotient::normalization`].
    pub(super) fn new(quotient: Quotient, loops: usize) -> Option<Self> {
        let normalization = quotient.normalization(loops)?;
        // Angle j of R^d has the density sin^(d−2−j); a nontrivial weight adds the
        // factor ρ = R ∏ sin φ_i, and SO(3) the factor r₁² = R² cos² φ₀.
        let count = quotient.cone_dims(loops) - 1;
        let angles = (0..count)
            .map(|j| match quotient.group {
                Group::Trivial if j + 1 == count => Angle::Periodic,
                Group::Trivial => Angle::Polar(Quadrant::new(0, count - 1 - j)),
                Group::Rotations if j == 0 => Angle::SquaredCosine(Quadrant::new(2, count)),
                _ => Angle::Polar(Quadrant::new(0, count - j)),
            })
            .collect();
        Some(Self {
            quotient,
            loops,
            normalization,
            angles,
        })
    }

    /// The momenta at `u` and the density of `d^N K` integrated over their orbit.
    pub(super) fn map(&self, u: &[f64]) -> Result<(Vec<f64>, f64), String> {
        let expected = self.quotient.reduced_dims(self.loops);
        if u.len() != expected {
            return Err(format!("expected {expected} coordinates, got {}", u.len()));
        }
        if let Some((i, x)) = (u.iter().enumerate()).find(|(_, x)| !(0.0..=1.0).contains(*x)) {
            return Err(format!("coordinate {i} = {x} is outside the unit interval"));
        }
        let (radius, complement, angles) = if self.quotient.projective {
            (self.quotient.radial_scale, None, u)
        } else {
            let (radius, complement) = self.radius(u[0])?;
            (radius, Some(complement), &u[1..])
        };
        let point = self.cone_point(angles, radius);
        let jacobian = match self.quotient.sphere_map {
            SymmetrySphereMap::ExactMeasure => self.radial_density(complement),
            SymmetrySphereMap::SmoothAngles if point.exact_zero => 0.0,
            // One exponential of the whole density: no partial product can be lost.
            SymmetrySphereMap::SmoothAngles => {
                let log_radial = self.log_radial_density(self.normalization.log_volume, complement);
                (log_radial + point.log_density).exp()
            }
        };
        if jacobian == 0.0 && !point.exact_zero {
            return Err(format!(
                "the Jacobian underflows at radius {radius}, as a product over {} angles",
                angles.len()
            ));
        }
        if !jacobian.is_finite() {
            let cause = match complement {
                Some(_) => format!(
                    ": the radial coordinate {} is too close to one for radial_scale {}",
                    u[0], self.quotient.radial_scale
                ),
                None => String::new(),
            };
            return Err(format!("the Jacobian overflows at radius {radius}{cause}"));
        }
        Ok((self.momenta(&point.cone), jacobian))
    }

    /// `R = s t/(1 − t)` with `t = u^(1/N)`, and the complement `1 − t`.
    pub(super) fn radius(&self, u: f64) -> Result<(f64, f64), String> {
        if u >= 1.0 {
            return Err("the radial coordinate 1 is the boundary |K| = ∞".into());
        }
        if u == 0.0 {
            return Ok((0.0, 1.0));
        }
        let log_t = u.ln() / (3.0 * self.loops as f64);
        // 1 − t without cancellation, also for the largest u below one.
        let complement = -log_t.exp_m1();
        let radius = self.quotient.radial_scale * (log_t.exp() / complement);
        if !radius.is_finite() {
            return Err(format!(
                "the radial coordinate {u} is too close to one for radial_scale {}: the radius \
                 overflows",
                self.quotient.radial_scale
            ));
        }
        Ok((radius, complement))
    }

    /// `R^(N−1) dR/du = s^N / (N (1 − t)^(N+1))` at the `complement` `1 − t`, with the
    /// [measure](Normalization::measure) in place of `s^N`. Only that constant remains if
    /// the scale is divided out. Matching the volume element keeps the density finite and
    /// nonzero at `u = 0`.
    fn radial_density(&self, complement: Option<f64>) -> f64 {
        let Normalization {
            measure,
            log_measure,
            ..
        } = self.normalization;
        let Some(base) = complement else {
            return measure;
        };
        let power = base.powi(3 * self.loops as i32 + 1);
        if power.is_normal() {
            measure / (3.0 * self.loops as f64 * power)
        } else {
            self.log_radial_density(log_measure, complement).exp()
        }
    }

    /// Logarithm of the radial density with `log_factor` in place of `ln s^N`.
    fn log_radial_density(&self, log_factor: f64, complement: Option<f64>) -> f64 {
        complement.map_or(log_factor, |complement| {
            let dims = 3.0 * self.loops as f64;
            log_factor - dims.ln() - (dims + 1.0) * complement.ln()
        })
    }

    /// The point at angular coordinates `u` on the sphere of the given `radius`.
    fn cone_point(&self, u: &[f64], radius: f64) -> ConePoint {
        let mut cone = Vec::with_capacity(u.len() + 1);
        let mut sines = Sines::new(radius);
        let mut log_density = match self.quotient.group {
            // The periodic angle contributes its own range.
            Group::Trivial => 0.0,
            Group::Axial(_) => TAU.ln(),
            Group::Rotations if self.loops == 1 => (4.0 * PI).ln(),
            Group::Rotations => (8.0 * PI * PI).ln(),
        };
        let mut exact_zero = false;
        let exact = self.quotient.sphere_map == SymmetrySphereMap::ExactMeasure;
        for (angle, &u) in self.angles.iter().zip(u) {
            // The logarithm of |sin φ|, the range of the angle and the logarithm of its
            // density, whose product the exact inverse cumulative distributions flatten.
            // Only the coordinate itself tells the boundary, where the density is zero,
            // from a density that is lost.
            let (sin, cos, log_sin, density) = match angle {
                Angle::Polar(quadrant) if exact => {
                    let (sin, cos) = quadrant.invert_half_turn(u);
                    (sin, cos, sin.ln(), None)
                }
                Angle::SquaredCosine(quadrant) if exact => {
                    let (sin, cos) = quadrant.invert(u, 1.0 - u);
                    (sin, cos, sin.ln(), None)
                }
                Angle::Polar(quadrant) => {
                    let (sin, cos) = sin_cos_pi(u);
                    let log_sin = log_sin(PI, u.min(1.0 - u), sin);
                    exact_zero |= u == 0.0 || u == 1.0;
                    let density = (PI, quadrant.log_density(log_sin, cos));
                    (sin, cos, log_sin, Some(density))
                }
                Angle::SquaredCosine(quadrant) => {
                    // Half of the smallest coordinates would be rounded, or zero. The
                    // other end is safe, since 1 − u is exact and at least 2^−53 there.
                    let (sin, cos) = if u < SMALL_ANGLE {
                        (FRAC_PI_2 * u, 1.0)
                    } else {
                        sin_cos_pi(u / 2.0)
                    };
                    let log_sin = log_sin(FRAC_PI_2, u, sin);
                    exact_zero |= u == 0.0 || u == 1.0;
                    let density = (FRAC_PI_2, quadrant.log_density(log_sin, cos));
                    (sin, cos, log_sin, Some(density))
                }
                Angle::Periodic => {
                    let (sin, cos) = if u <= 0.5 {
                        sin_cos_pi(2.0 * u)
                    } else {
                        let (sin, cos) = sin_cos_pi(2.0 * (1.0 - u));
                        (-sin, cos)
                    };
                    let log_sin = log_sin(TAU, u.min(1.0 - u), sin.abs());
                    (sin, cos, log_sin, Some((TAU, 0.0)))
                }
            };
            if let Some((range, log)) = density {
                log_density += range.ln() + log;
            }
            cone.push(sines.times(cos));
            sines.push(sin, log_sin);
        }
        cone.push(sines.times(1.0));
        ConePoint {
            cone,
            log_density,
            exact_zero,
        }
    }

    /// Embeds a point of the cone as momenta on the slice.
    fn momenta(&self, cone: &[f64]) -> Vec<f64> {
        let mut momenta = Vec::with_capacity(3 * self.loops);
        match (self.quotient.group, cone) {
            (Group::Axial([first, _, axis]), [along, rest @ .., across]) => {
                momenta.extend((0..3).map(|i| across * first[i] + along * axis[i]));
                momenta.extend(rest);
            }
            (Group::Rotations, [first, along, rest @ .., across]) => {
                momenta.extend([0.0, 0.0, *first, *across, 0.0, *along]);
                momenta.extend(rest);
            }
            (Group::Rotations, [first]) => momenta.extend([0.0, 0.0, *first]),
            _ => momenta.extend(cone),
        }
        momenta
    }
}

/// The product `R ∏ sin φ_i` over the angles so far.
///
/// The product of the sines alone may be subnormal or zero although the radius brings it
/// back to ordinary size. Its logarithm, which includes the radius, then replaces it.
struct Sines {
    radius: f64,
    product: f64,
    /// Logarithm of `radius · |product|`, which is `−∞` if a factor is exactly zero.
    log: f64,
}

impl Sines {
    fn new(radius: f64) -> Self {
        Self {
            radius,
            product: 1.0,
            log: radius.ln(),
        }
    }

    fn push(&mut self, sin: f64, log_sin: f64) {
        self.product *= sin;
        self.log += log_sin;
    }

    /// `R cos φ ∏ sin φ_i`, rounded to a few units in the last place as long as the product
    /// of the angular factors is a normal number. Then so was every partial product, as no
    /// factor exceeds one.
    fn times(&self, cos: f64) -> f64 {
        let unit = self.product * cos;
        if unit.is_normal() {
            self.radius * unit
        } else {
            // Also an underflowed product has the right sign.
            (self.log + cos.abs().ln()).exp().copysign(unit)
        }
    }
}

/// Area `2π^(n/2)/Γ(n/2)` of the unit sphere in `R^n`, `n ≥ 1`.
pub(super) fn unit_sphere_area(dims: usize) -> f64 {
    let (first, start) = if dims % 2 == 1 { (2.0, 3) } else { (TAU, 4) };
    (start..=dims)
        .step_by(2)
        .fold(first, |area, n| area * (TAU / (n - 2) as f64))
}

/// Logarithm of [`unit_sphere_area`], which itself underflows for some 150 momenta.
pub(super) fn log_unit_sphere_area(dims: usize) -> f64 {
    let (first, start) = if dims % 2 == 1 { (2.0, 3) } else { (TAU, 4) };
    (start..=dims)
        .step_by(2)
        .fold(f64::ln(first), |log, n| log + (TAU / (n - 2) as f64).ln())
}

/// `(sin πx, cos πx)` for `x ∈ [0, 1]`, exact at multiples of one half.
fn sin_cos_pi(x: f64) -> (f64, f64) {
    let folded = x.min(1.0 - x);
    let (sin, cos) = if folded <= 0.25 {
        (PI * folded).sin_cos()
    } else {
        let (cos, sin) = (PI * (0.5 - folded)).sin_cos();
        (sin, cos)
    };
    (sin, if x > 0.5 { -cos } else { cos })
}

/// Coordinates below this give angles whose sine is the angle to all digits.
const SMALL_ANGLE: f64 = 1e-150;

/// `ln sin(range · x)` for `x ∈ [0, 1/2]` or, with `range = π/2`, `x ∈ [0, 1]`, where `sin`
/// is that sine. A subnormal product `range · x` has lost digits, which `ln x` keeps.
fn log_sin(range: f64, x: f64, sin: f64) -> f64 {
    if x < SMALL_ANGLE {
        range.ln() + x.ln()
    } else {
        sin.ln()
    }
}

/// The density `cos^κ φ sin^m φ` on `[0, π/2]`, `κ ∈ {0, 2}`, `m ≥ 1`.
///
/// Its cumulative integral is a sum of terms of one sign in `s = sin φ` up to the
/// split, and in `c = cos φ` beyond it. Each side solves for the smaller of its own
/// mass and the complement's, so neither end of the quadrant loses relative precision.
#[derive(Debug, Clone, Copy)]
pub(super) struct Quadrant {
    cosine_power: usize,
    sine_power: usize,
    mass: f64,
    /// `sin φ` at the split and the fraction of the mass below it.
    split: f64,
    fraction_below: f64,
}

impl Quadrant {
    pub(super) fn new(cosine_power: usize, sine_power: usize) -> Self {
        debug_assert!(matches!(cosine_power, 0 | 2) && sine_power > 0);
        let sine_integral = sine_power_integral(sine_power);
        let mass = match cosine_power {
            0 => sine_integral / 2.0,
            _ => sine_integral / (2.0 * (sine_power + 2) as f64),
        };
        // Beyond the split the density in cos φ is at least sin^(m−1) φ ≥ 2^−5, so
        // rounding of the mass is amplified by a small factor only. This is φ = π/4
        // for every m ≤ 11, that is for L ≤ 4.
        let split = (-5.0 / (sine_power.max(2) - 1) as f64)
            .exp2()
            .max(FRAC_1_SQRT_2);
        let mut quadrant = Self {
            cosine_power,
            sine_power,
            mass,
            split,
            fraction_below: 0.0,
        };
        // Both masses fall only like a power of m, and are normal numbers for any m.
        quadrant.fraction_below = quadrant.mass_below_sine(split) / mass;
        quadrant
    }

    /// Logarithm of the density at `ln sin φ` and `cos φ`.
    fn log_density(&self, log_sin: f64, cos: f64) -> f64 {
        let sines = self.sine_power as f64 * log_sin;
        match self.cosine_power {
            0 => sines,
            power => sines + power as f64 * cos.ln(),
        }
    }

    /// Inverts the cumulative distribution of `sin^m φ` on the half turn `[0, π]`.
    /// Returns `(sin φ, cos φ)`.
    pub(super) fn invert_half_turn(&self, u: f64) -> (f64, f64) {
        if self.sine_power == 1 {
            return (2.0 * (u * (1.0 - u)).max(0.0).sqrt(), 1.0 - 2.0 * u);
        }
        // Folding is exact: 1 − u has no rounding error for u ≥ 1/2.
        let tail = u.min(1.0 - u);
        let (sin, cos) = self.invert(2.0 * tail, 1.0 - 2.0 * tail);
        (sin, if u > 0.5 { -cos } else { cos })
    }

    /// `(sin φ, cos φ)` at the angle with the fraction `below` of the mass below it
    /// and `above = 1 − below` above it. The product of a tiny fraction with the mass can
    /// underflow although its root, the angle, is of ordinary size, so it is never formed.
    pub(super) fn invert(&self, below: f64, above: f64) -> (f64, f64) {
        if below == 0.0 {
            return (0.0, 1.0);
        }
        if above == 0.0 {
            return (1.0, 0.0);
        }
        if below <= self.fraction_below {
            let power = self.sine_power + 1;
            let sin = solve(power, [below, self.mass], self.split, |s| {
                let weight = ((1.0 - s) * (1.0 + s)).sqrt();
                let density = if self.cosine_power == 0 {
                    1.0 / weight
                } else {
                    weight
                };
                (self.scaled_below(s), density)
            });
            (sin, complementary(sin))
        } else {
            let power = self.cosine_power + 1;
            let bound = complementary(self.split);
            let cos = solve(power, [above, self.mass], bound, |c| self.scaled_above(c));
            (complementary(cos), cos)
        }
    }

    /// The mass `∫₀^s x^m (1 − x²)^((κ−1)/2) dx` below `sin φ = s`.
    pub(super) fn mass_below_sine(&self, s: f64) -> f64 {
        let power = self.sine_power + 1;
        s.powi(power as i32) * self.scaled_below(s) / power as f64
    }

    /// The mass `∫₀^c y^κ (1 − y²)^((m−1)/2) dy` above `cos φ = c`.
    #[cfg(test)]
    pub(super) fn mass_above_cosine(&self, c: f64) -> f64 {
        let power = self.cosine_power + 1;
        c.powi(power as i32) * self.scaled_above(c).0 / power as f64
    }

    #[cfg(test)]
    pub(super) fn mass(&self) -> f64 {
        self.mass
    }

    /// [`Self::mass_below_sine`] relative to its leading term.
    fn scaled_below(&self, s: f64) -> f64 {
        scaled_binomial_integral(self.sine_power + 1, self.cosine_power, s * s)
    }

    /// [`Self::mass_above_cosine`] relative to its leading term, and the density
    /// relative to its own. Integrating the derivative of `y^(κ+1) (1 − y²)^p` gives
    /// `(κ + 1 + 2p) M_p = c^(κ+1) (1 − c²)^p + 2p M_(p−1)`, whose terms are positive.
    fn scaled_above(&self, c: f64) -> (f64, f64) {
        let leading = (self.cosine_power + 1) as f64;
        let weight = (1.0 - c) * (1.0 + c);
        let (mut scaled, mut density, mut twice_p) = if self.sine_power % 2 == 1 {
            (1.0, 1.0, 0)
        } else {
            // p = −1/2 is the series of (1 − y²)^(−1/2).
            let scaled = scaled_binomial_integral(self.cosine_power + 1, 0, c * c);
            let density = weight.sqrt();
            let first = (leading * density + scaled) / (leading + 1.0);
            (first, density, 1)
        };
        while twice_p + 1 < self.sine_power {
            twice_p += 2;
            density *= weight;
            let twice_p = twice_p as f64;
            scaled = (leading * density + twice_p * scaled) / (leading + twice_p);
        }
        (scaled, density)
    }
}

/// `cos φ` at `sin φ = x` in the first quadrant, or the reverse. Never NaN, also if
/// rounding takes `x` beyond one.
pub(super) fn complementary(x: f64) -> f64 {
    ((1.0 - x) * (1.0 + x)).max(0.0).sqrt()
}

/// `∫₀^π sin^m φ dφ`.
fn sine_power_integral(power: usize) -> f64 {
    let (first, start) = if power % 2 == 1 { (2.0, 3) } else { (PI, 2) };
    (start..=power)
        .step_by(2)
        .fold(first, |integral, m| integral * ((m - 1) as f64 / m as f64))
}

/// `n x^(−n) ∫₀^x t^(n−1) (1 − t²)^((κ−1)/2) dt` at `x² = square`, by expanding the
/// binomial. Every term is positive for `κ = 0`. For `κ = 2` only the first one is, and
/// the sum keeps at least the fraction `√(1 − x²)` of it.
fn scaled_binomial_integral(power: usize, cosine_power: usize, square: f64) -> f64 {
    let n = power as f64;
    let offset = (1 + cosine_power) as f64;
    let (mut coefficient, mut sum) = (1.0, 1.0);
    let mut twice_k = 0.0;
    loop {
        twice_k += 2.0;
        coefficient *= (twice_k - offset) / twice_k * square;
        let term = coefficient * (n / (n + twice_k));
        sum += term;
        // The ratio of consecutive terms is below `square`, which bounds the tail.
        if term.abs() * square <= f64::EPSILON / 8.0 * (1.0 - square) * sum {
            return sum;
        }
    }
}

/// Solves `x^n scaled(x)/n = fraction · mass` for `x ∈ [0, bound]`, where `integral`
/// returns `scaled(x)` and the integrand relative to `x^(n−1)`, both one at `x = 0`.
///
/// Newton's method acts on `(n · integral)^(1/n)`, which is nearly linear in `x`, so it
/// needs few steps for every power and never forms an underflowing one. The root of each
/// factor of the target is of ordinary size, also for the smallest positive fraction.
/// Rounding of the target or of the last step cannot move the result out of its bracket.
pub(super) fn solve(
    power: usize,
    [fraction, mass]: [f64; 2],
    bound: f64,
    integral: impl Fn(f64) -> (f64, f64),
) -> f64 {
    let exponent = 1.0 / power as f64;
    let root = fraction.powf(exponent) * (power as f64 * mass).powf(exponent);
    if root == 0.0 {
        return 0.0;
    }
    let (mut low, mut high) = (0.0, bound);
    let mut x = root.min(bound);
    for _ in 0..100 {
        let (scaled, density) = integral(x);
        let residual = root / (x * scaled.powf(exponent)) - 1.0;
        let next = x * (1.0 + residual * (scaled / density));
        // The remaining error is quadratic in the step.
        if residual.abs() < 1e-11 {
            return next.clamp(low, high);
        }
        if residual > 0.0 {
            low = x;
        } else {
            high = x;
        }
        x = if low < next && next < high {
            next
        } else {
            0.5 * (low + high)
        };
    }
    x
}
