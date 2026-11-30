use super::*;
use anyremote_windows_control::Rect;

/// Each local origin is a displacement from the presented anchor's client origin.
/// Fit a whole group with one translation whenever possible, preserving gaps and
/// overlaps. On an oversized axis pin each outer to its nearest reachable edge.
pub(super) fn project(
    entries: &[Entry],
    geometry: &[(Rect, Rect)],
    anchor: usize,
    work: Rect,
    margin: [u32; 2],
) -> Result<Vec<Rect>> {
    let mut result: Vec<_> = geometry.iter().map(|(outer, _)| *outer).collect();
    for (axis, margin) in margin.into_iter().enumerate() {
        let edges = |r: Rect| {
            if axis == 0 {
                (i64::from(r.left), i64::from(r.right))
            } else {
                (i64::from(r.top), i64::from(r.bottom))
            }
        };
        let (start, end) = edges(geometry[anchor].1);
        let (low, high) = edges(work);
        let denominator = i64::from(entries[anchor].size[axis]);
        ensure!(
            end > start && high > low && denominator > 0,
            "empty layout coordinate space"
        );
        let mut spans = Vec::with_capacity(entries.len());
        for (e, (outer, client)) in entries.iter().zip(geometry) {
            let (left, right) = edges(*outer);
            let width = right - left;
            ensure!(
                width > 0 && width <= high - low,
                "window exceeds layout work area"
            );
            let delta = i128::from(e.origin[axis]) * i128::from(end - start);
            let rounded = (delta.abs() + i128::from(denominator / 2)) / i128::from(denominator)
                * delta.signum();
            let x = start + i64::try_from(rounded)? + left - edges(*client).0;
            spans.push((x, width));
        }
        let first = spans
            .iter()
            .map(|&(x, _)| x)
            .min()
            .context("empty layout")?;
        let last = spans.iter().map(|&(x, w)| x + w).max().unwrap();
        let shift = if last - first <= high - low {
            // Keep one native drag-threshold of physical room on either side
            // when it fits. This reserves movement space only, never a receiver.
            let room = i64::from(margin).min((high - low - (last - first)) / 2);
            0i64.clamp(low + room - first, high - room - last)
        } else {
            0
        };
        for (rect, (x, w)) in result.iter_mut().zip(spans) {
            let left = (x + shift).clamp(low, high - w);
            let (a, b) = (i32::try_from(left)?, i32::try_from(left + w)?);
            if axis == 0 {
                rect.left = a;
                rect.right = b;
            } else {
                rect.top = a;
                rect.bottom = b;
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn rect(x: i32, w: i32) -> Rect {
        Rect {
            left: x,
            right: x + w,
            top: 30,
            bottom: 130,
        }
    }
    fn entry(x: i32, size: u32) -> Entry {
        Entry {
            attachment: 1,
            mapping_id: 1,
            origin: [x, 0],
            size: [size, 100],
        }
    }
    #[test]
    fn fits_group_with_chrome_and_signed_anchor_scale_without_changing_sizes() {
        let areas = [
            (rect(-800, 260), rect(-790, 240)),
            (rect(-350, 220), rect(-340, 200)),
        ];
        let result = project(
            &[entry(-125, 120), entry(0, 100)],
            &areas,
            1,
            rect(-580, 570),
            [0, 0],
        )
        .unwrap();
        assert_eq!(result, [rect(-580, 260), rect(-330, 220)]);
    }
    #[test]
    fn oversized_span_fits_roots_and_reports_measured_spacing() {
        let roots = [
            (rect(20, 150), rect(20, 150)),
            (rect(30, 200), rect(30, 200)),
        ];
        assert_eq!(
            project(
                &[entry(0, 150), entry(i32::MAX, 100)],
                &roots,
                0,
                rect(-100, 700),
                [4, 4]
            )
            .unwrap(),
            [rect(20, 150), rect(400, 200)]
        );
        assert!(
            project(
                &[entry(0, 150), entry(0, 100)],
                &roots,
                0,
                rect(0, 180),
                [4, 4]
            )
            .is_err()
        );
    }

    #[test]
    fn pinned_single_window_keeps_room_without_shrinking_or_moving_an_interior_window() {
        for (start, work_width, expected) in [
            (-100, 260, -94),
            (-40, 260, -46),
            (-100, 204, -98),
            (-100, 200, -100),
            (-89, 320, -89),
        ] {
            let root = rect(start, 200);
            let output = project(
                &[entry(0, 200)],
                &[(root, root)],
                0,
                rect(-100, work_width),
                [6, 6],
            )
            .unwrap();
            assert_eq!(output[0], rect(expected, 200));
        }
    }
}
