// Adapted from Acoustics Toolbox v2023.5 Kraken/kraken.f90,
// RootFinderBrent.f90 and InverseIterationMod.f90, Copyright (C) 2009 Michael B. Porter.
// GPL-3.0-or-later; see LICENSE. Distributed without warranty.
//!
//! Real, layered-fluid finite-difference path from KRAKEN v2023.5.
//! Sturm counts isolate modes; inverse iteration samples the first mesh;
//! Richardson extrapolation refines eigenvalues only, as in the reference.
use crate::solver::{elastic::complex_speed, error};
use crate::solver::{profile::Profile, refinement::Refinement};
use crate::{
    BottomBoundary, Case, DiagnosticReport, MAX_MODE_LIMIT, ModeSet, NormalMode, SurfaceBoundary,
};
use num_complex::Complex64;
use std::f64::consts::PI;

mod fluid_roots;

const MAX_SHAPES: usize = 5_000_000;
// Shared ceiling across refinement meshes, including shape-work allowances.
const MAX_WORK: usize = 2_500_000_000;
const ROOT_STEPS: usize = 64;
// Root lanes sharing one mesh pass for counts or fluid dispersion.
const ROOT_LANES: usize = 8;
// Modes whose inverse iterations share a pass over the mesh, for the same reason.
// Wide batches hide divider latency when enough modes exist for every worker.
const SHAPE_LANES: usize = 4;
const WIDE_SHAPE_LANES: usize = 8;
// Per lane: two factor rows (back-substitution overwrites `a` with `phi`).
// Each scratch also has a pivot bitmask; the off-diagonal is shared by the whole mesh.
const SHAPE_ROW_BYTES: usize = 2 * size_of::<f64>();
// All workers' lane scratch together; beyond it, a worker holds one mode at a time.
const SHAPE_LANE_BYTES: usize = 64 * 1024 * 1024;

struct ShapeOffDiagonal {
    values: Vec<f64>,
    norm: f64,
}

struct ShapeScratch<const K: usize> {
    ab: Vec<[[f64; K]; 2]>,
    swapped: Vec<u8>,
    #[cfg(test)]
    retries: [usize; K],
}

impl<const K: usize> ShapeScratch<K> {
    fn new(n: usize) -> Self {
        debug_assert!(K <= 8);
        #[cfg(test)]
        tests::probe_shape_allocation(K, n);
        Self {
            ab: vec![[[0.0; K]; 2]; n],
            swapped: vec![0; n],
            #[cfg(test)]
            retries: [0; K],
        }
    }

    #[cfg(test)]
    fn resize(&mut self, n: usize) {
        self.ab.resize(n, [[0.0; K]; 2]);
        self.swapped.resize(n, 0);
    }

    #[cfg(test)]
    fn gather(&self, lane: usize) -> Vec<f64> {
        self.ab.iter().map(|row| row[0][lane]).collect()
    }
}

/// Whether real KRAKEN searches `case` as elastic media, carrying the mode count from
/// mesh to mesh as Solve2's root limit. With finite elastic layers, the first mesh's
/// limit is the count the previous solve left; an elastic top alone replaces it unread.
pub(super) fn elastic_search(case: &Case) -> bool {
    crate::solver::elastic::has_layers(case)
        || matches!(
            case.surface_boundary,
            SurfaceBoundary::ElasticHalfSpace { .. }
        )
}

pub(super) fn solve(case: &Case, mut root_limit: usize) -> Result<ModeSet, DiagnosticReport> {
    let meshes = Meshes::new(case)?;
    let elastic_top = matches!(
        case.surface_boundary,
        SurfaceBoundary::ElasticHalfSpace { .. }
    );
    let elastic_search = elastic_search(case);
    let mut refinement = Refinement::<f64>::default();
    let mut work = 0_usize;
    for multiplier in crate::solver::refinement::MULTIPLIERS {
        crate::cancellation::check()?;
        let mesh = Mesh::new(&meshes, multiplier)?;
        let mut roots =
            if crate::solver::elastic::has_layers(case) || (elastic_top && multiplier > 2) {
                mesh.solid_roots(&refinement, root_limit, &mut work)?
            } else {
                mesh.roots(&refinement, &mut work)?
            };
        if elastic_top && !crate::solver::elastic::has_layers(case) {
            let low =
                meshes.omega * meshes.omega / crate::solver::elastic::maximum_speed(case).powi(2);
            roots.truncate(refinement.selected_count(&roots, low)?);
        }
        if elastic_search {
            root_limit = roots.len();
        }
        let seed_h = (elastic_search || !crate::solver::elastic::has_half_space(case)).then(|| {
            mesh.top_solids
                .first()
                .map_or(mesh.h, crate::solver::elastic::SolidMesh::spacing)
        });
        if let Some(result) = refinement.accept(roots, seed_h, case, |roots| mesh.modes(roots))? {
            return Ok(result);
        }
    }
    Err(error(
        "KR0303",
        "eigenvalue extrapolation did not converge within five meshes",
        "max_range_m",
    ))
}

/// What every refinement mesh of one solve is built from.
struct Meshes<'a> {
    case: &'a Case,
    omega: f64,
    bottom_k2: f64,
    bottom_complex_k2: Complex64,
    profiles: Vec<Profile<'a>>,
}

impl<'a> Meshes<'a> {
    fn new(case: &'a Case) -> Result<Self, DiagnosticReport> {
        let omega = 2.0 * PI * case.frequency_hz;
        let (bottom_k2, bottom_complex_k2) = if case.bottom_boundary.is_half_space() {
            // AttenMod::CRCI converts dB/wavelength to a positive imaginary sound speed.
            let bottom_c = complex_speed(
                case.bottom_sound_speed_mps,
                case.bottom_attenuation_db_per_wavelength,
            );
            (
                (omega / case.bottom_sound_speed_mps).powi(2),
                Complex64::new(omega * omega, 0.0) / bottom_c.powi(2),
            )
        } else {
            (0.0, Complex64::new(0.0, 0.0))
        };
        let profiles = crate::solver::layers::iter(case)
            .map(|layer| Profile::new_layer(case, layer))
            .collect::<Result<Vec<_>, _>>()?;
        if !omega.is_finite()
            || !bottom_k2.is_finite()
            || !bottom_complex_k2.re.is_finite()
            || !bottom_complex_k2.im.is_finite()
        {
            return Err(error(
                "KR0302",
                "frequency/profile requires an unsupported mesh",
                "mesh_points",
            ));
        }
        Ok(Self {
            case,
            omega,
            bottom_k2,
            bottom_complex_k2,
            profiles,
        })
    }
}

struct Mesh<'a> {
    case: &'a Case,
    h: f64,
    omega: f64,
    bottom_k2: f64,
    bottom_complex_k2: Complex64,
    surface_k2: f64,
    surface_complex_k2: Complex64,
    b1: Vec<f64>,
    b1c: Vec<f64>,
    layers: Vec<crate::solver::layers::MeshLayer>,
    layer_has_loss: Vec<bool>,
    min_speed: f64,
    top_solids: Vec<crate::solver::elastic::SolidMesh>,
    bottom_solids: Vec<crate::solver::elastic::SolidMesh>,
}

impl<'a> Mesh<'a> {
    fn new(meshes: &Meshes<'a>, multiplier: usize) -> Result<Self, DiagnosticReport> {
        let case = meshes.case;
        let omega = meshes.omega;
        let layers = crate::solver::layers::mesh_layers(case, multiplier)?;
        let h = layers[0].h;
        let mut min_speed = f64::INFINITY;
        let mut invalid_speed = false;
        let mut b1c = Vec::new();
        let mut b1 = Vec::new();
        let mut layer_has_loss = Vec::with_capacity(layers.len());
        for ((layer, profile), material) in layers
            .iter()
            .zip(&meshes.profiles)
            .zip(crate::solver::layers::iter(case))
        {
            let water_loss = material.loss.iter().any(|&a| a != 0.0);
            let mut has_loss = false;
            for i in 0..=layer.intervals {
                let speed = profile.mesh_complex_speed(i, layer.intervals);
                invalid_speed |= !speed.re.is_finite() || speed.re <= 0.0 || !speed.im.is_finite();
                min_speed = min_speed.min(speed.re);
                if water_loss || crate::solver::elastic::has_layers(case) {
                    let k2 = Complex64::new(omega * omega, 0.0) / speed.powi(2);
                    has_loss |= k2.im != 0.0;
                    b1c.push(k2.im);
                    b1.push(-2.0 + layer.h * layer.h * k2.re);
                } else {
                    b1c.push(0.0);
                    b1.push(-2.0 + layer.h * layer.h * (omega * omega / (speed.re * speed.re)));
                }
            }
            layer_has_loss.push(has_loss);
        }
        if invalid_speed {
            return Err(error(
                "KR0302",
                "interpolated sound speed is non-finite or non-positive",
                "sound_speed_profile",
            ));
        }
        if h <= 0.0 || !h.is_finite() || b1.iter().chain(&b1c).any(|x| !x.is_finite()) {
            return Err(error(
                "KR0302",
                "mesh coefficients exceed numeric range",
                "mesh_points",
            ));
        }
        let (surface_k2, surface_complex_k2) = if case.surface_boundary.is_half_space() {
            let c = complex_speed(
                case.surface_sound_speed_mps,
                case.surface_attenuation_db_per_wavelength,
            );
            (
                (omega / case.surface_sound_speed_mps).powi(2),
                Complex64::new(omega * omega, 0.0) / c.powi(2),
            )
        } else {
            (0.0, Complex64::new(0.0, 0.0))
        };
        if !surface_k2.is_finite()
            || !surface_complex_k2.re.is_finite()
            || !surface_complex_k2.im.is_finite()
        {
            return Err(error(
                "KR0302",
                "surface impedance exceeds numeric range",
                "surface_boundary",
            ));
        }
        let top_solids = crate::solver::elastic::SolidMesh::build(case, multiplier, true, true)?;
        let bottom_solids =
            crate::solver::elastic::SolidMesh::build(case, multiplier, false, true)?;
        Ok(Self {
            case,
            h,
            omega,
            bottom_k2: meshes.bottom_k2,
            bottom_complex_k2: meshes.bottom_complex_k2,
            surface_k2,
            surface_complex_k2,
            b1,
            b1c,
            layers,
            layer_has_loss,
            min_speed,
            top_solids,
            bottom_solids,
        })
    }

    fn bottom_gamma(&self, x: f64) -> Complex64 {
        crate::solver::profile::principal_root(Complex64::new(x, 0.0) - self.bottom_complex_k2)
    }

    fn bottom_admittance(&self, x: f64) -> f64 {
        if !self.bottom_solids.is_empty() {
            let (f, g, _) = self.solid_boundary(x, false);
            return (f / g).re;
        }
        if matches!(
            self.case.bottom_boundary,
            BottomBoundary::ElasticHalfSpace { .. }
        ) {
            let (f, g) = crate::solver::elastic::half_space(
                &self.case.bottom_boundary,
                x.into(),
                self.omega,
                self.case.bottom_sound_speed_mps,
                self.case.bottom_density_g_cm3,
                self.case.bottom_attenuation_db_per_wavelength,
                true,
            );
            (f / g).re
        } else if self.case.bottom_boundary.is_half_space() {
            self.bottom_gamma(x).re / self.case.bottom_density_g_cm3
        } else {
            0.0
        }
    }

    fn surface_admittance(&self, x: f64) -> f64 {
        if !self.top_solids.is_empty()
            || matches!(
                self.case.surface_boundary,
                SurfaceBoundary::ElasticHalfSpace { .. }
            )
        {
            let (f, g, _) = self.solid_boundary(x, true);
            -(f / g).re
        } else if self.case.surface_boundary == SurfaceBoundary::FluidHalfSpace {
            self.surface_gamma(x).re / self.case.surface_density_g_cm3
        } else {
            0.0
        }
    }

    fn bottom_diagonal(&self, x: f64) -> f64 {
        let diagonal = (self.b1.last().unwrap() - self.h * self.h * x) * 0.5;
        if self.case.bottom_boundary == BottomBoundary::FluidHalfSpace {
            diagonal
                - self.h * self.case.water_density_g_cm3 / self.case.bottom_density_g_cm3
                    * self.bottom_gamma(x).re
        } else {
            diagonal - self.h * self.case.water_density_g_cm3 * self.bottom_admittance(x)
        }
    }

    fn surface_gamma(&self, x: f64) -> Complex64 {
        crate::solver::profile::principal_root(Complex64::new(x, 0.0) - self.surface_complex_k2)
    }

    fn surface_diagonal(&self, x: f64) -> f64 {
        let diagonal = (self.b1[0] - self.h * self.h * x) * 0.5;
        if self.case.surface_boundary == SurfaceBoundary::FluidHalfSpace {
            diagonal
                - self.h * self.case.water_density_g_cm3 / self.case.surface_density_g_cm3
                    * self.surface_gamma(x).re
        } else {
            diagonal - self.h * self.case.water_density_g_cm3 * self.surface_admittance(x)
        }
    }

    fn layer_diagonal(&self, x: f64, medium: usize, i: usize) -> f64 {
        let layer = &self.layers[medium];
        let diagonal = (self.b1[layer.coefficient_start + i] - layer.h * layer.h * x)
            / (layer.h * layer.density);
        if medium == 0 && i == 0 {
            diagonal * 0.5 - self.surface_admittance(x)
        } else if i == layer.intervals {
            if let Some(next) = self.layers.get(medium + 1) {
                diagonal.midpoint(
                    (self.b1[next.coefficient_start] - next.h * next.h * x)
                        / (next.h * next.density),
                )
            } else {
                diagonal * 0.5 - self.bottom_admittance(x)
            }
        } else {
            diagonal
        }
    }

    fn solid_boundary(&self, x: f64, top: bool) -> (Complex64, Complex64, i32) {
        let (boundary, cp, density, loss, meshes) = if top {
            (
                &self.case.surface_boundary,
                self.case.surface_sound_speed_mps,
                self.case.surface_density_g_cm3,
                self.case.surface_attenuation_db_per_wavelength,
                &self.top_solids,
            )
        } else {
            (
                &self.case.bottom_boundary,
                self.case.bottom_sound_speed_mps,
                self.case.bottom_density_g_cm3,
                self.case.bottom_attenuation_db_per_wavelength,
                &self.bottom_solids,
            )
        };
        if !meshes.is_empty() {
            return crate::solver::elastic::cap_impedance(
                boundary,
                x.into(),
                self.omega,
                cp,
                density,
                loss,
                meshes,
                top,
                true,
            );
        }
        let (f, g) = match boundary {
            BottomBoundary::Vacuum => (1.0.into(), 0.0.into()),
            BottomBoundary::Rigid => (0.0.into(), 1.0.into()),
            BottomBoundary::ElasticHalfSpace { .. } => crate::solver::elastic::half_space(
                boundary,
                x.into(),
                self.omega,
                cp,
                density,
                loss,
                true,
            ),
            BottomBoundary::FluidHalfSpace => (
                if top {
                    self.surface_gamma(x).re
                } else {
                    self.bottom_gamma(x).re
                }
                .into(),
                density.into(),
            ),
            _ => unreachable!("solid boundary is validated"),
        };
        (f, if top { -g } else { g }, 0)
    }

    fn solid_dispersion(&self, x: f64, roots: &[f64]) -> (f64, i32) {
        let (f, g, mut power) = self.solid_boundary(x, false);
        let (mut f, mut g) = (f.re, g.re);
        for layer in self.layers.iter().rev() {
            let shift = layer.h * layer.h * x;
            let mut p0 = 0.0;
            let mut p1 = -2.0 * g;
            let mut p2 = (self.b1[layer.coefficient_start + layer.intervals] - shift) * g
                - (2.0 * f) * (layer.h * layer.density);
            for &b in self.b1[layer.coefficient_start..layer.coefficient_start + layer.intervals]
                .iter()
                .rev()
            {
                p0 = p1;
                p1 = p2;
                p2 = (shift - b) * p1 - p0;
                while p2.is_finite() && p2.abs() > 1e50 {
                    p0 *= 1e-50;
                    p1 *= 1e-50;
                    p2 *= 1e-50;
                    power += 50;
                }
            }
            f = -(p2 - p0) / (2.0 * layer.h * layer.density);
            g = -p1;
        }
        let (ft, gt, top_power) = self.solid_boundary(x, true);
        power += top_power;
        let mut value = f * gt.re - g * ft.re;
        for &root in roots {
            value /= x - root;
            while value.is_finite() && value.abs() > 1e50 {
                value *= 1e-50;
                power += 50;
            }
            while value.abs() < 1e-50 && value != 0.0 {
                value *= 1e50;
                power -= 50;
            }
        }
        (value, power)
    }

    #[allow(clippy::cast_precision_loss, clippy::too_many_lines)]
    fn solid_roots(
        &self,
        refinement: &Refinement<f64>,
        root_limit: usize,
        work: &mut usize,
    ) -> Result<Vec<f64>, DiagnosticReport> {
        let c_high = crate::solver::elastic::maximum_speed(self.case);
        let c_low = self
            .case
            .c_low_mps
            .max(crate::solver::elastic::minimum_speed(
                self.case,
                self.min_speed,
                &self.top_solids,
                &self.bottom_solids,
            ));
        if c_low >= c_high {
            return Err(error(
                "KR0301",
                "phase-speed limits contain no supported modes",
                "phase_speed_limits",
            ));
        }
        let low = self.omega * self.omega / c_high.powi(2);
        let points: usize = self
            .top_solids
            .iter()
            .chain(&self.bottom_solids)
            .map(crate::solver::elastic::SolidMesh::points)
            .sum();
        let mut roots = Vec::new();
        let mut x = self.omega * self.omega / c_low.powi(2);
        for _ in 0..root_limit {
            x *= f64::from(1.000_01_f32);
            x = refinement
                .seed(
                    roots.len(),
                    self.top_solids
                        .first()
                        .map_or(self.h, crate::solver::elastic::SolidMesh::spacing),
                )
                .map_or(x, |v| v.re);
            let tolerance = x.abs() * (self.b1.len() + points) as f64 * 1e-14;
            let mut evaluate = |x| {
                crate::cancellation::check()?;
                *work += self.b1.len() + 5 * points + roots.len();
                if *work > MAX_WORK {
                    return Err(error(
                        "KR0302",
                        "modal mesh-work limit exceeded",
                        "mesh_points",
                    ));
                }
                let value = self.solid_dispersion(
                    x,
                    if crate::solver::elastic::has_layers(self.case) {
                        &roots
                    } else {
                        &[]
                    },
                );
                if !value.0.is_finite() {
                    return Err(error(
                        "KR0303",
                        "non-finite elastic dispersion",
                        "elastic_layers",
                    ));
                }
                Ok(value)
            };
            let mut previous = x + 10.0 * tolerance;
            let (mut fp, mut pp) = evaluate(previous)?;
            let mut converged = false;
            for _ in 0..2000 {
                let (f, p) = evaluate(x)?;
                let numerator = f * (x - previous);
                let denominator = f - fp * 10_f64.powi(pp - p);
                let shift = if numerator.abs() >= (denominator * x).abs() {
                    0.1 * tolerance
                } else {
                    numerator / denominator
                };
                let next = x - shift;
                if !next.is_finite() {
                    break;
                }
                if (next - x).abs() + (next - previous).abs() < tolerance {
                    x = next;
                    converged = true;
                    break;
                }
                previous = x;
                fp = f;
                pp = p;
                x = next;
            }
            if !converged {
                return Err(error(
                    "KR0303",
                    "elastic real secant did not converge",
                    "phase_speed_limits",
                ));
            }
            if x < low {
                break;
            }
            if crate::solver::elastic::has_layers(self.case)
                && roots.iter().any(|&r: &f64| {
                    (r - x).abs() < x.abs().max(r.abs()) * (self.b1.len() + points) as f64 * 1e-14
                })
            {
                return Err(error(
                    "KR0303",
                    "elastic real root search repeated a mode",
                    "phase_speed_limits",
                ));
            }
            roots.push(x);
        }
        if roots.is_empty() {
            return Err(error(
                "KR0301",
                "no elastic modes inside spectral limits",
                "phase_speed_limits",
            ));
        }
        if roots.len() == MAX_MODE_LIMIT {
            return Err(error(
                "KR0302",
                "elastic real root limit exceeded",
                "phase_speed_limits",
            ));
        }
        if roots.len() * self.case.mode_sample_depths_m.len() > MAX_SHAPES {
            return Err(error(
                "KR0302",
                "mode shape sample limit exceeded",
                "mode_sample_depths_m",
            ));
        }
        Ok(roots)
    }

    // Inertia of the symmetric tridiagonal acoustic operator A(x): number of roots above x.
    fn count(&self, x: f64) -> usize {
        self.count_lanes([x])[0]
    }

    // `count` at K points in one mesh pass. Each lane repeats the scalar
    // recurrence exactly; interleaving K independent division chains keeps
    // the divider busy where one chain would wait on each quotient.
    // One lane keeps the plain loop, the oracle for the lane tests. More lanes peel the
    // boundary rows so that the interior rows can be packed.
    #[allow(clippy::needless_range_loop, clippy::too_many_lines)]
    fn count_lanes<const K: usize>(&self, x: [f64; K]) -> [usize; K] {
        if crate::solver::elastic::has_half_space(self.case) {
            return self.elastic_count_lanes(x);
        }
        let mut pivot = [0.0_f64; K];
        let mut count = [0; K];
        if self.layers.len() > 1 {
            let mut first = true;
            for (medium, layer) in self.layers.iter().enumerate() {
                let start = usize::from(
                    medium > 0 || self.case.surface_boundary == SurfaceBoundary::Vacuum,
                );
                let end = layer.intervals + 1
                    - usize::from(
                        medium + 1 == self.layers.len()
                            && self.case.bottom_boundary == BottomBoundary::Vacuum,
                    );
                let e = 1.0 / (layer.h * layer.density);
                let (h2, hd) = (layer.h * layer.h, layer.h * layer.density);
                if K > 1 && !crate::solver::elastic::has_layers(self.case) {
                    for k in 0..K {
                        let diagonal = self.layer_diagonal(x[k], medium, start);
                        pivot[k] = if first {
                            diagonal
                        } else {
                            diagonal - e * e / pivot[k]
                        };
                        if pivot[k].abs() < 1e-30 {
                            pivot[k] = -1e-30;
                        }
                        if pivot[k] > 0.0 {
                            count[k] += 1;
                        }
                    }
                    first = false;
                    (pivot, count) = count_layered_fluid_interior(
                        &self.b1[layer.coefficient_start + start + 1
                            ..layer.coefficient_start + layer.intervals],
                        x,
                        h2,
                        hd,
                        e,
                        pivot,
                        count,
                    );
                    if end > layer.intervals {
                        for k in 0..K {
                            let diagonal = self.layer_diagonal(x[k], medium, layer.intervals);
                            pivot[k] = diagonal - e * e / pivot[k];
                            if pivot[k].abs() < 1e-30 {
                                pivot[k] = -1e-30;
                            }
                            if pivot[k] > 0.0 {
                                count[k] += 1;
                            }
                        }
                    }
                    continue;
                }
                for i in start..end {
                    // Interior rows inline `layer_diagonal`'s plain branch.
                    let interior = (medium > 0 || i > 0) && i < layer.intervals;
                    for k in 0..K {
                        let diagonal = if interior {
                            (self.b1[layer.coefficient_start + i] - h2 * x[k]) / hd
                        } else {
                            self.layer_diagonal(x[k], medium, i)
                        };
                        pivot[k] = if first {
                            diagonal
                        } else {
                            diagonal - e * e / pivot[k]
                        };
                        if pivot[k].abs() < 1e-30 {
                            pivot[k] = -1e-30;
                        }
                        if pivot[k] > 0.0 {
                            count[k] += 1;
                        }
                    }
                    first = false;
                }
            }
            return count;
        }
        let h2 = self.h * self.h;
        let shift = x.map(|x| h2 * x);
        let first = usize::from(self.case.surface_boundary == SurfaceBoundary::Vacuum);
        let end = self.b1.len() - usize::from(self.case.bottom_boundary == BottomBoundary::Vacuum);
        if K > 1 && !crate::solver::elastic::has_layers(self.case) {
            // Mesh validation guarantees at least ten intervals, even with vacuum ends.
            for k in 0..K {
                pivot[k] = if first == 0 {
                    self.surface_diagonal(x[k])
                } else {
                    self.b1[first] - shift[k]
                };
                if pivot[k].abs() < 1e-30 {
                    pivot[k] = -1e-30;
                }
                if pivot[k] > 0.0 {
                    count[k] += 1;
                }
            }
            (pivot, count) = count_single_fluid_interior(
                &self.b1[first + 1..self.b1.len() - 1],
                shift,
                pivot,
                count,
            );
            if end == self.b1.len() {
                for k in 0..K {
                    let d = self.bottom_diagonal(x[k]);
                    pivot[k] = d - 1.0 / pivot[k];
                    if pivot[k].abs() < 1e-30 {
                        pivot[k] = -1e-30;
                    }
                    if pivot[k] > 0.0 {
                        count[k] += 1;
                    }
                }
            }
            return count;
        }
        for i in first..end {
            for k in 0..K {
                let d = if i == 0 {
                    self.surface_diagonal(x[k])
                } else if i + 1 == self.b1.len() {
                    self.bottom_diagonal(x[k])
                } else {
                    self.b1[i] - shift[k]
                };
                pivot[k] = if i == first { d } else { d - 1.0 / pivot[k] };
                if pivot[k].abs() < 1e-30 {
                    pivot[k] = -1e-30;
                }
                if pivot[k] > 0.0 {
                    count[k] += 1;
                }
            }
        }
        count
    }

    // AcousticLayers/FUNCT includes the elastic impedance poles in ModeCount;
    // acoustic-matrix inertia alone misses the Scholte/interface branch.
    #[allow(clippy::needless_range_loop)] // Lane k mirrors the scalar recurrence.
    fn elastic_count_lanes<const K: usize>(&self, x: [f64; K]) -> [usize; K] {
        let impedance =
            |x: f64, boundary: &BottomBoundary, cp, density: f64, loss, k2: Complex64| {
                if matches!(boundary, BottomBoundary::ElasticHalfSpace { .. }) {
                    crate::solver::elastic::half_space(
                        boundary,
                        x.into(),
                        self.omega,
                        cp,
                        density,
                        loss,
                        true,
                    )
                } else if boundary.is_half_space() {
                    (
                        (Complex64::new(x, 0.0) - k2).sqrt().re.into(),
                        density.into(),
                    )
                } else if *boundary == BottomBoundary::Vacuum {
                    (1.0.into(), 0.0.into())
                } else {
                    (0.0.into(), 1.0.into())
                }
            };
        let mut count = [0; K];
        let mut f = [0.0; K];
        let mut g = [0.0; K];
        for k in 0..K {
            let (fk, gk) = impedance(
                x[k],
                &self.case.bottom_boundary,
                self.case.bottom_sound_speed_mps,
                self.case.bottom_density_g_cm3,
                self.case.bottom_attenuation_db_per_wavelength,
                self.bottom_complex_k2,
            );
            if matches!(
                self.case.bottom_boundary,
                BottomBoundary::ElasticHalfSpace { .. }
            ) && gk.re > 0.0
            {
                count[k] += 1;
            }
            (f[k], g[k]) = (fk.re, gk.re);
        }
        for layer in self.layers.iter().rev() {
            let shift = x.map(|x| layer.h * layer.h * x);
            let mut p0 = [0.0; K];
            let mut p1 = g.map(|g| -2.0 * g);
            let mut p2 = [0.0; K];
            for k in 0..K {
                p2[k] = (self.b1[layer.coefficient_start + layer.intervals] - shift[k]) * g[k]
                    - (2.0 * f[k]) * (layer.h * layer.density);
            }
            for &coefficient in self.b1
                [layer.coefficient_start..layer.coefficient_start + layer.intervals]
                .iter()
                .rev()
            {
                for k in 0..K {
                    p0[k] = p1[k];
                    p1[k] = p2[k];
                    p2[k] = (shift[k] - coefficient) * p1[k] - p0[k];
                    if p0[k] * p1[k] <= 0.0 {
                        count[k] += 1;
                    }
                    if p2[k].abs() > 1e50 {
                        p0[k] *= 1e-50;
                        p1[k] *= 1e-50;
                        p2[k] *= 1e-50;
                    }
                }
            }
            for k in 0..K {
                f[k] = -(p2[k] - p0[k]) / (2.0 * layer.h) / layer.density;
                g[k] = -p1[k];
            }
        }
        for k in 0..K {
            let (ft, gt) = impedance(
                x[k],
                &self.case.surface_boundary,
                self.case.surface_sound_speed_mps,
                self.case.surface_density_g_cm3,
                self.case.surface_attenuation_db_per_wavelength,
                self.surface_complex_k2,
            );
            if matches!(
                self.case.surface_boundary,
                BottomBoundary::ElasticHalfSpace { .. }
            ) && gt.re > 0.0
            {
                count[k] += 1;
            }
            let delta = -f[k] * gt.re - g[k] * ft.re;
            if g[k] * delta > 0.0 {
                count[k] += 1;
            }
        }
        count
    }

    #[allow(clippy::float_cmp)]
    #[allow(clippy::too_many_lines)] // Keep pinned Solve1 isolation and boundary counting together.
    fn roots(
        &self,
        refinement: &Refinement<f64>,
        work: &mut usize,
    ) -> Result<Vec<f64>, DiagnosticReport> {
        // Preserve Solve1's lower search guard, including its cutoff exclusion.
        let elastic = crate::solver::elastic::has_half_space(self.case);
        let c_high = if elastic {
            crate::solver::elastic::maximum_speed(self.case)
        } else {
            self.case.c_high_mps
        };
        let minimum = if elastic {
            crate::solver::elastic::minimum_speed(
                self.case,
                self.min_speed,
                &self.top_solids,
                &self.bottom_solids,
            )
        } else {
            self.min_speed
        };
        let elastic_top = matches!(
            self.case.surface_boundary,
            SurfaceBoundary::ElasticHalfSpace { .. }
        );
        let low = if elastic_top {
            1.00001 * (self.omega * self.omega) / c_high.powi(2)
        } else {
            1.00001 * (self.omega / c_high).powi(2)
        };
        let mut high = if elastic_top {
            self.omega * self.omega / self.case.c_low_mps.max(minimum).powi(2)
        } else {
            (self.omega / self.case.c_low_mps.max(minimum)).powi(2)
        };
        if self.case.surface_boundary == SurfaceBoundary::Rigid
            && self.case.bottom_boundary == BottomBoundary::Rigid
            && self.case.c_low_mps <= self.min_speed
            && crate::solver::layers::iter(self.case)
                .flat_map(|layer| layer.points)
                .all(|point| point.sound_speed_mps == self.min_speed)
        {
            // The constant-profile plane eigenvalue can round just above omega²/c²
            // in the finite-difference diagonal; keep the inclusive endpoint.
            high = high.max((self.b1[0] + 2.0) / (self.h * self.h)).next_up();
        }
        if low >= high
            || !high.is_finite()
            || (self.case.bottom_boundary == BottomBoundary::FluidHalfSpace
                && low <= self.bottom_k2)
            || (self.case.surface_boundary == SurfaceBoundary::FluidHalfSpace
                && low <= self.surface_k2)
        {
            return Err(error(
                "KR0301",
                "phase-speed limits contain no supported modes",
                "phase_speed_limits",
            ));
        }
        let above = self.count(high);
        let count = self.count(low).saturating_sub(above);
        if count == 0 {
            return Err(error(
                "KR0301",
                "no modes inside the spectral limits",
                "phase_speed_limits",
            ));
        }
        if count > MAX_MODE_LIMIT {
            return Err(error(
                "KR0302",
                "mode count exceeds the limit",
                "mode_count",
            ));
        }
        if count
            .checked_mul(self.case.mode_sample_depths_m.len())
            .is_none_or(|n| n > MAX_SHAPES)
        {
            return Err(error(
                "KR0302",
                "mode shape sample limit exceeded",
                "mode_sample_depths_m",
            ));
        }
        if elastic_top {
            return self.bracketed_roots(low, high, above, count, work);
        }
        // Both searches below pay the original bisection's fixed charge, so the
        // fluid search admits exactly the problems that bisection did.
        *work = count
            .checked_mul(self.b1.len())
            .and_then(|n| n.checked_mul(ROOT_STEPS + 5))
            .and_then(|n| n.checked_add(*work))
            .filter(|n| *n <= MAX_WORK)
            .ok_or_else(|| error("KR0302", "modal mesh-work limit exceeded", "mesh_points"))?;
        if !elastic && !crate::solver::elastic::has_layers(self.case) {
            return self.fluid_roots(low, high, above, count, refinement);
        }
        // Each mode bisects the whole interval on its own, so groups of modes
        // may run concurrently. Fill every thread before widening the groups.
        let size = count
            .div_ceil(crate::parallelism::threads())
            .min(ROOT_LANES);
        let groups = count.div_ceil(size);
        // Padded lanes and every bisection step count, even for few groups.
        let estimated_work = groups
            .saturating_mul(size.next_power_of_two())
            .saturating_mul(self.b1.len())
            .saturating_mul(ROOT_STEPS);
        let mut roots = Vec::with_capacity(count);
        for group in crate::parallelism::map(groups, estimated_work, |group| {
            let modes = group * size..count.min(group * size + size);
            match modes.len() {
                1 => self.bisect::<1>(low, high, above, modes),
                2 => self.bisect::<2>(low, high, above, modes),
                3 | 4 => self.bisect::<4>(low, high, above, modes),
                _ => self.bisect::<ROOT_LANES>(low, high, above, modes),
            }
        }) {
            roots.extend(group?);
        }
        Ok(roots)
    }

    // Bisect up to K modes in lockstep, one mesh pass per step. Each lane
    // takes exactly the steps it would take alone and drops out where it
    // would stop; spare lanes ride along unread.
    #[allow(clippy::float_cmp, clippy::needless_range_loop)]
    fn bisect<const K: usize>(
        &self,
        low: f64,
        high: f64,
        above: usize,
        modes: std::ops::Range<usize>,
    ) -> Result<Vec<f64>, DiagnosticReport> {
        let mut left = [low; K];
        let mut right = [high; K];
        let mut active = [false; K];
        active[..modes.len()].fill(true);
        for _ in 0..ROOT_STEPS {
            crate::cancellation::check()?;
            let mut middle = left;
            for k in 0..modes.len() {
                if active[k] {
                    middle[k] = left[k].midpoint(right[k]);
                    active[k] = middle[k] != left[k] && middle[k] != right[k];
                }
            }
            if !active.contains(&true) {
                break;
            }
            let counts = self.count_lanes(middle);
            for (k, mode) in modes.clone().enumerate() {
                if active[k] {
                    if counts[k] > above + mode {
                        left[k] = middle[k];
                    } else {
                        right[k] = middle[k];
                    }
                }
            }
        }
        Ok(left
            .iter()
            .zip(&right)
            .take(modes.len())
            .map(|(left, &right)| left.midpoint(right))
            .collect())
    }

    // Solve1 shares isolating intervals, then refines signed dispersion with
    // ZBRENTX. Independent inertia bisections can converge to an impedance pole.
    #[allow(clippy::float_cmp)]
    fn bracketed_roots(
        &self,
        low: f64,
        high: f64,
        above: usize,
        count: usize,
        work: &mut usize,
    ) -> Result<Vec<f64>, DiagnosticReport> {
        let mut charge = || {
            crate::cancellation::check()?;
            *work += self.b1.len();
            if *work > MAX_WORK {
                Err(error(
                    "KR0302",
                    "modal mesh-work limit exceeded",
                    "mesh_points",
                ))
            } else {
                Ok(())
            }
        };
        let mut left = vec![low; count + 1];
        let mut right = vec![high; count + 1];
        for mode in 0..count - 1 {
            if left[mode] != low {
                continue;
            }
            let mut x2 = right[mode];
            let mut x1 = left[mode + 1..count].iter().copied().fold(low, f64::max);
            for _ in 0..50 {
                let x = x1 + (x2 - x1) / 2.0;
                charge()?;
                let zeros = self
                    .count(x)
                    .checked_sub(above)
                    .filter(|&n| n <= count)
                    .ok_or_else(|| {
                        error(
                            "KR0303",
                            "elastic isolation count escaped its interval",
                            "phase_speed_limits",
                        )
                    })?;
                if zeros < mode + 1 {
                    x2 = x;
                    right[mode] = x;
                } else {
                    x1 = x;
                    if right[zeros] >= x {
                        right[zeros] = x;
                    }
                    if left[zeros - 1] <= x {
                        left[zeros - 1] = x;
                    }
                }
                if left[mode] != low {
                    break;
                }
            }
        }
        let mut roots = Vec::with_capacity(count);
        for (&a, &b) in left[..count].iter().zip(&right[..count]) {
            let result = brent(a, b, b.abs() * 1e-13, |x| {
                charge()?;
                let value = self.solid_dispersion(x, &[]);
                if value.0.is_finite() {
                    Ok(value)
                } else {
                    Err(error(
                        "KR0303",
                        "non-finite elastic dispersion",
                        "surface_boundary",
                    ))
                }
            })?;
            // ZBRENTX warns and leaves Solve1's last x untouched on a same-sign
            // interval. Retain that raw history; Solve's MINLOC selects M.
            roots.push(result.or_else(|| roots.last().copied()).ok_or_else(|| {
                error(
                    "KR0303",
                    "elastic isolation did not bracket the first mode",
                    "phase_speed_limits",
                )
            })?);
        }
        Ok(roots)
    }

    // Shapes at this mesh's roots, in root order. Lane batches run where their
    // scratch fits; a failing root hides nothing before it, as in a serial run.
    fn modes(&self, roots: &[f64]) -> Result<Vec<(NormalMode, Complex64)>, DiagnosticReport> {
        self.modes_within(roots, SHAPE_LANE_BYTES)
    }

    fn modes_within(
        &self,
        roots: &[f64],
        lane_bytes: usize,
    ) -> Result<Vec<(NormalMode, Complex64)>, DiagnosticReport> {
        crate::cancellation::check()?;
        let samples = self.sample_brackets();
        let rows = self.b1.len();
        let estimated_work = roots
            .len()
            .saturating_mul(rows.saturating_add(samples.len()));
        let off_diagonal = self.shape_off_diagonal();
        let n = off_diagonal.values.len() - 1;
        if roots.len() < SHAPE_LANES
            || crate::solver::elastic::has_layers(self.case)
            || crate::solver::elastic::has_half_space(self.case)
        {
            return self.modes_scalar(roots, estimated_work, &samples, &off_diagonal, n);
        }
        let threads = crate::parallelism::threads();
        let wide_workers = crate::parallelism::worker_limit(
            roots.len().div_ceil(WIDE_SHAPE_LANES),
            estimated_work,
        );
        if roots.len() > SHAPE_LANES.saturating_mul(threads)
            && Self::lane_worker_limit::<WIDE_SHAPE_LANES>(n, lane_bytes) >= wide_workers
        {
            return self.modes_with_lanes::<WIDE_SHAPE_LANES>(
                roots,
                estimated_work,
                &samples,
                &off_diagonal,
                n,
                lane_bytes,
            );
        }
        if Self::lane_worker_limit::<SHAPE_LANES>(n, lane_bytes) == 0 {
            return self.modes_scalar(roots, estimated_work, &samples, &off_diagonal, n);
        }
        self.modes_with_lanes::<SHAPE_LANES>(
            roots,
            estimated_work,
            &samples,
            &off_diagonal,
            n,
            lane_bytes,
        )
    }

    fn lane_worker_limit<const K: usize>(n: usize, lane_bytes: usize) -> usize {
        // Admitted lane workers pad short trailing chunks inside their lane scratch
        // and never allocate a second scalar scratch; charge shared `e` once.
        // Workers are counted as they start, since a map can gain workers later.
        lane_bytes.saturating_sub((n + 1).saturating_mul(size_of::<f64>()))
            / n.saturating_mul(K * SHAPE_ROW_BYTES + size_of::<u8>())
                .max(1)
    }

    fn modes_scalar(
        &self,
        roots: &[f64],
        estimated_work: usize,
        samples: &[(usize, f32)],
        off_diagonal: &ShapeOffDiagonal,
        n: usize,
    ) -> Result<Vec<(NormalMode, Complex64)>, DiagnosticReport> {
        crate::solver::refinement::shape_map_init(
            roots.len(),
            estimated_work,
            || ShapeScratch::<1>::new(n),
            |scratch, index| self.mode_with_scratch(roots[index], samples, off_diagonal, scratch),
        )
    }

    fn modes_with_lanes<const K: usize>(
        &self,
        roots: &[f64],
        estimated_work: usize,
        samples: &[(usize, f32)],
        off_diagonal: &ShapeOffDiagonal,
        n: usize,
        lane_bytes: usize,
    ) -> Result<Vec<(NormalMode, Complex64)>, DiagnosticReport> {
        let lane_workers = Self::lane_worker_limit::<K>(n, lane_bytes);
        let started = std::sync::atomic::AtomicUsize::new(0);
        let batches = crate::solver::refinement::shape_map_init(
            roots.len().div_ceil(K),
            estimated_work,
            || {
                let worker = started.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                (
                    (worker < lane_workers).then(|| ShapeScratch::<K>::new(n)),
                    None,
                )
            },
            |(lanes, scalar), index| {
                let start = index * K;
                let roots = &roots[start..roots.len().min(start + K)];
                if let Some(lanes) = lanes {
                    return self.mode_batch(roots, samples, off_diagonal, lanes);
                }
                let scalar = scalar.get_or_insert_with(|| ShapeScratch::<1>::new(n));
                roots
                    .iter()
                    .map(|&x| self.mode_with_scratch(x, samples, off_diagonal, scalar))
                    .collect()
            },
        )?;
        Ok(batches.into_iter().flatten().collect())
    }

    fn mode_batch<const K: usize>(
        &self,
        roots: &[f64],
        samples: &[(usize, f32)],
        off_diagonal: &ShapeOffDiagonal,
        scratch: &mut ShapeScratch<K>,
    ) -> Result<Vec<(NormalMode, Complex64)>, DiagnosticReport> {
        crate::cancellation::check()?;
        let active = roots.len();
        let x = std::array::from_fn(|k| roots[k.min(active - 1)]);
        let shapes = self.inverse_iteration_mesh_lanes(x, active, off_diagonal, scratch);
        let mut modes = Vec::with_capacity(active);
        self.append_modes(roots, shapes, samples, scratch, &mut modes)?;
        Ok(modes)
    }

    fn append_modes<const K: usize>(
        &self,
        roots: &[f64],
        shapes: impl IntoIterator<Item = Result<(), DiagnosticReport>>,
        samples: &[(usize, f32)],
        scratch: &ShapeScratch<K>,
        modes: &mut Vec<(NormalMode, Complex64)>,
    ) -> Result<(), DiagnosticReport> {
        let (norms, volume_losses, slows) = self.integrate_modes_lanes(&scratch.ab);
        for (lane, (&x, shape)) in roots.iter().zip(shapes).enumerate() {
            crate::cancellation::check()?;
            shape?;
            modes.push(self.finish_mode_lane(
                x,
                &scratch.ab,
                lane,
                norms[lane],
                volume_losses[lane],
                slows[lane],
                samples,
            )?);
        }
        Ok(())
    }

    fn mode_with_scratch(
        &self,
        x: f64,
        samples: &[(usize, f32)],
        off_diagonal: &ShapeOffDiagonal,
        scratch: &mut ShapeScratch<1>,
    ) -> Result<(NormalMode, Complex64), DiagnosticReport> {
        crate::cancellation::check()?;
        let [shape] = self.inverse_iteration_mesh_lanes([x], 1, off_diagonal, scratch);
        shape?;
        let ([norm], [volume_loss], [slow]) = self.integrate_modes_lanes(&scratch.ab);
        self.finish_mode_lane(x, &scratch.ab, 0, norm, volume_loss, slow, samples)
    }

    #[cfg(test)]
    fn mode(
        &self,
        x: f64,
        samples: &[(usize, f32)],
    ) -> Result<(NormalMode, Complex64), DiagnosticReport> {
        crate::cancellation::check()?;
        let (d, e) = self.mode_matrix(x);
        self.finish_mode_scalar(x, &mut inverse_iteration(&d, &e)?, samples)
    }

    // Pre-batching scalar oracle: keep the operation order independent of the lane kernels.
    #[cfg(test)]
    fn scalar_integrals(&self, phi: &[f64]) -> (f64, f64, f64) {
        let (mut norm, mut volume_loss, mut slow) = (0.0, 0.0, 0.0);
        for layer in &self.layers {
            for i in 0..=layer.intervals {
                let value = phi[layer.node_start + i];
                let coefficient = layer.coefficient_start + i;
                let weight = if i == 0 || i == layer.intervals {
                    0.5
                } else {
                    1.0
                };
                let mass = weight * layer.h * value * value / layer.density;
                norm += mass;
                volume_loss += mass * self.b1c[coefficient];
                slow += mass * (self.b1[coefficient] + 2.0)
                    / (self.omega * self.omega * layer.h * layer.h);
            }
        }
        (norm, volume_loss, slow)
    }

    #[cfg(test)]
    #[allow(clippy::cast_possible_truncation, clippy::too_many_lines)]
    fn finish_mode_scalar(
        &self,
        x: f64,
        phi: &mut [f64],
        samples: &[(usize, f32)],
    ) -> Result<(NormalMode, Complex64), DiagnosticReport> {
        let n = phi.len();
        let (mut norm, volume_loss, mut slow) = self.scalar_integrals(phi);
        if !self.top_solids.is_empty()
            || matches!(
                self.case.surface_boundary,
                SurfaceBoundary::ElasticHalfSpace { .. }
            )
        {
            let x1 = 0.999_999_9 * x;
            let x2 = 1.000_000_1 * x;
            norm += (self.surface_admittance(x2) - self.surface_admittance(x1)) / (x2 - x1)
                * phi[0].powi(2);
        }
        if self.case.surface_boundary.is_half_space() {
            let gamma = (x - self.surface_complex_k2.re).sqrt();
            if self.case.surface_boundary == SurfaceBoundary::FluidHalfSpace {
                let x1 = 0.999_999_9 * x;
                let x2 = 1.000_000_1 * x;
                let derivative = (self.surface_gamma(x2).re - self.surface_gamma(x1).re)
                    / (self.case.surface_density_g_cm3 * (x2 - x1));
                norm += derivative * phi[0].powi(2);
            }
            slow += phi[0].powi(2)
                / (2.0
                    * gamma
                    * self.case.surface_density_g_cm3
                    * self.case.surface_sound_speed_mps.powi(2));
        }
        if self.case.bottom_boundary.is_half_space() || !self.bottom_solids.is_empty() {
            let gamma = (x - self.bottom_complex_k2.re).sqrt();
            let x1 = 0.999_999_9 * x;
            let x2 = 1.000_000_1 * x;
            let derivative = if !self.bottom_solids.is_empty()
                || matches!(
                    self.case.bottom_boundary,
                    BottomBoundary::ElasticHalfSpace { .. }
                ) {
                (self.bottom_admittance(x2) - self.bottom_admittance(x1)) / (x2 - x1)
            } else {
                (self.bottom_gamma(x2).re - self.bottom_gamma(x1).re)
                    / (self.case.bottom_density_g_cm3 * (x2 - x1))
            };
            norm += derivative * phi[n - 1].powi(2);
            if self.case.bottom_boundary.is_half_space() {
                slow += phi[n - 1].powi(2)
                    / (2.0
                        * gamma
                        * self.case.bottom_density_g_cm3
                        * self.case.bottom_sound_speed_mps.powi(2));
            }
        }
        if norm <= 0.0 || !norm.is_finite() || !slow.is_finite() {
            return Err(error("KR0303", "invalid mode normalization", "modes"));
        }
        let turning = self
            .layers
            .iter()
            .flat_map(|layer| (1..=layer.intervals).map(move |i| (layer, i)))
            .find(|(layer, i)| {
                self.b1[layer.coefficient_start + i] - layer.h * layer.h * x + 2.0 > 0.0
            })
            .map_or(n - 2, |(layer, i)| layer.node_start + i);
        let scale = if phi[turning] < 0.0 {
            -norm.sqrt().recip()
        } else {
            norm.sqrt().recip()
        };
        for value in phi.iter_mut() {
            *value *= scale;
        }
        let eigenfunction = samples
            .iter()
            .map(|&(upper, weight)| {
                let value = phi[upper - 1] as f32 + weight * (phi[upper] - phi[upper - 1]) as f32;
                Complex64::new(f64::from(value), 0.0)
            })
            .collect();
        let top_loss = if self.case.surface_boundary.is_half_space() {
            let z = Complex64::new(x, 0.0) - self.surface_complex_k2;
            -f64::from(
                num_complex::Complex32::new(z.re as f32, z.im as f32)
                    .sqrt()
                    .im,
            ) * phi[0].powi(2)
                / self.case.surface_density_g_cm3
        } else {
            0.0
        };
        let loss_k2 = volume_loss * scale * scale
            + top_loss
            + if self.case.bottom_boundary == BottomBoundary::FluidHalfSpace {
                -self.bottom_gamma(x).im * phi[n - 1].powi(2) / self.case.bottom_density_g_cm3
            } else {
                0.0
            };
        let perturbation = Complex64::new(0.0, loss_k2)
            + super::scattering::perturbation(
                self.case,
                &self.layers,
                x.into(),
                self.omega,
                |i| self.b1[i].into(),
                |i| phi[i].into(),
            );
        let k = (x + perturbation).sqrt();
        Ok((
            NormalMode {
                horizontal_wavenumber_rad_per_m: k,
                phase_speed_mps: self.omega / k.re,
                group_speed_mps: x.sqrt() * norm / (self.omega * slow),
                attenuation_nepers_per_m: -k.im,
                eigenfunction,
            },
            perturbation,
        ))
    }

    #[allow(
        clippy::cast_precision_loss,
        clippy::many_single_char_names,
        clippy::needless_range_loop,
        clippy::too_many_lines
    )]
    fn inverse_iteration_mesh_lanes<const K: usize>(
        &self,
        x: [f64; K],
        active: usize,
        off_diagonal: &ShapeOffDiagonal,
        scratch: &mut ShapeScratch<K>,
    ) -> [Result<(), DiagnosticReport>; K] {
        let ShapeScratch { ab, swapped, .. } = scratch;
        let e = &off_diagonal.values;
        let n = ab.len();
        assert!(n >= 2 && swapped.len() == n && e.len() == n + 1);

        let single = self.layers.len() == 1;
        let h_rho = self.h * self.case.water_density_g_cm3;
        let last = self.layers.last().unwrap();
        let top = x.map(|x| {
            if self.case.surface_boundary == SurfaceBoundary::Vacuum && self.top_solids.is_empty() {
                1.0
            } else if single {
                self.surface_diagonal(x) / h_rho
            } else {
                self.layer_diagonal(x, 0, 0)
            }
        });
        let bottom = x.map(|x| {
            if self.case.bottom_boundary == BottomBoundary::Vacuum && self.bottom_solids.is_empty()
            {
                1.0
            } else if single {
                self.bottom_diagonal(x) / h_rho
            } else {
                self.layer_diagonal(x, self.layers.len() - 1, last.intervals)
            }
        });

        let mut u = top;
        let mut d_norm = u.map(f64::abs);
        let mut v = [e[1]; K];

        for (medium, layer) in self.layers.iter().enumerate() {
            let count = layer.intervals.saturating_sub(1);
            if count > 0 {
                let shift = x.map(|x| layer.h * layer.h * x);
                let hd = if single {
                    h_rho
                } else {
                    layer.h * layer.density
                };
                let start_node = layer.node_start + 1;
                factor_layer_interior(
                    &self.b1
                        [layer.coefficient_start + 1..layer.coefficient_start + layer.intervals],
                    &e[start_node..=(start_node + count)],
                    &mut ab[start_node - 1..start_node - 1 + count],
                    &mut swapped[start_node..start_node + count],
                    shift,
                    hd,
                    &mut u,
                    &mut v,
                    &mut d_norm,
                );
            }
            if medium + 1 < self.layers.len() {
                let node = layer.node_start + layer.intervals;
                let d = x.map(|x| self.layer_diagonal(x, medium, layer.intervals));
                factor_step(
                    d,
                    [e[node]; K],
                    [e[node + 1]; K],
                    &mut ab[node - 1],
                    &mut swapped[node],
                    &mut u,
                    &mut v,
                    &mut d_norm,
                );
            }
        }
        factor_step(
            bottom,
            [e[n - 1]; K],
            [e[n]; K],
            &mut ab[n - 2],
            &mut swapped[n - 1],
            &mut u,
            &mut v,
            &mut d_norm,
        );

        let eps3: [f64; K] =
            std::array::from_fn(|k| 100.0 * f64::EPSILON * (d_norm[k] + off_diagonal.norm));
        let eps4 = eps3.map(|eps3| n as f64 * eps3);
        for k in 0..K {
            ab[n - 1][0][k] = if u[k] == 0.0 { eps3[k] } else { u[k] };
            ab[n - 1][1][k] = 0.0;
        }
        let init_phi = eps4.map(|eps4| eps4 / (n as f64).sqrt());
        let norms = back_substitute_and_norms_shared(ab, swapped, e, init_phi);

        std::array::from_fn(|k| {
            if k >= active {
                return Ok(());
            }
            let norm = norms[k];
            if !norm.is_finite() || norm == 0.0 {
                Err(error(
                    "KR0303",
                    "inverse iteration failed to converge",
                    "modes",
                ))
            } else if norm >= 1.0 {
                Ok(())
            } else {
                #[cfg(test)]
                {
                    scratch.retries[k] += 1;
                }
                let d: Vec<_> = (0..n)
                    .map(self.shape_diagonals([x[k]]))
                    .map(|[v]| v)
                    .collect();
                let exact = inverse_iteration(&d, e)?;
                for (row, value) in ab.iter_mut().zip(exact) {
                    row[0][k] = value;
                }
                Ok(())
            }
        })
    }

    #[cfg(test)]
    #[allow(clippy::many_single_char_names)]
    fn mode_matrix(&self, x: f64) -> (Vec<f64>, Vec<f64>) {
        let last = self.layers.last().unwrap();
        let n = last.node_start + last.intervals + 1;
        let h_rho = self.h * self.case.water_density_g_cm3;
        let shift = self.h * self.h * x;
        let mut d = Vec::with_capacity(n);
        let mut e = vec![0.0; n + 1];
        for (medium, layer) in self.layers.iter().enumerate() {
            for i in usize::from(medium > 0)..=layer.intervals {
                d.push(if self.layers.len() == 1 {
                    (self.b1[i] - shift) / h_rho
                } else {
                    self.layer_diagonal(x, medium, i)
                });
                if i > 0 {
                    e[layer.node_start + i] = 1.0 / (layer.h * layer.density);
                }
            }
        }
        e[n] = 1.0 / (last.h * last.density);
        if self.case.surface_boundary == SurfaceBoundary::Vacuum && self.top_solids.is_empty() {
            d[0] = 1.0;
            e[1] = 0.0;
        } else if self.layers.len() == 1 {
            d[0] = self.surface_diagonal(x) / h_rho;
        }
        if self.case.bottom_boundary == BottomBoundary::Vacuum && self.bottom_solids.is_empty() {
            d[n - 1] = 1.0;
            e[n - 1] = 0.0;
        } else if self.layers.len() == 1 {
            d[n - 1] = self.bottom_diagonal(x) / h_rho;
        }
        (d, e)
    }

    fn shape_off_diagonal(&self) -> ShapeOffDiagonal {
        let last = self.layers.last().unwrap();
        let n = last.node_start + last.intervals + 1;
        let mut values = vec![0.0; n + 1];
        for layer in &self.layers {
            for i in 1..=layer.intervals {
                values[layer.node_start + i] = 1.0 / (layer.h * layer.density);
            }
        }
        values[n] = 1.0 / (last.h * last.density);
        if self.case.surface_boundary == SurfaceBoundary::Vacuum && self.top_solids.is_empty() {
            values[1] = 0.0;
        }
        if self.case.bottom_boundary == BottomBoundary::Vacuum && self.bottom_solids.is_empty() {
            values[n - 1] = 0.0;
        }
        let norm = values[1..n].iter().map(|v| v.abs()).sum();
        ShapeOffDiagonal { values, norm }
    }

    // The caller visits 0..n in order; interfaces belong to the layer above.
    // Boundary impedances are evaluated once, not once per inverse-iteration pass.
    fn shape_diagonals<const K: usize>(
        &self,
        x: [f64; K],
    ) -> impl FnMut(usize) -> [f64; K] + Clone + '_ {
        let single = self.layers.len() == 1;
        let h_rho = self.h * self.case.water_density_g_cm3;
        let last = self.layers.last().unwrap();
        let top = x.map(|x| {
            if self.case.surface_boundary == SurfaceBoundary::Vacuum && self.top_solids.is_empty() {
                1.0
            } else if single {
                self.surface_diagonal(x) / h_rho
            } else {
                self.layer_diagonal(x, 0, 0)
            }
        });
        let bottom = x.map(|x| {
            if self.case.bottom_boundary == BottomBoundary::Vacuum && self.bottom_solids.is_empty()
            {
                1.0
            } else if single {
                self.bottom_diagonal(x) / h_rho
            } else {
                self.layer_diagonal(x, self.layers.len() - 1, last.intervals)
            }
        });
        let n = last.node_start + last.intervals + 1;
        let mut layers = self.layers.iter().enumerate();
        let (mut medium, mut layer) = layers.next().unwrap();
        let mut shift = x.map(|x| layer.h * layer.h * x);
        let mut hd = if single {
            h_rho
        } else {
            layer.h * layer.density
        };
        // Keep diagonal arithmetic in the row loop, without a per-node call.
        #[inline(always)]
        move |node| {
            if node == 0 {
                return top;
            }
            if node == n - 1 {
                return bottom;
            }
            if !single {
                if node > layer.node_start + layer.intervals {
                    (medium, layer) = layers.next().unwrap();
                    shift = x.map(|x| layer.h * layer.h * x);
                    hd = layer.h * layer.density;
                }
                if node == layer.node_start + layer.intervals {
                    return x.map(|x| self.layer_diagonal(x, medium, layer.intervals));
                }
            }
            let coefficient = self.b1[layer.coefficient_start + node - layer.node_start];
            shift.map(|shift| (coefficient - shift) / hd)
        }
    }

    // Vector.f90 brackets samples on a single-precision depth grid.
    #[allow(clippy::cast_possible_truncation)]
    fn sample_brackets(&self) -> Vec<(usize, f32)> {
        let grid_depths = crate::solver::layers::grid(&self.layers, self.case.fluid_top_depth_m());
        self.case
            .mode_sample_depths_m
            .iter()
            .map(|&depth| {
                let depth = depth as f32;
                let upper = grid_depths
                    .partition_point(|&sample| sample < depth)
                    .clamp(1, grid_depths.len() - 1);
                let weight = (depth - grid_depths[upper - 1])
                    / (grid_depths[upper] - grid_depths[upper - 1]);
                (upper, weight)
            })
            .collect()
    }

    #[allow(clippy::float_cmp, clippy::needless_range_loop)]
    fn integrate_modes_lanes<const K: usize>(
        &self,
        ab: &[[[f64; K]; 2]],
    ) -> ([f64; K], [f64; K], [f64; K]) {
        let mut norm = [0.0; K];
        let mut slow = [0.0; K];
        let mut volume_loss = [0.0; K];
        for (layer, &has_loss) in self.layers.iter().zip(&self.layer_has_loss) {
            let h = layer.h;
            let half_h = 0.5 * h;
            let density = layer.density;
            let slow_denom = self.omega * self.omega * h * h;
            let b1 = &self.b1[layer.coefficient_start..=layer.coefficient_start + layer.intervals];
            let b1c =
                &self.b1c[layer.coefficient_start..=layer.coefficient_start + layer.intervals];
            let rows = &ab[layer.node_start..=layer.node_start + layer.intervals];

            let accumulate_endpoint = |row: [f64; K],
                                       b1_val: f64,
                                       b1c_val: f64,
                                       norm: &mut [f64; K],
                                       volume_loss: &mut [f64; K],
                                       slow: &mut [f64; K]| {
                let b1_plus_2 = b1_val + 2.0;
                for k in 0..K {
                    let mass = half_h * row[k] * row[k] / density;
                    norm[k] += mass;
                    volume_loss[k] += mass * b1c_val;
                    slow[k] += mass * b1_plus_2 / slow_denom;
                }
            };

            accumulate_endpoint(
                rows[0][0],
                b1[0],
                b1c[0],
                &mut norm,
                &mut volume_loss,
                &mut slow,
            );
            if layer.intervals > 1 {
                let interior_rows = &rows[1..layer.intervals];
                let interior_b1 = &b1[1..layer.intervals];
                if density == 1.0 && !has_loss {
                    (norm, slow) = integrate_layer_unit_lossless(
                        interior_rows,
                        interior_b1,
                        h,
                        slow_denom,
                        norm,
                        slow,
                    );
                    for v in &mut volume_loss {
                        if *v == 0.0 {
                            *v = 0.0;
                        }
                    }
                } else {
                    (norm, volume_loss, slow) = integrate_layer_general(
                        interior_rows,
                        interior_b1,
                        &b1c[1..layer.intervals],
                        h,
                        density,
                        slow_denom,
                        norm,
                        volume_loss,
                        slow,
                    );
                }
            }
            if layer.intervals > 0 {
                let last = layer.intervals;
                accumulate_endpoint(
                    rows[last][0],
                    b1[last],
                    b1c[last],
                    &mut norm,
                    &mut volume_loss,
                    &mut slow,
                );
            }
        }
        (norm, volume_loss, slow)
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::too_many_arguments,
        clippy::too_many_lines
    )]
    fn finish_mode_lane<const K: usize>(
        &self,
        x: f64,
        ab: &[[[f64; K]; 2]],
        lane: usize,
        mut norm: f64,
        volume_loss: f64,
        mut slow: f64,
        samples: &[(usize, f32)],
    ) -> Result<(NormalMode, Complex64), DiagnosticReport> {
        let n = ab.len();
        let phi0 = ab[0][0][lane];
        let phi_last = ab[n - 1][0][lane];
        if !self.top_solids.is_empty()
            || matches!(
                self.case.surface_boundary,
                SurfaceBoundary::ElasticHalfSpace { .. }
            )
        {
            let x1 = 0.999_999_9 * x;
            let x2 = 1.000_000_1 * x;
            norm += (self.surface_admittance(x2) - self.surface_admittance(x1)) / (x2 - x1)
                * phi0.powi(2);
        }
        if self.case.surface_boundary.is_half_space() {
            let gamma = (x - self.surface_complex_k2.re).sqrt();
            if self.case.surface_boundary == SurfaceBoundary::FluidHalfSpace {
                let x1 = 0.999_999_9 * x;
                let x2 = 1.000_000_1 * x;
                let derivative = (self.surface_gamma(x2).re - self.surface_gamma(x1).re)
                    / (self.case.surface_density_g_cm3 * (x2 - x1));
                norm += derivative * phi0.powi(2);
            }
            slow += phi0.powi(2)
                / (2.0
                    * gamma
                    * self.case.surface_density_g_cm3
                    * self.case.surface_sound_speed_mps.powi(2));
        }
        if self.case.bottom_boundary.is_half_space() || !self.bottom_solids.is_empty() {
            let gamma = (x - self.bottom_complex_k2.re).sqrt();
            let x1 = 0.999_999_9 * x;
            let x2 = 1.000_000_1 * x;
            let derivative = if !self.bottom_solids.is_empty()
                || matches!(
                    self.case.bottom_boundary,
                    BottomBoundary::ElasticHalfSpace { .. }
                ) {
                (self.bottom_admittance(x2) - self.bottom_admittance(x1)) / (x2 - x1)
            } else {
                (self.bottom_gamma(x2).re - self.bottom_gamma(x1).re)
                    / (self.case.bottom_density_g_cm3 * (x2 - x1))
            };
            norm += derivative * phi_last.powi(2);
            if self.case.bottom_boundary.is_half_space() {
                slow += phi_last.powi(2)
                    / (2.0
                        * gamma
                        * self.case.bottom_density_g_cm3
                        * self.case.bottom_sound_speed_mps.powi(2));
            }
        }
        if norm <= 0.0 || !norm.is_finite() || !slow.is_finite() {
            return Err(error("KR0303", "invalid mode normalization", "modes"));
        }
        let turning = self
            .layers
            .iter()
            .flat_map(|layer| (1..=layer.intervals).map(move |i| (layer, i)))
            .find(|(layer, i)| {
                self.b1[layer.coefficient_start + i] - layer.h * layer.h * x + 2.0 > 0.0
            })
            .map_or(n - 2, |(layer, i)| layer.node_start + i);
        let scale = if ab[turning][0][lane] < 0.0 {
            -norm.sqrt().recip()
        } else {
            norm.sqrt().recip()
        };
        // Vector.f90 interpolates into complex32 .mod samples.
        let eigenfunction = samples
            .iter()
            .map(|&(upper, weight)| {
                let left = ab[upper - 1][0][lane] * scale;
                let right = ab[upper][0][lane] * scale;
                let value = left as f32 + weight * (right - left) as f32;
                Complex64::new(f64::from(value), 0.0)
            })
            .collect();
        // BCImpedance returns the real admittance for mode finding and the
        // complex admittance for first-order attenuation (Normalize in kraken.f90).
        // Pinned top-half-space perturbation takes a default-kind CMPLX/SQRT.
        let scaled_phi0 = phi0 * scale;
        let scaled_phi_last = phi_last * scale;
        let top_loss = if self.case.surface_boundary.is_half_space() {
            let z = Complex64::new(x, 0.0) - self.surface_complex_k2;
            -f64::from(
                num_complex::Complex32::new(z.re as f32, z.im as f32)
                    .sqrt()
                    .im,
            ) * scaled_phi0.powi(2)
                / self.case.surface_density_g_cm3
        } else {
            0.0
        };
        let loss_k2 = volume_loss * scale * scale
            + top_loss
            + if self.case.bottom_boundary == BottomBoundary::FluidHalfSpace {
                -self.bottom_gamma(x).im * scaled_phi_last.powi(2) / self.case.bottom_density_g_cm3
            } else {
                0.0
            };
        let perturbation = Complex64::new(0.0, loss_k2)
            + super::scattering::perturbation(
                self.case,
                &self.layers,
                x.into(),
                self.omega,
                |i| self.b1[i].into(),
                |i| (ab[i][0][lane] * scale).into(),
            );
        let k = (x + perturbation).sqrt();
        Ok((
            NormalMode {
                horizontal_wavenumber_rad_per_m: k,
                phase_speed_mps: self.omega / k.re,
                group_speed_mps: x.sqrt() * norm / (self.omega * slow),
                attenuation_nepers_per_m: -k.im,
                eigenfunction,
            },
            perturbation,
        ))
    }
}

// Interior rows of K Sturm counts, away from boundary control flow. One operation
// per loop and a clamp without a branch let the compiler pack the lanes into vector
// divides; each lane still performs the scalar recurrence's operations, in order.
#[inline(never)]
#[allow(clippy::needless_range_loop)]
fn count_single_fluid_interior<const K: usize>(
    b1: &[f64],
    shift: [f64; K],
    mut pivot: [f64; K],
    mut count: [usize; K],
) -> ([f64; K], [usize; K]) {
    for &coefficient in b1 {
        let mut next = [0.0; K];
        for k in 0..K {
            next[k] = coefficient - shift[k];
        }
        let mut quotient = [0.0; K];
        for k in 0..K {
            quotient[k] = 1.0 / pivot[k];
        }
        for k in 0..K {
            next[k] -= quotient[k];
        }
        for k in 0..K {
            pivot[k] = if next[k].abs() < 1e-30 {
                -1e-30
            } else {
                next[k]
            };
        }
        for k in 0..K {
            count[k] += usize::from(pivot[k] > 0.0);
        }
    }
    (pivot, count)
}

// The same for a layer of a stack, whose diagonal has its own divide.
#[inline(never)]
#[allow(clippy::needless_range_loop)]
fn count_layered_fluid_interior<const K: usize>(
    b1: &[f64],
    x: [f64; K],
    h2: f64,
    hd: f64,
    e: f64,
    mut pivot: [f64; K],
    mut count: [usize; K],
) -> ([f64; K], [usize; K]) {
    let shift = x.map(|x| h2 * x);
    let e2 = e * e;
    for &coefficient in b1 {
        let mut next = [0.0; K];
        for k in 0..K {
            next[k] = coefficient - shift[k];
        }
        for k in 0..K {
            next[k] /= hd;
        }
        let mut quotient = [0.0; K];
        for k in 0..K {
            quotient[k] = e2 / pivot[k];
        }
        for k in 0..K {
            next[k] -= quotient[k];
        }
        for k in 0..K {
            pivot[k] = if next[k].abs() < 1e-30 {
                -1e-30
            } else {
                next[k]
            };
        }
        for k in 0..K {
            count[k] += usize::from(pivot[k] > 0.0);
        }
    }
    (pivot, count)
}

// RootFinderBrent.f90::ZBRENTX, including sequential assignments and its
// extended decimal exponent arithmetic. None is the pinned same-sign warning.
#[allow(clippy::float_cmp, clippy::many_single_char_names)]
fn brent(
    mut a: f64,
    mut b: f64,
    tolerance: f64,
    mut evaluate: impl FnMut(f64) -> Result<(f64, i32), DiagnosticReport>,
) -> Result<Option<f64>, DiagnosticReport> {
    let (mut fa, mut pa) = evaluate(a)?;
    let (mut fb, mut pb) = evaluate(b)?;
    if (fa > 0.0 && fb > 0.0) || (fa < 0.0 && fb < 0.0) {
        return Ok(None);
    }
    let (mut c, mut fc, mut pc, mut d, mut e) = (a, fa, pa, 0.0, 0.0);
    let (mut f1, mut f2) = (0.0_f64, 0.0_f64);
    let mut reset = true;
    loop {
        if reset {
            c = a;
            fc = fa;
            pc = pa;
            e = b - a;
            d = e;
            (f1, f2) = if pa < pb {
                (fc * 10_f64.powi(pc - pb), fb)
            } else {
                (fc, fb * 10_f64.powi(pb - pc))
            };
        }
        if f1.abs() < f2.abs() {
            a = b;
            b = c;
            c = a;
            fa = fb;
            pa = pb;
            fb = fc;
            pb = pc;
            fc = fa;
            pc = pa;
        }
        let tol = 2.0 * f64::from(1e-16_f32) * b.abs() + tolerance;
        let m = 0.5 * (c - b);
        if m.abs() <= tol || fb == 0.0 {
            return Ok(Some(b));
        }
        (f1, f2) = if pa < pb {
            (fa * 10_f64.powi(pa - pb), fb)
        } else {
            (fa, fb * 10_f64.powi(pb - pa))
        };
        if e.abs() < tol || f1.abs() <= f2.abs() {
            e = m;
            d = e;
        } else {
            let mut s = fb / fa * 10_f64.powi(pb - pa);
            let (mut p, mut q) = if a == c {
                (2.0 * m * s, 1.0 - s)
            } else {
                let q = fa / fc * 10_f64.powi(pa - pc);
                let r = fb / fc * 10_f64.powi(pb - pc);
                (
                    s * (2.0 * m * q * (q - r) - (b - a) * (r - 1.0)),
                    (q - 1.0) * (r - 1.0) * (s - 1.0),
                )
            };
            if p > 0.0 {
                q = -q;
            } else {
                p = -p;
            }
            s = e;
            e = d;
            if 2.0 * p < 3.0 * m * q - (tol * q).abs() && p < (0.5 * s * q).abs() {
                d = p / q;
            } else {
                e = m;
                d = e;
            }
        }
        a = b;
        fa = fb;
        pa = pb;
        b += if d.abs() > tol {
            d
        } else if m > 0.0 {
            tol
        } else {
            -tol
        };
        (fb, pb) = evaluate(b)?;
        reset = (fb > 0.0) == (fc > 0.0);
    }
}

// Scalar fallback and test oracle, retaining the original three iterations and factors.
// Specialized real tridiagonal inverse iteration, with row interchanges, from InverseIterationMod.f90.
#[allow(clippy::cast_precision_loss, clippy::many_single_char_names)]
fn inverse_iteration(d: &[f64], e: &[f64]) -> Result<Vec<f64>, DiagnosticReport> {
    let n = d.len();
    let eps3 = 100.0
        * f64::EPSILON
        * (d.iter().map(|v| v.abs()).sum::<f64>() + e[1..n].iter().map(|v| v.abs()).sum::<f64>());
    let eps4 = n as f64 * eps3;
    let mut a = vec![0.0; n];
    let mut b = vec![0.0; n];
    let mut c = vec![0.0; n];
    let mut multipliers = vec![0.0; n];
    let mut swapped = vec![false; n];
    let mut u = d[0];
    let mut v = e[1];
    for i in 1..n {
        if e[i].abs() >= u.abs() {
            let ratio = u / e[i];
            multipliers[i] = ratio;
            swapped[i] = true;
            a[i - 1] = e[i];
            b[i - 1] = d[i];
            c[i - 1] = e[i + 1];
            u = v - ratio * d[i];
            v = -ratio * e[i + 1];
        } else {
            let ratio = e[i] / u;
            multipliers[i] = ratio;
            a[i - 1] = u;
            b[i - 1] = v;
            u = d[i] - ratio * v;
            v = e[i + 1];
        }
    }
    a[n - 1] = if u == 0.0 { eps3 } else { u };
    c[n - 2] = 0.0;
    let mut phi = vec![eps4 / (n as f64).sqrt(); n];
    for _ in 0..3 {
        let mut next = 0.0;
        let mut next2 = 0.0;
        for i in (0..n).rev() {
            phi[i] = (phi[i] - b[i] * next - c[i] * next2) / a[i];
            next2 = next;
            next = phi[i];
        }
        let norm: f64 = phi.iter().map(|x| x.abs()).sum();
        if !norm.is_finite() || norm == 0.0 {
            break;
        }
        if norm >= 1.0 {
            return Ok(phi);
        }
        for value in &mut phi {
            *value *= eps4 / norm;
        }
        for i in 1..n {
            if swapped[i] {
                phi.swap(i, i - 1);
            }
            phi[i] -= multipliers[i] * phi[i - 1];
        }
    }
    Err(error(
        "KR0303",
        "inverse iteration failed to converge",
        "modes",
    ))
}

// Must inline into `factor_layer_interior` so K=8 stays in SIMD registers without per-row calls.
#[inline(always)]
#[allow(
    clippy::inline_always,
    clippy::many_single_char_names,
    clippy::needless_range_loop,
    clippy::too_many_arguments
)]
fn factor_step<const K: usize>(
    d: [f64; K],
    e_i: [f64; K],
    e_next: [f64; K],
    ab_prev: &mut [[f64; K]; 2],
    swapped_out: &mut u8,
    u: &mut [f64; K],
    v: &mut [f64; K],
    d_norm: &mut [f64; K],
) {
    for k in 0..K {
        d_norm[k] += d[k].abs();
    }
    let mut swap = [false; K];
    let mut mask = 0u8;
    for k in 0..K {
        swap[k] = e_i[k].abs() >= u[k].abs();
        mask |= u8::from(swap[k]) << k;
    }
    *swapped_out = mask;
    let mut den = [0.0; K];
    let mut num = [0.0; K];
    for k in 0..K {
        den[k] = if swap[k] { e_i[k] } else { u[k] };
        num[k] = if swap[k] { u[k] } else { e_i[k] };
    }
    let mut ratio = [0.0; K];
    for k in 0..K {
        ratio[k] = num[k] / den[k];
    }
    let mut b = [0.0; K];
    let mut rhs = [0.0; K];
    for k in 0..K {
        b[k] = if swap[k] { d[k] } else { v[k] };
        rhs[k] = if swap[k] { v[k] } else { d[k] };
    }
    ab_prev[0] = den;
    ab_prev[1] = b;
    for k in 0..K {
        u[k] = rhs[k] - ratio[k] * b[k];
    }
    for k in 0..K {
        v[k] = if swap[k] {
            -ratio[k] * e_next[k]
        } else {
            e_next[k]
        };
    }
}

#[inline(never)]
#[allow(
    clippy::many_single_char_names,
    clippy::needless_range_loop,
    clippy::too_many_arguments
)]
fn factor_layer_interior<const K: usize>(
    b1: &[f64],
    e: &[f64],
    ab: &mut [[[f64; K]; 2]],
    swapped: &mut [u8],
    shift: [f64; K],
    hd: f64,
    u: &mut [f64; K],
    v: &mut [f64; K],
    d_norm: &mut [f64; K],
) {
    let count = b1.len();
    assert!(e.len() == count + 1 && ab.len() == count && swapped.len() == count);
    let mut u_cur = *u;
    let mut v_cur = *v;
    let mut norm_cur = *d_norm;
    for i in 0..count {
        let coefficient = b1[i];
        let mut d = [0.0; K];
        for k in 0..K {
            d[k] = (coefficient - shift[k]) / hd;
        }
        factor_step(
            d,
            [e[i]; K],
            [e[i + 1]; K],
            &mut ab[i],
            &mut swapped[i],
            &mut u_cur,
            &mut v_cur,
            &mut norm_cur,
        );
    }
    *u = u_cur;
    *v = v_cur;
    *d_norm = norm_cur;
}

#[inline(never)]
#[allow(clippy::needless_range_loop)]
fn back_substitute_and_norms_shared<const K: usize>(
    ab: &mut [[[f64; K]; 2]],
    swapped: &[u8],
    e: &[f64],
    init_phi: [f64; K],
) -> [f64; K] {
    let n = ab.len();
    assert!(n >= 2 && swapped.len() == n && e.len() == n + 1);
    let mut next = [0.0; K];
    let mut next2 = [0.0; K];
    // The last two c entries are always zero, even after a pivot swap.
    for i in (n - 2..n).rev() {
        let row_a = ab[i][0];
        let row_b = ab[i][1];
        let mut cur = [0.0; K];
        for k in 0..K {
            cur[k] = (init_phi[k] - row_b[k] * next[k] - 0.0 * next2[k]) / row_a[k];
        }
        ab[i][0] = cur;
        next2 = next;
        next = cur;
    }
    for i in (0..n - 2).rev() {
        let mask = swapped[i + 1];
        let e_next2 = e[i + 2];
        let mut c = [0.0; K];
        for k in 0..K {
            c[k] = if mask & (1u8 << k) != 0 { e_next2 } else { 0.0 };
        }
        let row_a = ab[i][0];
        let row_b = ab[i][1];
        let mut num = [0.0; K];
        for k in 0..K {
            num[k] = init_phi[k] - row_b[k] * next[k];
        }
        for k in 0..K {
            num[k] -= c[k] * next2[k];
        }
        let mut cur = [0.0; K];
        for k in 0..K {
            cur[k] = num[k] / row_a[k];
        }
        ab[i][0] = cur;
        next2 = next;
        next = cur;
    }
    // Single sequential pass across all K lanes; -0.0 matches f64::sum() identity.
    let mut norms = [-0.0_f64; K];
    for row in ab.iter() {
        let phi = row[0];
        for k in 0..K {
            norms[k] += phi[k].abs();
        }
    }
    norms
}

#[inline(never)]
#[allow(clippy::needless_range_loop)]
fn integrate_layer_unit_lossless<const K: usize>(
    rows: &[[[f64; K]; 2]],
    b1: &[f64],
    h: f64,
    slow_denom: f64,
    mut norm: [f64; K],
    mut slow: [f64; K],
) -> ([f64; K], [f64; K]) {
    assert_eq!(rows.len(), b1.len());
    for (row, &b1_val) in rows.iter().zip(b1) {
        let phi = row[0];
        let b1_plus_2 = b1_val + 2.0;
        let mut mass = [0.0; K];
        for k in 0..K {
            mass[k] = h * phi[k] * phi[k];
        }
        for k in 0..K {
            norm[k] += mass[k];
        }
        let mut slow_num = [0.0; K];
        for k in 0..K {
            slow_num[k] = mass[k] * b1_plus_2;
        }
        for k in 0..K {
            slow[k] += slow_num[k] / slow_denom;
        }
    }
    (norm, slow)
}

#[inline(never)]
#[allow(clippy::needless_range_loop, clippy::too_many_arguments)]
fn integrate_layer_general<const K: usize>(
    rows: &[[[f64; K]; 2]],
    b1: &[f64],
    b1c: &[f64],
    h: f64,
    density: f64,
    slow_denom: f64,
    mut norm: [f64; K],
    mut volume_loss: [f64; K],
    mut slow: [f64; K],
) -> ([f64; K], [f64; K], [f64; K]) {
    assert!(rows.len() == b1.len() && rows.len() == b1c.len());
    for ((row, &b1_val), &b1c_val) in rows.iter().zip(b1).zip(b1c) {
        let phi = row[0];
        let b1_plus_2 = b1_val + 2.0;
        let mut mass = [0.0; K];
        for k in 0..K {
            mass[k] = h * phi[k] * phi[k] / density;
        }
        for k in 0..K {
            norm[k] += mass[k];
        }
        for k in 0..K {
            volume_loss[k] += mass[k] * b1c_val;
        }
        let mut slow_num = [0.0; K];
        for k in 0..K {
            slow_num[k] = mass[k] * b1_plus_2;
        }
        for k in 0..K {
            slow[k] += slow_num[k] / slow_denom;
        }
    }
    (norm, volume_loss, slow)
}

// Row-major scratch interleaves independent scalar recurrences, never modal sums.
#[cfg(test)]
#[allow(
    clippy::cast_precision_loss,
    clippy::many_single_char_names,
    clippy::needless_range_loop,
    clippy::too_many_lines
)]
fn inverse_iteration_lanes<const K: usize>(
    diagonals: &(impl FnMut(usize) -> [f64; K] + Clone),
    off_diagonals: [&[f64]; K],
    off_diagonal_norms: [f64; K],
    scratch: &mut ShapeScratch<K>,
) -> [Result<(), DiagnosticReport>; K] {
    let ShapeScratch { ab, swapped, .. } = scratch;
    let n = ab.len();
    assert!(n >= 2 && swapped.len() == n && off_diagonals.iter().all(|e| e.len() == n + 1));
    let mut diagonal = diagonals.clone();
    let mut u = diagonal(0);
    let mut d_norm = u.map(f64::abs);
    let mut v: [f64; K] = std::array::from_fn(|k| off_diagonals[k][1]);
    for i in 1..n {
        let d = diagonal(i);
        let e_i: [f64; K] = std::array::from_fn(|k| off_diagonals[k][i]);
        let e_next: [f64; K] = std::array::from_fn(|k| off_diagonals[k][i + 1]);
        factor_step(
            d,
            e_i,
            e_next,
            &mut ab[i - 1],
            &mut swapped[i],
            &mut u,
            &mut v,
            &mut d_norm,
        );
    }
    let eps3: [f64; K] =
        std::array::from_fn(|k| 100.0 * f64::EPSILON * (d_norm[k] + off_diagonal_norms[k]));
    let eps4 = eps3.map(|eps3| n as f64 * eps3);
    for k in 0..K {
        ab[n - 1][0][k] = if u[k] == 0.0 { eps3[k] } else { u[k] };
        ab[n - 1][1][k] = 0.0;
    }
    let init_phi = eps4.map(|eps4| eps4 / (n as f64).sqrt());
    let mut next = [0.0; K];
    let mut next2 = [0.0; K];
    for i in (n - 2..n).rev() {
        let row_a = ab[i][0];
        let row_b = ab[i][1];
        let mut cur = [0.0; K];
        for k in 0..K {
            cur[k] = (init_phi[k] - row_b[k] * next[k] - 0.0 * next2[k]) / row_a[k];
        }
        ab[i][0] = cur;
        next2 = next;
        next = cur;
    }
    for i in (0..n - 2).rev() {
        let mask = swapped[i + 1];
        let e_next2: [f64; K] = std::array::from_fn(|k| off_diagonals[k][i + 2]);
        let mut c = [0.0; K];
        for k in 0..K {
            c[k] = if mask & (1u8 << k) != 0 {
                e_next2[k]
            } else {
                0.0
            };
        }
        let row_a = ab[i][0];
        let row_b = ab[i][1];
        let mut num = [0.0; K];
        for k in 0..K {
            num[k] = init_phi[k] - row_b[k] * next[k];
        }
        for k in 0..K {
            num[k] -= c[k] * next2[k];
        }
        let mut cur = [0.0; K];
        for k in 0..K {
            cur[k] = num[k] / row_a[k];
        }
        ab[i][0] = cur;
        next2 = next;
        next = cur;
    }
    let mut norms = [-0.0_f64; K];
    for row in ab.iter() {
        let phi = row[0];
        for k in 0..K {
            norms[k] += phi[k].abs();
        }
    }
    std::array::from_fn(|k| {
        let norm = norms[k];
        if !norm.is_finite() || norm == 0.0 {
            Err(error(
                "KR0303",
                "inverse iteration failed to converge",
                "modes",
            ))
        } else if norm >= 1.0 {
            Ok(())
        } else {
            let d: Vec<_> = (0..n).map(diagonals.clone()).map(|row| row[k]).collect();
            let exact = inverse_iteration(&d, off_diagonals[k])?;
            for (row, value) in ab.iter_mut().zip(exact) {
                row[0][k] = value;
            }
            Ok(())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_MODE_LIMIT, MAX_WORK, Mesh, Meshes, SHAPE_LANES, ShapeScratch, WIDE_SHAPE_LANES, brent,
        inverse_iteration, inverse_iteration_lanes as iterate_lanes, solve,
    };
    use crate::solver::{elastic, layers, pekeris, refinement::Refinement};
    use crate::{
        Case, DiagnosticReport, Interpolation, NormalMode, legacy::load_case,
        solver::profile::Profile,
    };
    use num_complex::Complex64;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::{cell::Cell, path::Path};

    thread_local! {
        static PROBE_SHAPE_ALLOCATION: Cell<bool> = const { Cell::new(false) };
    }

    // Lane scratches allocated on any thread for meshes of `COUNTED_ROWS` rows.
    // Only the admission test uses 4,003 rows (4,002 mesh points; no fixture
    // does), so tests running alongside cannot disturb the count. Zero is off.
    static COUNTED_ROWS: AtomicUsize = AtomicUsize::new(0);
    static COUNTED_LANE_SCRATCHES: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn probe_shape_allocation(lanes: usize, rows: usize) {
        if (lanes == SHAPE_LANES || lanes == WIDE_SHAPE_LANES)
            && rows != 0
            && rows == COUNTED_ROWS.load(Ordering::Relaxed)
        {
            COUNTED_LANE_SCRATCHES.fetch_add(1, Ordering::Relaxed);
        }
        if PROBE_SHAPE_ALLOCATION.with(Cell::get) {
            std::panic::panic_any((lanes, rows));
        }
    }

    fn poison_scratch<const K: usize>(scratch: &mut ShapeScratch<K>) {
        scratch.ab.fill([[f64::NAN; K]; 2]);
        scratch.swapped.fill(0xFF);
    }

    // One refinement's mesh, as `solve` builds it.
    fn fixture_mesh(case: &Case, multiplier: usize) -> Result<Mesh<'_>, DiagnosticReport> {
        Mesh::new(&Meshes::new(case)?, multiplier)
    }

    fn assert_inverse_result(
        actual: Result<Vec<f64>, DiagnosticReport>,
        expected: Result<Vec<f64>, DiagnosticReport>,
    ) {
        match (actual, expected) {
            (Ok(actual), Ok(expected)) => assert_eq!(
                actual.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                expected.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
            ),
            (Err(actual), Err(expected)) => {
                assert_eq!(actual.diagnostics(), expected.diagnostics());
            }
            (actual, expected) => panic!("batch {actual:?}, scalar {expected:?}"),
        }
    }

    fn reused_iterations<const K: usize>(
        matrices: &[(Vec<f64>, Vec<f64>); K],
        scratch: &mut ShapeScratch<K>,
    ) -> [Result<Vec<f64>, DiagnosticReport>; K] {
        let n = matrices[0].0.len();
        scratch.resize(n);
        let results = iterate_lanes(
            &|i| std::array::from_fn(|k| matrices[k].0[i]),
            std::array::from_fn(|k| matrices[k].1.as_slice()),
            std::array::from_fn(|k| matrices[k].1[1..n].iter().map(|v| v.abs()).sum()),
            scratch,
        );
        let mut results = results.into_iter().enumerate();
        std::array::from_fn(|_| {
            let (lane, result) = results.next().unwrap();
            result.map(|()| scratch.gather(lane))
        })
    }

    fn inverse_iteration_lanes<const K: usize>(
        matrices: &[(Vec<f64>, Vec<f64>); K],
    ) -> [Result<Vec<f64>, DiagnosticReport>; K] {
        reused_iterations(matrices, &mut ShapeScratch::new(0))
    }

    #[test]
    fn reused_scalar_scratch_recovers_after_failure() {
        let mut scratch = ShapeScratch::<1>::new(4);
        let ab = scratch.ab.as_ptr();
        for (diagonal, off_diagonal, succeeds) in [
            (
                vec![1.0, 2.0, 2.0, 1.0],
                vec![0.0, 1.0, 1.0, 1.0, 1.0],
                true,
            ),
            (vec![0.0; 4], vec![0.0; 5], false),
            (vec![2e-14, 1.0, 1.0, 1.0], vec![0.0; 5], true),
        ] {
            poison_scratch(&mut scratch);
            let expected = inverse_iteration(&diagonal, &off_diagonal);
            assert_eq!(expected.is_ok(), succeeds);
            let [actual] = reused_iterations(&[(diagonal, off_diagonal)], &mut scratch);
            assert_inverse_result(actual, expected);
            assert_eq!(scratch.ab.as_ptr(), ab);
        }
    }

    #[test]
    fn inverse_iteration_lanes_accept_third_pass_convergence() {
        let diagonal = vec![4.440_892_098_500_725e-14, 1.0];
        let eps3 = 100.0 * f64::EPSILON * (diagonal[0] + diagonal[1]);
        let eps4 = 2.0 * eps3;
        let mut expected = vec![eps4 / 2.0_f64.sqrt(); 2];
        // A diagonal system has no swaps or forward-substitution contribution.
        for pass in 0..3 {
            for (value, d) in expected.iter_mut().zip(&diagonal) {
                *value /= d;
            }
            let norm: f64 = expected.iter().map(|v| v.abs()).sum();
            assert_eq!(norm >= 1.0, pass == 2, "pass {pass}: norm {norm}");
            if pass < 2 {
                for value in &mut expected {
                    *value *= eps4 / norm;
                }
            }
        }
        assert_inverse_result(inverse_iteration(&diagonal, &[0.0; 3]), Ok(expected));
        let matrices = [
            (vec![2e-14, 1.0], vec![0.0; 3]),
            (vec![4e-14, 1.0], vec![0.0; 3]),
            (diagonal, vec![0.0; 3]),
            (vec![1.0, 1.0], vec![0.0; 3]),
        ];
        let mut scratch = ShapeScratch::new(2);
        for start in 0..SHAPE_LANES {
            let rotated: [_; SHAPE_LANES] =
                std::array::from_fn(|k| matrices[(start + k) % SHAPE_LANES].clone());
            poison_scratch(&mut scratch);
            for (actual, (d, e)) in reused_iterations(&rotated, &mut scratch)
                .into_iter()
                .zip(&rotated)
            {
                assert_inverse_result(actual, inverse_iteration(d, e));
            }
        }
    }

    #[test]
    fn inverse_iteration_fallback_matches_scalar_with_swaps_and_converged_lanes() {
        let diagonal = vec![1.0, 1.0 + 2e-13];
        let off_diagonal = vec![0.0, 1.0, 1.0];
        let eps3 = 100.0 * f64::EPSILON * (diagonal.iter().sum::<f64>() + 1.0);
        let initial = 2.0 * eps3 / 2.0_f64.sqrt();
        // The first elimination swaps rows; its unscaled first back solve is too small.
        let last = initial / (1.0 - diagonal[1]);
        let first = initial - diagonal[1] * last;
        let norm = first.abs() + last.abs();
        assert!(norm > 0.0 && norm < 1.0, "first-pass norm: {norm}");
        let expected = inverse_iteration(&diagonal, &off_diagonal).unwrap();
        assert!(expected.iter().map(|v| v.abs()).sum::<f64>() >= 1.0);
        let matrices = [
            (diagonal, off_diagonal),
            (vec![1.0, 1.0 + 1e-14], vec![0.0, 1.0, 1.0]),
            (vec![4.440_892_098_500_725e-14, 1.0], vec![0.0; 3]),
            (vec![2e-14, 1.0], vec![0.0; 3]),
        ];
        let mut scalar = ShapeScratch::<1>::new(2);
        let mut lanes = ShapeScratch::<SHAPE_LANES>::new(2);
        for start in 0..SHAPE_LANES {
            let rotated = std::array::from_fn(|k| matrices[(start + k) % SHAPE_LANES].clone());
            poison_scratch(&mut lanes);
            for (actual, matrix) in reused_iterations(&rotated, &mut lanes)
                .into_iter()
                .zip(&rotated)
            {
                assert_inverse_result(actual, inverse_iteration(&matrix.0, &matrix.1));
                poison_scratch(&mut scalar);
                let [actual] = reused_iterations(std::array::from_ref(matrix), &mut scalar);
                assert_inverse_result(actual, inverse_iteration(&matrix.0, &matrix.1));
            }
        }
    }

    #[test]
    fn inverse_iteration_lanes_keep_independent_stops_and_failures() {
        let matrices = [
            (vec![2e-14, 1.0], vec![0.0; 3]),
            (vec![4e-14, 1.0], vec![0.0; 3]),
            (vec![1.0, 1.0], vec![0.0; 3]),
            (vec![0.0, 0.0], vec![0.0; 3]),
        ];
        // Diagonal systems: lane 0 stops after one back solve, lane 1 after two;
        // lane 2 exhausts three iterations, lane 3 stops at its first NaN norm.
        for (lane, (d, e)) in matrices.iter().enumerate().take(2) {
            let eps3 = 100.0 * f64::EPSILON * (d[0] + d[1]);
            let eps4 = 2.0 * eps3;
            let initial = eps4 / 2.0_f64.sqrt();
            let mut expected = vec![initial / d[0], initial / d[1]];
            let norm: f64 = expected.iter().sum();
            if lane == 0 {
                assert!(norm >= 1.0);
            } else {
                assert!(norm < 1.0);
                for (value, diagonal) in expected.iter_mut().zip(d) {
                    *value *= eps4 / norm;
                    *value /= diagonal;
                }
                assert!(expected.iter().sum::<f64>() >= 1.0);
            }
            assert_inverse_result(inverse_iteration(d, e), Ok(expected));
        }
        assert!(inverse_iteration(&matrices[2].0, &matrices[2].1).is_err());
        assert!(inverse_iteration(&matrices[3].0, &matrices[3].1).is_err());
        let mut scratch = ShapeScratch::new(2);
        for start in 0..2 * SHAPE_LANES {
            let rotated: [_; SHAPE_LANES] =
                std::array::from_fn(|k| matrices[(start + k) % SHAPE_LANES].clone());
            // Poison even the unwritten end rows; none may leak into a later batch.
            poison_scratch(&mut scratch);
            for ((actual, fresh), (d, e)) in reused_iterations(&rotated, &mut scratch)
                .into_iter()
                .zip(inverse_iteration_lanes(&rotated))
                .zip(&rotated)
            {
                assert_inverse_result(actual.clone(), fresh);
                assert_inverse_result(actual, inverse_iteration(d, e));
                assert_inverse_result(
                    reused_iterations(&[(d.clone(), e.clone())], &mut ShapeScratch::new(0))[0]
                        .clone(),
                    inverse_iteration(d, e),
                );
            }
        }
    }

    #[test]
    fn inverse_iteration_lanes_match_scalar_pivot_swaps_and_zero_pivots() {
        let mut scratch = ShapeScratch::new(0);
        for matrices in [
            [
                (vec![1.0, 1.0], vec![0.0, 1.0, 1.0]),
                (vec![1.0, 1.0 + 1e-14], vec![0.0, 1.0, 1.0]),
                (vec![0.0, 1.0], vec![0.0, 1.0, 1.0]),
                (vec![f64::INFINITY, 1.0], vec![0.0, 1.0, 1.0]),
            ],
            [
                (vec![0.0, 2.0, 2.0, 2.0], vec![0.0, 1.0, 1.0, 1.0, 1.0]),
                // No swaps and a zero final pivot: stale c values must not survive.
                (vec![2.0, 2.0, 2.0, 0.75], vec![0.0, 1.0, 1.0, 1.0, 1.0]),
                (vec![1.0, 2.0, 2.0, 1.0], vec![0.0, 1.0, 1.0, 1.0, 1.0]),
                // eps3 underflows to zero, so the first back solve has zero norm.
                (vec![f64::from_bits(1); 4], vec![0.0; 5]),
            ],
        ] {
            for start in 0..SHAPE_LANES {
                let rotated: [_; SHAPE_LANES] =
                    std::array::from_fn(|k| matrices[(start + k) % SHAPE_LANES].clone());
                scratch.resize(rotated[0].0.len());
                poison_scratch(&mut scratch);
                for ((actual, fresh), (d, e)) in reused_iterations(&rotated, &mut scratch)
                    .into_iter()
                    .zip(inverse_iteration_lanes(&rotated))
                    .zip(&rotated)
                {
                    assert_inverse_result(actual.clone(), fresh);
                    assert_inverse_result(actual, inverse_iteration(d, e));
                }
            }
        }
    }

    fn mode_bits((mode, perturbation): &(NormalMode, Complex64)) -> Vec<u64> {
        [
            mode.horizontal_wavenumber_rad_per_m.re,
            mode.horizontal_wavenumber_rad_per_m.im,
            mode.phase_speed_mps,
            mode.group_speed_mps,
            mode.attenuation_nepers_per_m,
            perturbation.re,
            perturbation.im,
        ]
        .into_iter()
        .chain(mode.eigenfunction.iter().flat_map(|v| [v.re, v.im]))
        .map(f64::to_bits)
        .collect()
    }

    #[test]
    fn shape_matrix_matches_parent_on_fixture_meshes() {
        let bits = |values: &[f64]| values.iter().map(|v| v.to_bits()).collect::<Vec<_>>();
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut paths: Vec<_> = std::fs::read_dir(fixtures)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "env")
                    && path.with_extension("flp").exists()
            })
            .collect();
        paths.sort();
        let (mut meshes, mut comparisons, mut solid_meshes, mut multilayer_meshes) = (0, 0, 0, 0);
        let mut covered = [false; 5];
        let mut diagonal = Vec::new();
        for path in paths {
            let Ok(case) = load_case(&path, path.with_extension("flp")) else {
                continue;
            };
            let Ok(source) = Meshes::new(&case) else {
                continue;
            };
            for multiplier in [1, 2] {
                let Ok(mesh) = Mesh::new(&source, multiplier) else {
                    continue;
                };
                meshes += 1;
                solid_meshes +=
                    usize::from(!mesh.top_solids.is_empty() || !mesh.bottom_solids.is_empty());
                multilayer_meshes += usize::from(mesh.layers.len() > 1);
                for (seen, present) in covered.iter_mut().zip([
                    case.surface_boundary == crate::SurfaceBoundary::Vacuum
                        || case.bottom_boundary == crate::BottomBoundary::Vacuum,
                    case.surface_boundary == crate::SurfaceBoundary::Rigid
                        || case.bottom_boundary == crate::BottomBoundary::Rigid,
                    case.surface_boundary.is_half_space() || case.bottom_boundary.is_half_space(),
                    !mesh.top_solids.is_empty(),
                    !mesh.bottom_solids.is_empty(),
                ]) {
                    *seen |= present;
                }
                let off_diagonal = mesh.shape_off_diagonal();
                diagonal.resize(off_diagonal.values.len() - 1, f64::NAN);
                let top = (mesh.omega / mesh.min_speed).powi(2);
                for x in [
                    0.0,
                    -0.0,
                    top * 0.5,
                    top,
                    mesh.bottom_k2,
                    mesh.surface_k2,
                    mesh.bottom_k2.next_up(),
                    mesh.surface_k2.next_down(),
                ] {
                    let (expected_d, expected_e) = mesh.mode_matrix(x);
                    diagonal.fill(f64::NAN);
                    for (value, [d]) in diagonal
                        .iter_mut()
                        .zip((0..expected_d.len()).map(mesh.shape_diagonals([x])))
                    {
                        *value = d;
                    }
                    let label = format!("{} multiplier={multiplier} x={x}", path.display());
                    assert_eq!(bits(&diagonal), bits(&expected_d), "diagonal: {label}");
                    assert_eq!(
                        bits(&off_diagonal.values),
                        bits(&expected_e),
                        "off-diagonal: {label}"
                    );
                    let norm: f64 = expected_e[1..expected_d.len()]
                        .iter()
                        .map(|v| v.abs())
                        .sum();
                    assert_eq!(off_diagonal.norm.to_bits(), norm.to_bits(), "norm: {label}");
                    comparisons += 1;
                }
            }
        }
        assert!(meshes > 200 && solid_meshes > 0 && multilayer_meshes > 0);
        assert!(
            covered.into_iter().all(|seen| seen),
            "missing boundary/cap coverage: {covered:?}"
        );
        println!(
            "parent matrix oracle: {comparisons} comparisons across {meshes} meshes ({solid_meshes} finite-solid, {multilayer_meshes} multilayer)"
        );
    }

    #[test]
    fn on_the_fly_diagonal_lanes_match_matrix_at_layer_and_boundary_nodes() {
        for name in [
            "FluidBoundaryVV",
            "FluidBoundaryAA",
            "LayeredBoundaryVV",
            "LayeredBoundaryAA",
            "LayeredFluidFractional",
            "LayeredFluidThree",
            "ElasticHalfTopN",
            "ElasticHalfBottomN",
            "ElasticHalfBothN",
            "FiniteElasticTopN",
            "FiniteElasticBottomN",
            "FiniteElasticBothN",
            "FiniteElasticVacuum",
            "FiniteElasticRigid",
        ] {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let case = load_case(root.with_extension("env"), root.with_extension("flp")).unwrap();
            for multiplier in [1, 2] {
                let mesh = fixture_mesh(&case, multiplier).unwrap();
                let x = [
                    0.0,
                    -0.0,
                    mesh.bottom_k2.next_up(),
                    (mesh.omega / mesh.min_speed).powi(2),
                ];
                let n = mesh.shape_off_diagonal().values.len() - 1;
                let actual: Vec<_> = (0..n).map(mesh.shape_diagonals(x)).collect();
                for (k, x) in x.into_iter().enumerate() {
                    let expected = mesh.mode_matrix(x).0;
                    let scalar: Vec<_> = (0..n)
                        .map(mesh.shape_diagonals([x]))
                        .map(|[d]| d.to_bits())
                        .collect();
                    let bits: Vec<_> = expected.iter().map(|d| d.to_bits()).collect();
                    assert_eq!(scalar, bits, "{name}, mesh {multiplier}, scalar {x}");
                    assert_eq!(actual.len(), expected.len(), "{name}");
                    assert_eq!(
                        actual
                            .iter()
                            .map(|row| row[k].to_bits())
                            .collect::<Vec<_>>(),
                        bits,
                        "{name}, mesh {multiplier}, lane {k}"
                    );
                }
            }
        }
    }

    // Intercept the first scratch on the caller before the roots are used.
    fn first_shape_scratch(mesh: &Mesh, roots: &[f64], lane_bytes: usize) -> (usize, usize) {
        PROBE_SHAPE_ALLOCATION.set(true);
        let allocation = std::panic::catch_unwind(|| mesh.modes_within(roots, lane_bytes));
        PROBE_SHAPE_ALLOCATION.set(false);
        *allocation
            .expect_err("admission must reach scratch initialization")
            .downcast::<(usize, usize)>()
            .expect("scratch allocation probe")
    }

    #[test]
    fn lane_admission_keeps_lane_scratch_and_shared_off_diagonal_in_budget() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Pekeris");
        let mut input = load_case(root.with_extension("env"), root.with_extension("flp"))
            .unwrap()
            .into_definition();
        input.mesh_points = 58;
        let case = Case::from_definition(input).unwrap();
        let mesh = fixture_mesh(&case, 1).unwrap();
        assert_eq!(mesh.b1.len(), 59);
        // One worker charges 59 × 65 bytes for K=4 (or 59 × 129 for K=8), plus 60 × 8 for shared e;
        // admitted workers pad short tails inside their lane scratch and never allocate a scalar scratch.
        for threads in [1, 4] {
            for (lane_bytes, width) in [(4_315, 4), (4_314, 1)] {
                let actual = crate::parallelism::with_threads(
                    std::num::NonZeroUsize::new(threads).unwrap(),
                    || first_shape_scratch(&mesh, &[0.0; 4], lane_bytes),
                );
                assert_eq!(actual, (width, 59), "{lane_bytes} bytes, {threads} threads");
            }
        }
        // With more roots than SHAPE_LANES * threads, K=8 is selected when all threads fit,
        // and falls back to K=4 one byte below the K=8 threshold.
        for (lane_bytes, width) in [(8_091, 8), (8_090, 4)] {
            let actual = crate::parallelism::with_threads(std::num::NonZeroUsize::MIN, || {
                first_shape_scratch(&mesh, &[0.0; 5], lane_bytes)
            });
            assert_eq!(actual, (width, 59), "{lane_bytes} bytes, wide threshold");
        }
    }

    #[test]
    fn wide_admission_reserves_for_a_possible_late_worker() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Pekeris");
        let mut input = load_case(root.with_extension("env"), root.with_extension("flp"))
            .unwrap()
            .into_definition();
        input.mesh_points = 2048;
        let case = Case::from_definition(input).unwrap();
        let mesh = fixture_mesh(&case, 1).unwrap();
        let n = mesh.b1.len();
        let roots = [0.0; 17];
        assert!(roots.len() * n > crate::parallelism::INLINE_WORK);
        let two_wide = (n + 1) * size_of::<f64>() + 2 * n * 129;
        let (release, wait) = std::sync::mpsc::channel();
        let wait = std::sync::Mutex::new(wait);
        crate::parallelism::with_threads(std::num::NonZeroUsize::new(2).unwrap(), || {
            crate::parallelism::map_window(2, |index| {
                if index == 1 {
                    wait.lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(30))
                        .unwrap();
                    return;
                }
                assert_eq!(crate::parallelism::threads(), 1);
                assert_eq!(crate::parallelism::thread_limit(), 2);
                let below = first_shape_scratch(&mesh, &roots, two_wide - 1);
                let exact = first_shape_scratch(&mesh, &roots, two_wide);
                release.send(()).unwrap();
                assert_eq!(below, (4, n));
                assert_eq!(exact, (8, n));
            });
        });
    }

    #[test]
    fn workers_beyond_the_lane_allowance_hold_one_mode_and_keep_the_same_bits() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Pekeris");
        let mut input = load_case(root.with_extension("env"), root.with_extension("flp"))
            .unwrap()
            .into_definition();
        input.mesh_points = 4002;
        let case = Case::from_definition(input).unwrap();
        let mesh = fixture_mesh(&case, 1).unwrap();
        // Enough work for several workers, ending in a short tail.
        let roots = mesh.roots(&Refinement::default(), &mut 0).unwrap();
        let roots: Vec<_> = roots
            .into_iter()
            .cycle()
            .take(8 * SHAPE_LANES + 1)
            .collect();
        let expected = mesh.modes_within(&roots, 0).unwrap();
        let shared = mesh.shape_off_diagonal().values.len() * size_of::<f64>();
        let worker = (shared / size_of::<f64>() - 1)
            * (SHAPE_LANES * super::SHAPE_ROW_BYTES + size_of::<u8>());
        assert_eq!(shared / size_of::<f64>() - 1, 4003);
        COUNTED_ROWS.store(shared / size_of::<f64>() - 1, Ordering::Relaxed);
        // Every worker of the nine-batch map starts; only the first ones take lanes.
        for threads in [2, 3, 8] {
            for lane_workers in [1, 2, 9] {
                COUNTED_LANE_SCRATCHES.store(0, Ordering::Relaxed);
                let actual = crate::parallelism::with_threads(
                    std::num::NonZeroUsize::new(threads).unwrap(),
                    || mesh.modes_within(&roots, shared + lane_workers * worker),
                )
                .unwrap();
                assert_eq!(
                    COUNTED_LANE_SCRATCHES.load(Ordering::Relaxed),
                    lane_workers.min(threads),
                    "{lane_workers} lane workers, {threads} threads"
                );
                assert_eq!(
                    actual.iter().map(mode_bits).collect::<Vec<_>>(),
                    expected.iter().map(mode_bits).collect::<Vec<_>>(),
                    "{lane_workers} lane workers, {threads} threads"
                );
            }
        }
        COUNTED_ROWS.store(0, Ordering::Relaxed);
    }

    #[test]
    fn batched_modes_match_scalar_bits_including_tiny_and_remainder_groups() {
        let mut batched = 0;
        for name in [
            "Pekeris",
            "SductTrapped",
            "FluidBoundaryRR",
            "FluidBoundaryAA",
            "LayeredBoundaryVV",
            "LayeredFluidN",
            "LayeredFluidFractional",
            "RoughInterface",
            "ElasticHalfBottomN",
        ] {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let case = load_case(root.with_extension("env"), root.with_extension("flp")).unwrap();
            let mesh = fixture_mesh(&case, 1).unwrap();
            let roots = mesh.roots(&Refinement::default(), &mut 0).unwrap();
            let samples = mesh.sample_brackets();
            let expected = roots
                .iter()
                .take(2 * SHAPE_LANES + 1)
                .map(|&x| mesh.mode(x, &samples).unwrap())
                .collect::<Vec<_>>();
            // Without a lane allowance, shapes take the scalar path.
            for (threads, lane_bytes) in [1, 2, 5]
                .into_iter()
                .flat_map(|threads| [(threads, 0), (threads, super::SHAPE_LANE_BYTES)])
            {
                crate::parallelism::with_threads(
                    std::num::NonZeroUsize::new(threads).unwrap(),
                    || {
                        for count in 0..=expected.len() {
                            let actual = mesh.modes_within(&roots[..count], lane_bytes).unwrap();
                            assert_eq!(
                                actual.iter().map(mode_bits).collect::<Vec<_>>(),
                                expected[..count].iter().map(mode_bits).collect::<Vec<_>>(),
                                "{name}, {count} modes, {threads} threads, {lane_bytes} lane bytes"
                            );
                        }
                        assert_eq!(crate::parallelism::threads(), threads);
                    },
                );
            }
            batched +=
                usize::from(expected.len() >= SHAPE_LANES && !elastic::has_half_space(&case));
            // A failure at any position, including a later batch, keeps root order.
            for failed in 0..2 * SHAPE_LANES {
                let mut invalid = vec![roots[0]; 2 * SHAPE_LANES];
                invalid[failed] = f64::NAN;
                let expected = invalid
                    .iter()
                    .map(|&x| mesh.mode(x, &samples))
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap_err();
                for threads in [1, 2, 5] {
                    let actual = crate::parallelism::with_threads(
                        std::num::NonZeroUsize::new(threads).unwrap(),
                        || mesh.modes(&invalid).unwrap_err(),
                    );
                    assert_eq!(
                        actual.diagnostics(),
                        expected.diagnostics(),
                        "{name}, failed lane {failed}, {threads} threads"
                    );
                }
            }
        }
        assert!(batched >= 3, "only {batched} batched fixture meshes");
    }

    #[test]
    fn shape_scratch_reuses_storage_across_batches_and_mesh_sizes() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/SductTrapped");
        let case = load_case(root.with_extension("env"), root.with_extension("flp")).unwrap();
        let mut scratch = ShapeScratch::<SHAPE_LANES>::new(0);
        let mut scalar = ShapeScratch::<1>::new(0);
        for multiplier in [1, 2, 1] {
            let mesh = fixture_mesh(&case, multiplier).unwrap();
            let roots = mesh.roots(&Refinement::default(), &mut 0).unwrap();
            let samples = mesh.sample_brackets();
            let off_diagonal = mesh.shape_off_diagonal();
            let n = off_diagonal.values.len() - 1;
            scratch.resize(n);
            scalar.resize(n);
            let pointers = (scratch.ab.as_ptr(), scratch.swapped.as_ptr());
            for roots in roots.as_chunks::<SHAPE_LANES>().0.iter().take(3) {
                let actual = mesh
                    .mode_batch(roots, &samples, &off_diagonal, &mut scratch)
                    .unwrap();
                let fresh = mesh
                    .mode_batch(
                        roots,
                        &samples,
                        &off_diagonal,
                        &mut ShapeScratch::<SHAPE_LANES>::new(n),
                    )
                    .unwrap();
                assert_eq!(
                    actual.iter().map(mode_bits).collect::<Vec<_>>(),
                    fresh.iter().map(mode_bits).collect::<Vec<_>>()
                );
                for (&x, mode) in roots.iter().zip(&actual) {
                    let expected = mesh.mode(x, &samples).unwrap();
                    let reused = mesh
                        .mode_with_scratch(x, &samples, &off_diagonal, &mut scalar)
                        .unwrap();
                    assert_eq!(mode_bits(mode), mode_bits(&expected));
                    assert_eq!(mode_bits(&reused), mode_bits(&expected));
                }
                assert_eq!(pointers, (scratch.ab.as_ptr(), scratch.swapped.as_ptr()));
            }
        }
    }

    #[test]
    fn mixed_layer_integrals_and_finished_modes_match_parent_bits() {
        let root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/LayeredFluidFractional");
        let mut input = load_case(root.with_extension("env"), root.with_extension("flp"))
            .unwrap()
            .into_definition();
        input.water_attenuation_db_per_wavelength.clear();
        input.interface_roughness_m = vec![0.0, 0.5, 0.0];
        let case = Case::from_definition(input).unwrap();
        let mesh = fixture_mesh(&case, 1).unwrap();
        assert_eq!(mesh.layer_has_loss, [false, true]);
        assert_eq!(mesh.layers[0].density.to_bits(), 1.0_f64.to_bits());
        assert_ne!(mesh.layers[1].density.to_bits(), 1.0_f64.to_bits());
        let samples = mesh.sample_brackets();
        let roots = mesh.roots(&Refinement::default(), &mut 0).unwrap();
        let x: [_; WIDE_SHAPE_LANES] = std::array::from_fn(|k| roots[k % roots.len()]);
        let off = mesh.shape_off_diagonal();
        let mut scratch = ShapeScratch::new(off.values.len() - 1);
        for result in mesh.inverse_iteration_mesh_lanes(x, x.len(), &off, &mut scratch) {
            result.unwrap();
        }
        // Invalid interior masses in the unit-density lossless layer must not affect neighbors.
        let valid = x.len() - 2;
        scratch.ab[1][0][valid] = f64::MAX;
        scratch.ab[1][0][valid + 1] = f64::NAN;
        let (norms, losses, slows) = mesh.integrate_modes_lanes(&scratch.ab);
        for (k, x) in x.into_iter().enumerate() {
            let mut phi = scratch.gather(k);
            if k < valid {
                let (norm, loss, slow) = mesh.scalar_integrals(&phi);
                assert_eq!(
                    [norms[k], losses[k], slows[k]].map(f64::to_bits),
                    [norm, loss, slow].map(f64::to_bits),
                    "integrals for lane {k}"
                );
            }
            let expected = mesh.finish_mode_scalar(x, &mut phi, &samples);
            let actual =
                mesh.finish_mode_lane(x, &scratch.ab, k, norms[k], losses[k], slows[k], &samples);
            if k < valid {
                assert_eq!(
                    mode_bits(&actual.unwrap()),
                    mode_bits(&expected.unwrap()),
                    "mode for lane {k}"
                );
            } else {
                assert_eq!(actual.unwrap_err(), expected.unwrap_err());
            }
        }
    }

    #[test]
    fn padded_wide_batch_retries_only_the_last_active_lane() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/FluidBoundaryVV");
        let mut input = load_case(root.with_extension("env"), root.with_extension("flp"))
            .unwrap()
            .into_definition();
        input.mesh_points = 100;
        input.water_attenuation_db_per_wavelength.clear();
        for point in &mut input.sound_speed_profile {
            point.sound_speed_mps = 1500.0;
        }
        let case = Case::from_definition(input).unwrap();
        let mesh = fixture_mesh(&case, 1).unwrap();
        // Uniform h=1 vacuum guide: first discrete sine mode. Detuning it by 2e-10
        // gives a first back-solve norm near 0.42, then a second above 3.
        let root = mesh.b1[1] + 2.0 * (super::PI / 100.0).cos();
        let roots = [root, root + 2e-10];
        let off = mesh.shape_off_diagonal();
        let mut scratch = ShapeScratch::<WIDE_SHAPE_LANES>::new(off.values.len() - 1);
        mesh.mode_batch(&roots, &mesh.sample_brackets(), &off, &mut scratch)
            .unwrap();
        assert_eq!(scratch.retries, [0, 1, 0, 0, 0, 0, 0, 0]);
        for (lane, x) in roots.into_iter().enumerate() {
            let (d, e) = mesh.mode_matrix(x);
            assert_inverse_result(Ok(scratch.gather(lane)), inverse_iteration(&d, &e));
        }
    }

    #[test]
    fn wide_lanes_and_padded_tails_match_scalar_bits() {
        for name in [
            "SductTrapped",
            "LayeredFluidFractional",
            "LayeredBoundaryAA",
        ] {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let case = load_case(root.with_extension("env"), root.with_extension("flp")).unwrap();
            let mesh = fixture_mesh(&case, 1).unwrap();
            let roots = mesh.roots(&Refinement::default(), &mut 0).unwrap();
            let roots: Vec<_> = roots
                .into_iter()
                .cycle()
                .take(2 * WIDE_SHAPE_LANES + 1)
                .collect();
            let samples = mesh.sample_brackets();
            let expected: Vec<_> = roots
                .iter()
                .map(|&x| mode_bits(&mesh.mode(x, &samples).unwrap()))
                .collect();
            let off_diagonal = mesh.shape_off_diagonal();
            let n = off_diagonal.values.len() - 1;
            let mut wide = ShapeScratch::<WIDE_SHAPE_LANES>::new(n);
            for active in 1..=WIDE_SHAPE_LANES {
                poison_scratch(&mut wide);
                let actual = mesh
                    .mode_batch(&roots[..active], &samples, &off_diagonal, &mut wide)
                    .unwrap();
                assert_eq!(
                    actual.iter().map(mode_bits).collect::<Vec<_>>(),
                    expected[..active],
                    "{name}, padded active={active}"
                );
            }
            for threads in [1, 2, 4] {
                crate::parallelism::with_threads(
                    std::num::NonZeroUsize::new(threads).unwrap(),
                    || {
                        for count in 1..=roots.len() {
                            let actual = mesh.modes(&roots[..count]).unwrap();
                            assert_eq!(
                                actual.iter().map(mode_bits).collect::<Vec<_>>(),
                                expected[..count],
                                "{name}, count={count}, threads={threads}"
                            );
                        }
                    },
                );
            }
        }
    }

    #[test]
    fn batched_modes_report_first_root_error_before_later_lane_failure() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Pekeris");
        let mut input = load_case(root.with_extension("env"), root.with_extension("flp"))
            .unwrap()
            .into_definition();
        // Multiple batches exceed the inline cutoff even with very few roots.
        input.mesh_points = 8192;
        let case = Case::from_definition(input).unwrap();
        let mut mesh = fixture_mesh(&case, 1).unwrap();
        let x = mesh.roots(&Refinement::default(), &mut 0).unwrap()[0];
        // Only post-processing reads omega on this fluid mesh: force its distinct
        // normalization error while leaving a successful inverse iteration intact.
        mesh.omega = f64::NAN;
        let samples = mesh.sample_brackets();
        let normalization = mesh.mode(x, &samples).unwrap_err();
        let iteration = mesh.mode(f64::NAN, &samples).unwrap_err();
        assert_ne!(normalization, iteration);
        for threads in [1, 2, 5] {
            crate::parallelism::with_threads(std::num::NonZeroUsize::new(threads).unwrap(), || {
                assert_eq!(mesh.modes(&[x, f64::NAN, x, x]).unwrap_err(), normalization);
                assert_eq!(mesh.modes(&[f64::NAN, x, x, x]).unwrap_err(), iteration);
                let mut roots = [x; 2 * SHAPE_LANES + 1];
                roots[SHAPE_LANES] = f64::NAN;
                assert_eq!(mesh.modes(&roots).unwrap_err(), normalization);
                roots[0] = f64::NAN;
                assert_eq!(mesh.modes(&roots).unwrap_err(), iteration);
            });
        }
    }

    #[test]
    fn batched_consumption_observes_cancellation_before_a_later_numerical_error() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Pekeris");
        let case = load_case(root.with_extension("env"), root.with_extension("flp")).unwrap();
        let mesh = fixture_mesh(&case, 1).unwrap();
        let x = mesh.roots(&Refinement::default(), &mut 0).unwrap()[0];
        let (d, e) = mesh.mode_matrix(x);
        let phi = inverse_iteration(&d, &e).unwrap();
        let samples = mesh.sample_brackets();
        let later_error = mesh.mode(f64::NAN, &samples).unwrap_err();
        let token = Arc::new(AtomicBool::new(false));
        let mut consumed = 0;
        let mut scratch = ShapeScratch::<SHAPE_LANES>::new(phi.len());
        for (row, value) in scratch.ab.iter_mut().zip(phi) {
            row[0][0] = value;
        }
        let shapes = [Ok(()), Err(later_error)].into_iter().inspect(|_| {
            consumed += 1;
            if consumed == 2 {
                token.store(true, Ordering::Relaxed);
            }
        });
        let mut modes = Vec::new();
        let error = crate::cancellation::with_token(token.clone(), || {
            mesh.append_modes(&[x, x], shapes, &samples, &scratch, &mut modes)
        })
        .unwrap_err();
        assert_eq!(error.diagnostics()[0].code, "KR0304");
        assert_eq!(consumed, 2);
        assert_eq!(modes.len(), 1);
        assert!(!crate::cancellation::cancelled());
        assert_eq!(
            mode_bits(&modes[0]),
            mode_bits(&mesh.mode(x, &samples).unwrap())
        );
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn shared_sample_brackets_preserve_original_f32_grid_arithmetic() {
        for name in ["LayeredFluidFractional", "FiniteElasticTopN"] {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let case = load_case(root.with_extension("env"), root.with_extension("flp")).unwrap();
            let mesh = fixture_mesh(&case, 1).unwrap();
            let grid = layers::grid(&mesh.layers, case.fluid_top_depth_m());
            let last = mesh.layers.last().unwrap();
            let n = last.node_start + last.intervals + 1;
            assert_eq!(grid.len(), n);
            for (&depth, (actual_upper, actual_weight)) in
                case.mode_sample_depths_m.iter().zip(mesh.sample_brackets())
            {
                let depth = depth as f32;
                let upper = grid
                    .partition_point(|&sample| sample < depth)
                    .clamp(1, n - 1);
                let weight = (depth - grid[upper - 1]) / (grid[upper] - grid[upper - 1]);
                assert_eq!(actual_upper, upper);
                assert_eq!(actual_weight.to_bits(), weight.to_bits());
            }
        }
    }

    // Every window of K consecutive points, wrapping, so each point meets every lane.
    fn assert_lanes<const K: usize>(mesh: &Mesh, x: &[f64], single: &[usize], name: &str) {
        for start in 0..x.len() {
            let lanes: [f64; K] = std::array::from_fn(|k| x[(start + k) % x.len()]);
            let expected: [usize; K] = std::array::from_fn(|k| single[(start + k) % x.len()]);
            assert_eq!(mesh.count_lanes(lanes), expected, "{name} at {lanes:?}");
        }
    }

    #[test]
    fn lockstep_counts_match_single_counts() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let mut paths: Vec<_> = std::fs::read_dir(fixtures)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "env"))
            .collect();
        paths.sort();
        let mut meshes = 0;
        for env in paths {
            // Some fixtures are KRAKENC-only or need a later mesh.
            let Ok(case) = load_case(&env, env.with_extension("flp")) else {
                continue;
            };
            let Ok(mesh) = fixture_mesh(&case, 1) else {
                continue;
            };
            // Evanescent to beyond the slowest speed, the half-space branch
            // points, and each layer's edge diagonals at zero.
            let top = (mesh.omega / mesh.min_speed).powi(2);
            let mut x: Vec<f64> = (0..=60).map(|i| top * f64::from(i) / 48.0).collect();
            x.extend([mesh.bottom_k2, mesh.surface_k2]);
            for layer in &mesh.layers {
                for i in [0, layer.intervals] {
                    x.push(mesh.b1[layer.coefficient_start + i] / (layer.h * layer.h));
                }
            }
            for i in 0..x.len() {
                x.extend([x[i].next_down(), x[i].next_up()]);
            }
            let single: Vec<usize> = x.iter().map(|&x| mesh.count(x)).collect();
            let name = env.display().to_string();
            assert_lanes::<2>(&mesh, &x, &single, &name);
            assert_lanes::<4>(&mesh, &x, &single, &name);
            assert_lanes::<8>(&mesh, &x, &single, &name);
            meshes += 1;
        }
        assert!(meshes > 100, "only {meshes} fixture meshes built");
    }

    #[test]
    fn count_lanes_matches_scalar_across_refinements_and_boundaries() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for name in [
            "Pekeris",
            "FluidBoundaryAA",
            "FluidBoundaryAR",
            "FluidBoundaryAV",
            "FluidBoundaryRA",
            "FluidBoundaryRR",
            "FluidBoundaryRV",
            "FluidBoundaryVA",
            "FluidBoundaryVR",
            "FluidBoundaryVV",
            "LayeredBoundaryAA",
            "LayeredBoundaryAR",
            "LayeredBoundaryAV",
            "LayeredBoundaryRA",
            "LayeredBoundaryRR",
            "LayeredBoundaryRV",
            "LayeredBoundaryVR",
            "LayeredBoundaryVV",
            "LayeredFluidThree",
        ] {
            let root = fixtures.join(name);
            let case = load_case(root.with_extension("env"), root.with_extension("flp"))
                .unwrap_or_else(|report| panic!("{name}: {report:?}"));
            for multiplier in crate::solver::refinement::MULTIPLIERS {
                let mesh = fixture_mesh(&case, multiplier)
                    .unwrap_or_else(|report| panic!("{name} mesh {multiplier}: {report:?}"));
                let top = (mesh.omega / mesh.min_speed).powi(2);
                let mut x: Vec<_> = (0..=24).map(|i| top * f64::from(i) / 20.0).collect();
                x.extend([mesh.bottom_k2, mesh.surface_k2]);
                for layer in &mesh.layers {
                    for i in [0, 1, layer.intervals / 2, layer.intervals] {
                        x.push(mesh.b1[layer.coefficient_start + i] / (layer.h * layer.h));
                    }
                }
                for i in 0..x.len() {
                    x.extend([x[i].next_down(), x[i].next_up()]);
                }
                // K=1 retains the baseline recurrence, including boundary and clamp order.
                let scalar: Vec<_> = x.iter().map(|&x| mesh.count(x)).collect();
                let label = format!("{name} mesh {multiplier}");
                assert_lanes::<2>(&mesh, &x, &scalar, &label);
                assert_lanes::<4>(&mesh, &x, &scalar, &label);
                assert_lanes::<8>(&mesh, &x, &scalar, &label);
            }
        }
    }

    #[test]
    fn count_lanes_clamps_before_counting_positive_pivots() {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        for name in ["FluidBoundaryVV", "LayeredBoundaryVV"] {
            let root = fixtures.join(name);
            let case = load_case(root.with_extension("env"), root.with_extension("flp")).unwrap();
            let mut mesh = fixture_mesh(&case, 1).unwrap();
            mesh.b1.fill(-2.0);
            // Force a small positive first pivot; counting its sign before clamping adds one.
            let layer = &mesh.layers[0];
            mesh.b1[1] = if mesh.layers.len() == 1 {
                5e-31
            } else {
                5e-31 * (layer.h * layer.density)
            };
            assert_eq!(mesh.count(0.0), 1, "{name}");
            assert_eq!(mesh.count_lanes([0.0; 2]), [1; 2], "{name}");
            assert_eq!(mesh.count_lanes([0.0; 4]), [1; 4], "{name}");
            assert_eq!(mesh.count_lanes([0.0; 8]), [1; 8], "{name}");
        }
    }

    #[test]
    fn scaled_brent_and_elastic_isolation_remain_bounded() {
        let evaluate = |x: f64| {
            let power = if x < 1.4 { -80 } else { 80 };
            Ok(((x * x - 2.0) * 10_f64.powi(-power), power))
        };
        let root = brent(1.0, 2.0, 1e-13, evaluate).unwrap().unwrap();
        assert!((root - 2.0_f64.sqrt()).abs() < 1e-12);
        assert_eq!(brent(2.0, 3.0, 1e-13, evaluate).unwrap(), None);
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ElasticHalfTopN");
        let case = load_case(root.with_extension("env"), root.with_extension("flp")).unwrap();
        let mesh = fixture_mesh(&case, 1).unwrap();
        let mut work = MAX_WORK;
        let report = mesh.roots(&Refinement::default(), &mut work).unwrap_err();
        assert_eq!(report.diagnostics()[0].code, "KR0302");
        assert!(
            report.diagnostics()[0].message.contains("work limit"),
            "{report}"
        );
    }

    #[test]
    fn interpolation_and_mesh_work_limit() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/Pekeris");
        let mut input = load_case(root.with_extension("env"), root.with_extension("flp"))
            .unwrap()
            .into_definition();
        input.sound_speed_profile[1].sound_speed_mps = 1600.0;
        let n2 = Case::from_definition(input.clone()).unwrap();
        let expected = (0.5 / 1500.0_f64.powi(2) + 0.5 / 1600.0_f64.powi(2))
            .sqrt()
            .recip();
        assert!((Profile::new(&n2).unwrap().speed(50.0) - expected).abs() < 1e-12);
        input.interpolation = Interpolation::CLinear;
        let linear = Case::from_definition(input.clone()).unwrap();
        assert!((Profile::new(&linear).unwrap().speed(50.0) - 1550.0).abs() < 1e-12);
        input.frequency_hz = 1000.0;
        input.mesh_points = 1_000_000;
        let report = solve(&Case::from_definition(input).unwrap(), MAX_MODE_LIMIT).unwrap_err();
        assert!(report.diagnostics()[0].message.contains("work limit"));
    }

    #[test]
    #[allow(clippy::cast_possible_truncation, clippy::float_cmp)]
    fn analytic_auto_mesh_matches_pinned_fortran_rounding() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/MunkAnalytic");
        let mut input = load_case(root.with_extension("env"), root.with_extension("flp"))
            .unwrap()
            .into_definition();
        input.mesh_points = 0;
        input.max_range_m = 200_000.0;
        let modes = solve(&Case::from_definition(input).unwrap(), MAX_MODE_LIMIT).unwrap();
        assert_eq!(modes.modes.len(), 102);
        // Unmodified upstream MunkAnalytic.env: ninth .mod wavenumber, after extrapolation.
        assert_eq!(
            modes.modes[8].horizontal_wavenumber_rad_per_m.re as f32,
            f32::from_bits(0x3e55_599f)
        );
    }

    #[test]
    fn finite_difference_modes_match_independent_pekeris_oracle() {
        for name in ["Pekeris", "PekerisFiltered", "PekerisDense"] {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name);
            let case = load_case(root.with_extension("env"), root.with_extension("flp")).unwrap();
            let expected = pekeris::solve(&case);
            let actual = solve(&case, MAX_MODE_LIMIT).unwrap();
            assert_eq!(actual.modes.len(), expected.modes.len());
            for (actual, expected) in actual.modes.iter().zip(&expected.modes) {
                assert!(
                    (actual.horizontal_wavenumber_rad_per_m
                        - expected.horizontal_wavenumber_rad_per_m)
                        .norm()
                        < 5e-10
                );
                let sign = if actual
                    .eigenfunction
                    .iter()
                    .zip(&expected.eigenfunction)
                    .map(|(a, b)| a.re * b.re)
                    .sum::<f64>()
                    < 0.0
                {
                    -1.0
                } else {
                    1.0
                };
                for (a, b) in actual.eigenfunction.iter().zip(&expected.eigenfunction) {
                    assert!((*a - sign * *b).norm() < 1e-6);
                }
            }
        }
    }
}
