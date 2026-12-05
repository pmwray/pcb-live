//! Zone fills as horizontal spans, for drawing. egui fills convex shapes
//! only, and a plane is far from convex (with holes joined by slits), so
//! each fill is cut into rows of `ROW_MM` and drawn as thin rectangles
//! (even-odd, which also gets the holes right).

use std::collections::BTreeMap;

use pcb_core::{BoardSnapshot, ItemId};

/// Row height in mm.
pub const ROW_MM: f64 = 0.1;

/// The spans of one zone: per row, the `[x0, x1]` intervals inside.
#[derive(Debug, Default, Clone)]
pub struct ZoneSpans {
    /// Board y of row 0's centre.
    pub y0: f64,
    pub rows: Vec<Vec<[f32; 2]>>,
}

/// Spans of every filled zone, rebuilt when a different board is loaded.
#[derive(Debug, Default)]
pub struct ZoneCache {
    key: Option<(u64, usize)>,
    pub spans: BTreeMap<ItemId, ZoneSpans>,
}

impl ZoneCache {
    /// Rebuild for `board` if `loaded_seq` (the `BoardLoaded` it came from)
    /// changed. Zones only change with a new board.
    pub fn update(&mut self, loaded_seq: Option<u64>, board: &BoardSnapshot) {
        let key = loaded_seq.map(|s| (s, board.zones.len()));
        if key == self.key {
            return;
        }
        self.key = key;
        self.spans = board
            .zones
            .values()
            .filter(|z| z.keepout.is_none() && !z.filled.is_empty())
            .map(|z| (z.id, spans_of(&z.filled)))
            .collect();
    }
}

/// Even-odd spans of a set of polygons, sampled at row centres. Each edge
/// adds its crossings to the rows it spans: O(edges + crossings).
pub fn spans_of(polys: &[Vec<[f64; 2]>]) -> ZoneSpans {
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for p in polys.iter().flatten() {
        lo = lo.min(p[1]);
        hi = hi.max(p[1]);
    }
    if !lo.is_finite() {
        return ZoneSpans::default();
    }
    let y0 = (lo / ROW_MM).floor() * ROW_MM + ROW_MM / 2.0;
    let n = (((hi - y0) / ROW_MM).floor() as isize + 1).max(0) as usize;
    let mut xs: Vec<Vec<f64>> = vec![Vec::new(); n];
    for poly in polys {
        if poly.len() < 3 {
            continue;
        }
        for (a, b) in poly.iter().zip(poly.iter().cycle().skip(1)) {
            let (ya, yb) = (a[1].min(b[1]), a[1].max(b[1]));
            if ya == yb {
                continue;
            }
            // Rows whose centre y satisfies ya <= y < yb.
            let first = ((ya - y0) / ROW_MM).ceil().max(0.0) as usize;
            let mut r = first;
            while r < n {
                let y = y0 + r as f64 * ROW_MM;
                if y >= yb {
                    break;
                }
                xs[r].push(a[0] + (y - a[1]) * (b[0] - a[0]) / (b[1] - a[1]));
                r += 1;
            }
        }
    }
    let rows = xs
        .into_iter()
        .map(|mut row| {
            row.sort_by(f64::total_cmp);
            row.as_chunks::<2>().0.iter().map(|c| [c[0] as f32, c[1] as f32]).filter(|s| s[1] > s[0]).collect()
        })
        .collect();
    ZoneSpans { y0, rows }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn square_with_a_hole() {
        // 10 x 10 square with a 2 x 2 hole joined by a zero-width slit,
        // the way KiCad fractures filled polygons.
        let poly = vec![
            [0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 5.0],
            [4.0, 5.0], [4.0, 6.0], [6.0, 6.0], [6.0, 4.0], [4.0, 4.0], [4.0, 5.0], [0.0, 5.0],
        ];
        let s = spans_of(&[poly]);
        let row_at = |y: f64| &s.rows[((y - s.y0) / ROW_MM).round() as usize];
        assert_eq!(row_at(1.05), &vec![[0.0, 10.0]]);
        assert_eq!(row_at(4.95), &vec![[0.0, 4.0], [6.0, 10.0]]);
        let area: f64 = s.rows.iter().flatten().map(|sp| (sp[1] - sp[0]) as f64 * ROW_MM).sum();
        assert!((area - 96.0).abs() < 0.5, "area {area}");
    }
}
