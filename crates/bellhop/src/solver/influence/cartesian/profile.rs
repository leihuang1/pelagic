//! The only profile-dependent operations in the Cartesian depth loops.
use super::{PI, RayState};

#[derive(Clone, Copy)]
pub(super) enum Edge {
    Miss,
    Uncertain,
}

#[inline(always)]
#[allow(clippy::inline_always)]
pub(super) fn interior(diff: f64, margin: f64) -> Result<f64, Edge> {
    if diff <= -margin {
        Err(Edge::Miss)
    } else if diff > margin {
        Ok(diff)
    } else {
        Err(Edge::Uncertain)
    }
}

/// Keep the far-field `exp`, divisions and separate tolerance off the near-field path.
#[inline(never)]
pub(super) fn gaussian_far_field_sample(
    base: f64,
    abs_q: f64,
    geometric: f64,
    distance: f64,
    coherent_err: f64,
) -> (f64, f64) {
    let ratio = distance / geometric;
    let constant = base / abs_q.sqrt();
    let amplitude = constant * (-0.5 * ratio * ratio).exp();
    (amplitude, amplitude.abs() * coherent_err)
}

pub(super) trait BeamProfile: Copy {
    const IS_HAT: bool;
    const CUTOFF: f64;
    fn normalization() -> f64;
    fn new(previous: &RayState, current: &RayState, frequency: f64) -> Self;
    fn floor(self) -> f64 {
        0.0
    }
    fn inv_floor(self) -> f64 {
        0.0
    }
    fn width(self, geometric: f64) -> f64;
    fn exact_weight(self, q0: f64, q: f64, width: f64, distance: f64) -> f64;
    /// Amplitude and the scale for the absolute error envelope. A Hat can
    /// have arbitrarily small weight at the edge: its scale is the *unweighted* constant.
    fn fast_sample(
        self,
        base: f64,
        abs_q: f64,
        geometric: f64,
        distance: f64,
        margin: f64,
    ) -> Result<(f64, f64), Edge>;
}

#[derive(Clone, Copy)]
pub(super) struct Hat;

impl BeamProfile for Hat {
    const IS_HAT: bool = true;
    const CUTOFF: f64 = 1.0;
    fn normalization() -> f64 {
        1.0
    }
    fn new(_: &RayState, _: &RayState, _: f64) -> Self {
        Self
    }
    fn width(self, geometric: f64) -> f64 {
        geometric
    }
    fn exact_weight(self, _: f64, _: f64, radius: f64, distance: f64) -> f64 {
        (radius - distance) / radius
    }
    fn fast_sample(
        self,
        base: f64,
        abs_q: f64,
        geometric: f64,
        distance: f64,
        margin: f64,
    ) -> Result<(f64, f64), Edge> {
        let diff = interior(geometric - distance, margin)?;
        let constant = base / abs_q.sqrt();
        Ok((constant * (diff / geometric), constant.abs()))
    }
}

#[derive(Clone, Copy)]
pub(super) struct Gaussian {
    floor: f64,
    inv_floor: f64,
}

impl BeamProfile for Gaussian {
    const IS_HAT: bool = false;
    // The plan's error constants and 3.3e-4 lower bound on the exponential assume 4 sigma.
    const CUTOFF: f64 = 4.0;
    fn normalization() -> f64 {
        (2.0 * PI).sqrt()
    }
    fn new(previous: &RayState, current: &RayState, frequency: f64) -> Self {
        let wavelength = previous.speed_mps / frequency;
        // The reference near-field coefficient is a default-real literal.
        let floor =
            (f64::from(0.2_f32) * frequency * current.travel_time_s.re).min(PI * wavelength);
        Self {
            floor,
            inv_floor: if floor > 0.0 { 1.0 / floor } else { 0.0 },
        }
    }
    fn floor(self) -> f64 {
        self.floor
    }
    fn inv_floor(self) -> f64 {
        self.inv_floor
    }
    fn width(self, geometric: f64) -> f64 {
        geometric.max(self.floor)
    }
    fn exact_weight(self, q0: f64, q: f64, sigma: f64, distance: f64) -> f64 {
        let spreading = (q0 / q).abs();
        (-0.5 * (distance / sigma).powi(2)).exp() / (sigma * spreading)
    }
    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn fast_sample(
        self,
        base: f64,
        abs_q: f64,
        geometric: f64,
        distance: f64,
        margin: f64,
    ) -> Result<(f64, f64), Edge> {
        // Test the cutoff inside each branch: the near field needs no per-hit division.
        let (ratio, scale) = if geometric >= self.floor {
            interior(Self::CUTOFF * geometric - distance, margin)?;
            observe!(|t| t.fast_far_field_hits += 1);
            (distance / geometric, 1.0)
        } else {
            interior(Self::CUTOFF * self.floor - distance, margin)?;
            observe!(|t| t.fast_near_field_hits += 1);
            (distance * self.inv_floor, geometric * self.inv_floor)
        };
        let constant = base / abs_q.sqrt();
        // The exact ratio uses the reference width and division, so the inputs
        // can differ. On [-8, 0] amp_err budgets up to 4 ULP per exp call.
        let weight = (-0.5 * ratio * ratio).exp() * scale;
        let amplitude = constant * weight;
        Ok((amplitude, amplitude.abs()))
    }
}
