//! Map a segment to the receiver columns it actually crosses. The cursor is
//! the last visited column, including on a reversal or at the source station.
use std::ops::Range;

pub(super) fn crossed_ranges(ranges: &[f64], cursor: &mut usize, a: f64, b: f64) -> Range<usize> {
    let start = *cursor;
    if ranges[start] < b {
        while *cursor + 1 < ranges.len() && ranges[*cursor + 1] < b {
            *cursor += 1;
        }
        let mut lo = start;
        while lo <= *cursor && ranges[lo] < a {
            lo += 1;
        }
        lo..*cursor + 1
    } else {
        while *cursor > 0 && ranges[*cursor - 1] > b {
            *cursor -= 1;
        }
        let mut hi = start + 1;
        while hi > *cursor && ranges[hi - 1] >= a {
            hi -= 1;
        }
        *cursor..hi
    }
}

/// A multi-hit beam repays the phasor setup with avoided sin/cos calls.
/// Thinner beams save divisions across tested depths plus avoided sin/cos on
/// expected hit depths (`beam_diameter / projected_step`); charge per-column
/// certification and one per-segment phasor setup against that combined work.
#[inline]
#[allow(clippy::cast_precision_loss)]
pub(super) fn amortizes_setup(
    depths: usize,
    columns: usize,
    beam_diameter: f64,
    projected_step: f64,
) -> bool {
    const PER_COLUMN_DEPTHS: f64 = 22.0;
    const PER_SEGMENT_DEPTHS: f64 = 36.0;
    const HIT_WEIGHT: f64 = 4.0;
    beam_diameter >= 4.0 * projected_step
        || ((depths as f64 - PER_COLUMN_DEPTHS) * projected_step + HIT_WEIGHT * beam_diameter)
            * (columns as f64)
            >= PER_SEGMENT_DEPTHS * projected_step
}

#[cfg(test)]
mod tests {
    use super::crossed_ranges;

    #[test]
    fn span_and_cursor_match_the_scalar_walk_including_endpoint_reversals() {
        let ranges = [0.0, 1.0, 3.5, 7.0];
        let turns = [-1.0, 0.0, 0.5, 1.0, 2.0, 3.5, 7.0, 8.0];
        for start in 0..ranges.len() {
            for a in turns {
                for b in turns {
                    let mut cursor = start;
                    let span = crossed_ranges(&ranges, &mut cursor, a, b);
                    let mut actual: Vec<_> = span.collect();
                    if a > b {
                        actual.reverse();
                    }
                    let mut expected = Vec::new();
                    let mut i = start;
                    loop {
                        if ranges[i] >= a.min(b) && ranges[i] < a.max(b) {
                            expected.push(i);
                        }
                        if ranges[i] < b && i + 1 < ranges.len() && ranges[i + 1] < b {
                            i += 1;
                        } else if ranges[i] >= b && i > 0 && ranges[i - 1] > b {
                            i -= 1;
                        } else {
                            break;
                        }
                    }
                    assert_eq!((actual, cursor), (expected, i), "start={start} a={a} b={b}");
                }
            }
        }
    }
}
