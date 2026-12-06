use super::fast_plan::PHASE_REANCHOR_INTERVAL;
use super::{
    Case, FAST_MAX_NORMAL, FAST_MIN_NORMAL, FAST_MIN_WINDOW_DEPTHS, InfluenceSink, PI, RayState,
    ReceiverGrid, UniformDepthGrid, force_exact_p1,
};

/// Coarse local receiver-range density bucket covered by a single ray segment
/// `[min_range, max_range)`, determining how many receiver ranges share one
/// `compute_step_phasor` (`sin_cos` + `sqrt` + `fdiv`) segment initialization.
#[derive(Clone, Copy)]
pub(super) enum SegmentRangeTier {
    /// 1 or 2 receiver ranges fall inside this segment.
    Sparse,
    /// 3 to 7 receiver ranges fall inside this segment.
    Medium,
    /// At least 8 receiver ranges fall inside this segment.
    Dense,
}

/// Classifies in O(1) how many strictly increasing receiver ranges lie inside
/// the segment starting from `receiver_index` (`forward = true` for advancing
/// ranges `>= min_range`, `false` for backward ranges `< max_range`).
#[inline]
pub(super) fn segment_range_tier(
    ranges: &[f64],
    receiver_index: usize,
    min_range: f64,
    max_range: f64,
    forward: bool,
) -> SegmentRangeTier {
    if forward {
        if receiver_index
            .checked_add(7)
            .and_then(|i| ranges.get(i))
            .is_some_and(|&r| r < max_range)
        {
            SegmentRangeTier::Dense
        } else if receiver_index
            .checked_add(2)
            .and_then(|i| ranges.get(i))
            .is_some_and(|&r| r < max_range)
        {
            SegmentRangeTier::Medium
        } else {
            SegmentRangeTier::Sparse
        }
    } else if receiver_index >= 7 && ranges[receiver_index - 7] >= min_range {
        SegmentRangeTier::Dense
    } else if receiver_index >= 2 && ranges[receiver_index - 2] >= min_range {
        SegmentRangeTier::Medium
    } else {
        SegmentRangeTier::Sparse
    }
}

/// Minimum per-range vertical beam hit width (in uniform depth steps `dz`)
/// needed for a segment with active depth window `window_len >= 12` and local
/// receiver-range density `tier` to amortize per-segment `compute_step_phasor`
/// and per-range plan setup. Dense segments (`>= 8` ranges) amortize
/// `compute_step_phasor` so eliminating `2 * window_len` `fdiv`s already breaks
/// even by 24 depths; medium (`3..=7` ranges) breaks even by 32 depths; sparse
/// (`1..=2` ranges) requires either `>= 48` depths or multi-hit beam width up
/// to `4 * dz`.
#[inline]
pub(super) fn fast_min_hit_width_steps(window_len: usize, tier: SegmentRangeTier) -> f64 {
    const INV_THREE: f64 = 1.0 / 3.0;
    #[allow(clippy::cast_precision_loss)]
    match tier {
        SegmentRangeTier::Dense => {
            (24_usize.saturating_sub(window_len) as f64 * INV_THREE).min(4.0)
        }
        SegmentRangeTier::Medium => (32_usize.saturating_sub(window_len) as f64 * 0.4).min(4.0),
        SegmentRangeTier::Sparse => (48_usize.saturating_sub(window_len) as f64 * 0.25).min(4.0),
    }
}

/// Exact zero-`sqrt`, zero-`fdiv` algebraic check for
/// `2 * cutoff / |tangent_x| >= min_hit_steps * dz`, given
/// `width_steps = 2 * cutoff / dz`.
#[inline]
fn segment_meets_hit_width(
    width_steps: f64,
    min_hit_steps: f64,
    range_sq: f64,
    depth_sq: f64,
) -> bool {
    if min_hit_steps <= 0.0 || width_steps >= min_hit_steps {
        return true;
    }
    let w_sq = width_steps * width_steps;
    let m_sq = min_hit_steps * min_hit_steps;
    w_sq * depth_sq >= (m_sq - w_sq) * range_sq
}

/// Advances `idx` forward to the smallest index `>= *idx` with `ranges[i] >= target`
/// (or `ranges.len()`), using a short linear scan for nearby ranges (`< 8` steps)
/// and L1-friendly galloping binary search for dense segments or large jumps.
#[inline]
fn advance_range_index(ranges: &[f64], idx: &mut usize, target: f64) {
    let len = ranges.len();
    let start = *idx;
    if start >= len || ranges[start] >= target {
        return;
    }
    if start + 7 < len && ranges[start + 7] < target {
        let mut lo = start + 8;
        let mut step = 8_usize;
        let mut hi = lo.saturating_add(step).min(len);
        while hi < len && ranges[hi] < target {
            lo = hi + 1;
            step = step.saturating_mul(2);
            hi = lo.saturating_add(step).min(len);
        }
        *idx = lo + ranges[lo..hi].partition_point(|&r| r < target);
        return;
    }
    let linear_end = (start + 7).min(len);
    let mut i = start + 1;
    while i < linear_end && ranges[i] < target {
        i += 1;
    }
    *idx = i;
}

/// Advances or rewinds `rx_idx` so `*rx_idx == ranges.partition_point(|&r| r < target)`,
/// taking O(1) linear steps for nearby segments and falling back to galloping or
/// binary search on large range jumps.
#[inline]
fn seek_range_index(ranges: &[f64], rx_idx: &mut usize, target: f64) {
    if *rx_idx < ranges.len() && ranges[*rx_idx] < target {
        advance_range_index(ranges, rx_idx, target);
    } else if *rx_idx > 0 && ranges[*rx_idx - 1] >= target {
        if *rx_idx >= 8 && ranges[*rx_idx - 8] >= target {
            *rx_idx = ranges[..*rx_idx].partition_point(|&r| r < target);
        } else {
            while *rx_idx > 0 && ranges[*rx_idx - 1] >= target {
                *rx_idx -= 1;
            }
        }
    }
}

/// Locates the first receiver range index in `[seg_min_r, seg_max_r)` for segment
/// `seg_idx`, advancing `rx_idx` on empty forward segments and matching
/// `geo_*_cartesian_with`'s segment-0 source-colocated exclusion.
#[inline]
#[allow(clippy::too_many_arguments)]
fn segment_first_range(
    ranges: &[f64],
    rx_idx: &mut usize,
    seg_idx: usize,
    source_r: f64,
    forward_launch: bool,
    seg_min_r: f64,
    seg_max_r: f64,
    forward_seg: bool,
) -> Option<usize> {
    seek_range_index(ranges, rx_idx, seg_min_r);
    let mut first_rx = *rx_idx;
    if seg_idx == 0 && forward_launch {
        while first_rx < ranges.len() && ranges[first_rx] <= source_r {
            first_rx += 1;
        }
        if first_rx == ranges.len() {
            first_rx = *rx_idx;
        }
    }
    if first_rx >= ranges.len() || ranges[first_rx] >= seg_max_r {
        if forward_seg {
            *rx_idx = first_rx;
        }
        return None;
    }
    Some(first_rx)
}

/// Cold fallback for [`ray_can_use_fast_window`] when the continuous inner-interval
/// `q(r, z)` sign check fails on a non-steep segment: snaps `[q_z0, q_z1]` to the
/// actual discrete receiver depths inside that conservative inner interval while
/// keeping the actual segment receiver-range projection bounds `[sr_min, sr_max]`.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn discrete_q_can_stay_same_sign(
    depths: &[f64],
    q_z0: f64,
    q_z1: f64,
    prev_z: f64,
    dz_seg: f64,
    dq: f64,
    q_base: f64,
    sr_min: f64,
    sr_max: f64,
) -> bool {
    let lo_idx = depths.partition_point(|&z| z < q_z0);
    let hi_end = depths.partition_point(|&z| z <= q_z1);
    if lo_idx >= hi_end {
        return true;
    }
    let p0 = (depths[lo_idx] - prev_z) * dz_seg * dq;
    let p1 = (depths[hi_end - 1] - prev_z) * dz_seg * dq;
    (q_base + p0.min(p1) + sr_max > 0.0) || (q_base + p0.max(p1) + sr_min < 0.0)
}

/// Ray-entry feasibility scan (with a zero-`sqrt`, zero-`fdiv` per-segment
/// loop; divisions happen once at ray entry) confirming that the ray has
/// enough amortizable lossless work inside the receiver grid to justify
/// entering `FAST_FIELD = true`. Multi-hit segments (`>= 4 * dz` vertical hit
/// width) qualify immediately; narrower segments that rely on long-window
/// `fdiv` elimination are scored across the whole ray by net gain vs fallback
/// overhead over `[seg_min_r, seg_max_r)` (with segment-0 source exclusion,
/// excluding empty range gaps and depth-missed non-steep segments). Each
/// qualifying narrow segment contributes `seg_ranges * est_window_len - 32`
/// (accounting for its `compute_step_phasor` setup), while each non-qualifying
/// active segment contributes per-segment setup + per-range exact-fallback call
/// cost (`64 + 4 * seg_ranges`, independent of `est_window_len` since the exact
/// inner depth loop is unchanged). This separates sparse non-qualifying grids
/// from dense zero-plan bands (e.g. near-source `q` sign-flip segments) and
/// short grazing windows without dropping profitable far-field survey bands.
#[allow(clippy::too_many_lines)]
fn ray_can_use_fast_window(
    is_hat: bool,
    case: &Case,
    states: &[RayState],
    angular_spacing_radians: f64,
    grid: UniformDepthGrid,
) -> bool {
    let ranges = &case.environment.positions.receiver_ranges_m;
    let (Some(&min_rx_range), Some(&max_rx_range)) = (ranges.first(), ranges.last()) else {
        return false;
    };
    let depths = &case.environment.positions.receiver_depths_m;
    let (Some(&min_rx_depth), Some(&max_rx_depth)) = (depths.first(), depths.last()) else {
        return false;
    };
    let frequency_hz = case.environment.frequency_hz;
    let angular_frequency = 2.0 * PI * frequency_hz;
    let q0 = states[0].speed_mps / angular_spacing_radians;
    if !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&angular_frequency)
        || !(FAST_MIN_NORMAL..=FAST_MAX_NORMAL).contains(&q0.abs())
    {
        return false;
    }
    let inv_abs_q0 = 1.0 / q0.abs();
    let pi_over_freq = PI / frequency_hz;
    let near_field_coeff = f64::from(0.2_f32) * frequency_hz;
    let depth_count = depths.len();
    let inv_dz = 1.0 / grid.dz;
    if !inv_dz.is_finite() {
        return false;
    }
    #[allow(clippy::cast_precision_loss)]
    let min_span = ((FAST_MIN_WINDOW_DEPTHS - 1) as f64) * 0.99 * grid.dz;
    let omega_dz = angular_frequency * grid.dz;
    // Combine `|dtheta| <= 1.01e3` and `grid_phase_err = 64 * omega * max_step_err * |dz_seg * dt_re| / len_sq <= 1.01e-11`
    // into one zero-`fdiv`, zero-`sqrt` coefficient before the loop.
    #[allow(clippy::cast_precision_loss)]
    let grid_err_scaled =
        1.0e14 * (PHASE_REANCHOR_INTERVAL as f64) * angular_frequency * grid.max_step_err;
    let phase_step_coeff = omega_dz.max(grid_err_scaled);
    let source_r = states[0].position_m[0];
    let forward_launch = states[0].tangent[0] >= 0.0;
    // When `depth_count <= FAST_MIN_WINDOW_DEPTHS` (`12`), `fast_min_hit_width_steps`
    // is `4.0` for every tier, so only wide multi-hit (`>= 4 * dz`) segments can qualify.
    let track_narrow = depth_count > FAST_MIN_WINDOW_DEPTHS;
    let mut rx_idx = 0_usize;
    let mut narrow_qual_gain = 0_usize;
    let mut non_qual_cost = 0_usize;

    for (seg_idx, pair) in states.windows(2).enumerate() {
        let prev = &pair[0];
        let curr = &pair[1];
        // Only segments overlapping `[min_rx_range, max_rx_range]` can contribute
        // receiver ranges (`receiver_range >= min_range && receiver_range < max_range`).
        // Continue (never break) because refracted/reflected rays can turn back.
        let dx = curr.position_m[0] - prev.position_m[0];
        let (seg_min_r, seg_max_r) = if dx >= 0.0 {
            (prev.position_m[0], curr.position_m[0])
        } else {
            (curr.position_m[0], prev.position_m[0])
        };
        if !(seg_min_r < seg_max_r && seg_max_r > min_rx_range && seg_min_r <= max_rx_range) {
            continue;
        }
        let (seg_ranges, seg_r_first, seg_r_last) = if track_narrow {
            let Some(first_rx) = segment_first_range(
                ranges,
                &mut rx_idx,
                seg_idx,
                source_r,
                forward_launch,
                seg_min_r,
                seg_max_r,
                dx >= 0.0,
            ) else {
                continue;
            };
            let mut end_rx = first_rx + 1;
            if end_rx < ranges.len() && ranges[end_rx] < seg_max_r {
                advance_range_index(ranges, &mut end_rx, seg_max_r);
            }
            if dx >= 0.0 {
                rx_idx = end_rx;
            }
            (end_rx - first_rx, ranges[first_rx], ranges[end_rx - 1])
        } else {
            (0, seg_min_r, seg_max_r)
        };

        let dz_seg = curr.position_m[1] - prev.position_m[1];
        let range_sq = dx * dx;
        let depth_sq = dz_seg * dz_seg;
        let len_sq = range_sq + depth_sq;
        if !(len_sq.is_finite() && len_sq > 0.0) {
            continue;
        }
        let max_q = prev.q[0].abs().max(curr.q[0].abs());
        let cutoff = if is_hat {
            max_q * inv_abs_q0
        } else {
            let floor = (near_field_coeff * curr.travel_time_s.re)
                .min(prev.speed_mps * pi_over_freq)
                .max(0.0);
            4.0 * (max_q * inv_abs_q0).max(floor)
        };
        let is_steep = 3.0 * range_sq <= depth_sq;
        let seg_lo_z = prev.position_m[1].min(curr.position_m[1]);
        let seg_hi_z = prev.position_m[1].max(curr.position_m[1]);
        let est_window_len = if is_steep || !cutoff.is_finite() {
            depth_count
        } else {
            // Upper bound on `1 / |tangent_x|`: `<= sqrt(2)` when `|dz_seg| <= |dx|`,
            // otherwise `<= 2.0` since `|tangent_x| > 0.5`.
            let inv_tx_bound = if dz_seg.abs() <= dx.abs() { 1.42 } else { 2.0 };
            let z_pad = cutoff.max(0.0) * inv_tx_bound;
            let win_lo_z = seg_lo_z - z_pad;
            let win_hi_z = seg_hi_z + z_pad;
            if win_hi_z < min_rx_depth || win_lo_z > max_rx_depth {
                // Non-steep beam window misses all receiver depths (`window_start == window_end`),
                // so neither kernel enters the depth loop on this segment.
                continue;
            }
            let clamped_span = win_hi_z.min(max_rx_depth) - win_lo_z.max(min_rx_depth);
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss
            )]
            let local_est = if clamped_span < min_span {
                (1.0 + clamped_span * inv_dz)
                    .max(1.0)
                    .min((FAST_MIN_WINDOW_DEPTHS - 1) as f64) as usize
            } else {
                (2.0 + clamped_span * inv_dz).min(depth_count as f64) as usize
            };
            local_est
        };
        // Per-segment setup + per-range exact-fallback call cost when `step_phasor == None`.
        let fallback_cost = 64_usize.saturating_add(seg_ranges.saturating_mul(4));

        if prev.travel_time_s.im.to_bits() != 0
            || curr.travel_time_s.im.to_bits() != 0
            || cutoff <= 0.0
            || !cutoff.is_finite()
            || est_window_len < FAST_MIN_WINDOW_DEPTHS
        {
            if track_narrow {
                non_qual_cost = non_qual_cost.saturating_add(fallback_cost);
            }
            continue;
        }
        let dt_re = curr.travel_time_s.re - prev.travel_time_s.re;
        // Necessary condition for `compute_step_phasor`: `seg_phase <= 1e5`,
        // `|dtheta| <= 1e3`, and `grid_phase_err <= 1e-11` (with 1% margin, zero `sqrt`/`fdiv`).
        if angular_frequency * dt_re.abs() > 1.01e5
            || (phase_step_coeff * dz_seg * dt_re).abs() > 1.01e3 * len_sq
        {
            if track_narrow {
                non_qual_cost = non_qual_cost.saturating_add(fallback_cost);
            }
            continue;
        }
        if is_steep {
            let depth_gap = (min_rx_depth - seg_hi_z).max(seg_lo_z - max_rx_depth);
            if depth_gap > 0.0 && !segment_meets_hit_width(cutoff, depth_gap, range_sq, depth_sq) {
                if track_narrow {
                    non_qual_cost = non_qual_cost.saturating_add(fallback_cost);
                }
                continue;
            }
        }
        // Necessary condition for `range_fast_field_plan`'s single-sign `q(z)` check
        // bounded by the segment's actual first/last receiver ranges `[seg_r_first, seg_r_last]`:
        // on steep segments the window is `[min_rx_depth, max_rx_depth]` exactly;
        // on non-steep segments `[seg_lo_z - 0.999 * cutoff, seg_hi_z + 0.999 * cutoff]`
        // clamped to receiver depths lies strictly inside `[minimum_depth, maximum_depth]`.
        // Before rejecting a non-steep segment, snap to the actual discrete receiver
        // depths inside that conservative inner interval via the cold helper so
        // out-of-window depths cannot reject valid fast plans.
        let dq = curr.q[0] - prev.q[0];
        let q_base = prev.q[0] * len_sq;
        let dx_dq = dx * dq;
        let sr0 = (seg_r_first - prev.position_m[0]) * dx_dq;
        let sr1 = (seg_r_last - prev.position_m[0]) * dx_dq;
        let sr_min = sr0.min(sr1);
        let sr_max = sr0.max(sr1);
        let (q_z0, q_z1) = if is_steep {
            (min_rx_depth, max_rx_depth)
        } else {
            let inner_pad = 0.999 * cutoff;
            (
                (seg_lo_z - inner_pad).max(min_rx_depth),
                (seg_hi_z + inner_pad).min(max_rx_depth),
            )
        };
        if q_z0 <= q_z1 {
            let p0 = (q_z0 - prev.position_m[1]) * dz_seg * dq;
            let p1 = (q_z1 - prev.position_m[1]) * dz_seg * dq;
            let q_ok = (q_base + p0.min(p1) + sr_max > 0.0)
                || (q_base + p0.max(p1) + sr_min < 0.0)
                || (!is_steep
                    && discrete_q_can_stay_same_sign(
                        depths,
                        q_z0,
                        q_z1,
                        prev.position_m[1],
                        dz_seg,
                        dq,
                        q_base,
                        sr_min,
                        sr_max,
                    ));
            if !q_ok {
                if track_narrow {
                    non_qual_cost = non_qual_cost.saturating_add(fallback_cost);
                }
                continue;
            }
        }
        let width_steps = (2.0 * cutoff) * inv_dz;
        if segment_meets_hit_width(width_steps, 4.0, range_sq, depth_sq) {
            if track_narrow {
                return true;
            }
            if let Some(first_rx) = segment_first_range(
                ranges,
                &mut rx_idx,
                seg_idx,
                source_r,
                forward_launch,
                seg_min_r,
                seg_max_r,
                dx >= 0.0,
            ) {
                let mut end_rx = first_rx + 1;
                if end_rx < ranges.len() && ranges[end_rx] < seg_max_r {
                    advance_range_index(ranges, &mut end_rx, seg_max_r);
                }
                if dx >= 0.0 {
                    rx_idx = end_rx;
                }
                let rx_sr0 = (ranges[first_rx] - prev.position_m[0]) * dx_dq;
                let rx_sr1 = (ranges[end_rx - 1] - prev.position_m[0]) * dx_dq;
                let rx_sr_min = rx_sr0.min(rx_sr1);
                let rx_sr_max = rx_sr0.max(rx_sr1);
                let rx_q_ok = if q_z0 > q_z1 {
                    true
                } else if is_steep {
                    let p0 = (min_rx_depth - prev.position_m[1]) * dz_seg * dq;
                    let p1 = (max_rx_depth - prev.position_m[1]) * dz_seg * dq;
                    (q_base + p0.min(p1) + rx_sr_max > 0.0)
                        || (q_base + p0.max(p1) + rx_sr_min < 0.0)
                } else {
                    discrete_q_can_stay_same_sign(
                        depths,
                        q_z0,
                        q_z1,
                        prev.position_m[1],
                        dz_seg,
                        dq,
                        q_base,
                        rx_sr_min,
                        rx_sr_max,
                    )
                };
                if rx_q_ok {
                    return true;
                }
            }
            continue;
        }
        if !track_narrow {
            continue;
        }
        let tier = if seg_ranges >= 8 {
            SegmentRangeTier::Dense
        } else if seg_ranges >= 3 {
            SegmentRangeTier::Medium
        } else {
            SegmentRangeTier::Sparse
        };
        let min_hit_steps = fast_min_hit_width_steps(est_window_len, tier);
        if segment_meets_hit_width(width_steps, min_hit_steps, range_sq, depth_sq) {
            narrow_qual_gain = narrow_qual_gain
                .saturating_add(seg_ranges.saturating_mul(est_window_len).saturating_sub(32));
        } else {
            non_qual_cost = non_qual_cost.saturating_add(fallback_cost);
        }
    }
    narrow_qual_gain > 0 && narrow_qual_gain >= non_qual_cost
}

/// Selects at ray entry whether a Cartesian field kernel should run the
/// certified-`f32` coherent recurrence specialization (`FAST_FIELD = true`)
/// or the lean P1-identical exact kernel (`FAST_FIELD = false`). Incoherent
/// fields, non-uniform/unsorted/irregular grids, grids with fewer than
/// [`FAST_MIN_WINDOW_DEPTHS`] depths, non-field sinks, lossy rays, and rays
/// that can never span a fast window route straight to the exact kernel so
/// they pay zero fast-path overhead.
#[inline]
pub(super) fn can_use_fast_cartesian_field<S: InfluenceSink>(
    is_hat: bool,
    case: &Case,
    states: &[RayState],
    angular_spacing_radians: f64,
    sorted: bool,
    uniform_depth_grid: Option<UniformDepthGrid>,
) -> bool {
    if !(S::IS_COHERENT_FIELD
        && sorted
        && case.environment.run.receiver_grid == ReceiverGrid::Rectilinear
        && case.environment.positions.receiver_depths_m.len() >= FAST_MIN_WINDOW_DEPTHS
        && states.len() >= 2
        && states[0].travel_time_s.im.to_bits() == 0
        && states[1].travel_time_s.im.to_bits() == 0
        && !force_exact_p1())
    {
        return false;
    }
    let Some(grid) = uniform_depth_grid else {
        return false;
    };
    ray_can_use_fast_window(is_hat, case, states, angular_spacing_radians, grid)
}

#[cfg(test)]
mod tests {
    #[test]
    fn seek_and_advance_range_index_match_partition_point() {
        let arrays: Vec<Vec<f64>> = vec![
            vec![],
            vec![0.0],
            vec![0.0, 0.0, 1.0, 1.0, 5.0],
            (0..8).map(f64::from).collect(),
            (0..17).map(f64::from).collect(),
            (0..65).map(|i| f64::from(i) * 0.5).collect(),
        ];
        for ranges in &arrays {
            let mut targets = vec![
                -1.0, 0.0, 0.25, 0.5, 1.0, 6.5, 7.0, 7.5, 8.0, 15.5, 16.0, 32.0, 100.0,
            ];
            targets.extend(ranges.iter().copied());
            for &target in &targets {
                let expected = ranges.partition_point(|&r| r < target);
                for start in 0..=ranges.len() {
                    let mut idx = start;
                    super::seek_range_index(ranges, &mut idx, target);
                    assert_eq!(
                        idx,
                        expected,
                        "seek_range_index(len={}, start={start}, target={target})",
                        ranges.len()
                    );
                    if start <= expected {
                        let mut adv = start;
                        super::advance_range_index(ranges, &mut adv, target);
                        assert_eq!(
                            adv,
                            expected,
                            "advance_range_index(len={}, start={start}, target={target})",
                            ranges.len()
                        );
                    }
                }
            }
        }
    }
}
