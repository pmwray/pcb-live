//! Small 2D helpers shared by the spatial index, ratsnest and parser.

pub type P = [f64; 2];

pub fn dist(a: P, b: P) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// Distance from `p` to the segment `a`–`b`.
pub fn point_segment_distance(p: P, a: P, b: P) -> f64 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let len2 = dx * dx + dy * dy;
    if len2 == 0.0 {
        return dist(p, a);
    }
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0);
    dist(p, [a[0] + t * dx, a[1] + t * dy])
}

fn orient(a: P, b: P, c: P) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

/// Whether segments `a`–`b` and `c`–`d` cross or touch.
pub fn segments_intersect(a: P, b: P, c: P, d: P) -> bool {
    let d1 = orient(c, d, a);
    let d2 = orient(c, d, b);
    let d3 = orient(a, b, c);
    let d4 = orient(a, b, d);
    if ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
    {
        return true;
    }
    // Collinear and touching cases are covered by the endpoint distances
    // in `segment_segment_distance`.
    false
}

/// Shortest distance between segments `a`–`b` and `c`–`d`.
pub fn segment_segment_distance(a: P, b: P, c: P, d: P) -> f64 {
    if segments_intersect(a, b, c, d) {
        return 0.0;
    }
    point_segment_distance(a, c, d)
        .min(point_segment_distance(b, c, d))
        .min(point_segment_distance(c, a, b))
        .min(point_segment_distance(d, a, b))
}

/// Signed area (positive when counter-clockwise in a Y-up frame).
pub fn polygon_area(pts: &[P]) -> f64 {
    let n = pts.len();
    if n < 3 {
        return 0.0;
    }
    let mut s = 0.0;
    for i in 0..n {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        s += a[0] * b[1] - b[0] * a[1];
    }
    s / 2.0
}

/// Points along the arc that starts at `s`, passes through `m` and ends at
/// `e`, at most 5° apart. The first and last points are exactly `s` and `e`.
pub fn arc_points(s: P, m: P, e: P) -> Vec<P> {
    let d = 2.0 * (s[0] * (m[1] - e[1]) + m[0] * (e[1] - s[1]) + e[0] * (s[1] - m[1]));
    if d.abs() < 1e-12 {
        return vec![s, e];
    }
    let sq = |p: P| p[0] * p[0] + p[1] * p[1];
    let ux = (sq(s) * (m[1] - e[1]) + sq(m) * (e[1] - s[1]) + sq(e) * (s[1] - m[1])) / d;
    let uy = (sq(s) * (e[0] - m[0]) + sq(m) * (s[0] - e[0]) + sq(e) * (m[0] - s[0])) / d;
    let c = [ux, uy];
    arc_points_center(c, s, e, Some(m), None)
}

/// Points along an arc around `c` from `s` to `e`. The sweep is taken from
/// `sweep_deg` if given (positive = increasing atan2 angle), otherwise the
/// direction that passes through `via`.
pub fn arc_points_center(c: P, s: P, e: P, via: Option<P>, sweep_deg: Option<f64>) -> Vec<P> {
    use std::f64::consts::TAU;
    let r = dist(c, s);
    let ang = |p: P| (p[1] - c[1]).atan2(p[0] - c[0]);
    let a0 = ang(s);
    let sweep = match sweep_deg {
        Some(sd) => sd.to_radians(),
        None => {
            let a1 = ang(e);
            let pos = (a1 - a0).rem_euclid(TAU);
            match via {
                Some(m) => {
                    let am = (ang(m) - a0).rem_euclid(TAU);
                    if am <= pos {
                        pos
                    } else {
                        pos - TAU
                    }
                }
                None => pos,
            }
        }
    };
    let n = ((sweep.abs() / 5f64.to_radians()).ceil() as usize).max(2);
    let mut pts = Vec::with_capacity(n + 1);
    pts.push(s);
    for i in 1..n {
        let a = a0 + sweep * (i as f64) / (n as f64);
        pts.push([c[0] + r * a.cos(), c[1] + r * a.sin()]);
    }
    pts.push(match sweep_deg {
        Some(_) => {
            let a = a0 + sweep;
            [c[0] + r * a.cos(), c[1] + r * a.sin()]
        }
        None => e,
    });
    pts
}

/// Join Edge.Cuts pieces into loops and return the largest one as a closed
/// polygon (first point not repeated at the end). Pieces are polylines; a
/// piece flagged `closed` is already a loop. Endpoints closer than 1 µm are
/// treated as joined. With no closed loop, the longest chain is returned.
pub fn chain_outline(pieces: Vec<(Vec<P>, bool)>) -> Vec<P> {
    const EPS: f64 = 1e-3;
    let near = |a: P, b: P| (a[0] - b[0]).abs() <= EPS && (a[1] - b[1]).abs() <= EPS;
    let mut loops: Vec<Vec<P>> = Vec::new();
    let mut open: Vec<Vec<P>> = Vec::new();
    for (pts, closed) in pieces {
        if pts.len() < 2 {
            continue;
        }
        if closed {
            let mut p = pts;
            if p.len() > 1 && near(p[0], *p.last().unwrap()) {
                p.pop();
            }
            loops.push(p);
        } else {
            open.push(pts);
        }
    }
    let mut chains: Vec<Vec<P>> = Vec::new();
    while let Some(mut chain) = open.pop() {
        loop {
            if chain.len() > 2 && near(chain[0], *chain.last().unwrap()) {
                break;
            }
            let end = *chain.last().unwrap();
            let start = chain[0];
            let mut found = false;
            for i in 0..open.len() {
                let p = &open[i];
                let (ps, pe) = (p[0], *p.last().unwrap());
                if near(end, ps) {
                    let p = open.swap_remove(i);
                    chain.extend_from_slice(&p[1..]);
                } else if near(end, pe) {
                    let mut p = open.swap_remove(i);
                    p.reverse();
                    chain.extend_from_slice(&p[1..]);
                } else if near(start, pe) {
                    let mut p = open.swap_remove(i);
                    p.extend_from_slice(&chain[1..]);
                    chain = p;
                } else if near(start, ps) {
                    let mut p = open.swap_remove(i);
                    p.reverse();
                    p.extend_from_slice(&chain[1..]);
                    chain = p;
                } else {
                    continue;
                }
                found = true;
                break;
            }
            if !found {
                break;
            }
        }
        if chain.len() > 2 && near(chain[0], *chain.last().unwrap()) {
            chain.pop();
            loops.push(chain);
        } else {
            chains.push(chain);
        }
    }
    if let Some(best) = loops
        .into_iter()
        .max_by(|a, b| polygon_area(a).abs().total_cmp(&polygon_area(b).abs()))
    {
        return best;
    }
    chains
        .into_iter()
        .max_by_key(|c| c.len())
        .unwrap_or_default()
}

/// Even-odd point-in-polygon (the polygon is implicitly closed).
pub fn point_in_polygon(p: P, poly: &[P]) -> bool {
    let mut inside = false;
    let n = poly.len();
    if n < 3 {
        return false;
    }
    let mut j = n - 1;
    for i in 0..n {
        let (a, b) = (poly[i], poly[j]);
        if (a[1] > p[1]) != (b[1] > p[1]) {
            let x = a[0] + (p[1] - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
            if p[0] < x {
                inside = !inside;
            }
        }
        j = i;
    }
    inside
}

/// Bounding box `(min, max)` of a point list.
pub fn bounds_of(pts: &[P]) -> (P, P) {
    let mut lo = [f64::INFINITY; 2];
    let mut hi = [f64::NEG_INFINITY; 2];
    for p in pts {
        lo = [lo[0].min(p[0]), lo[1].min(p[1])];
        hi = [hi[0].max(p[0]), hi[1].max(p[1])];
    }
    (lo, hi)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_distances() {
        assert_eq!(point_segment_distance([0.0, 1.0], [-1.0, 0.0], [1.0, 0.0]), 1.0);
        assert_eq!(
            segment_segment_distance([0.0, -1.0], [0.0, 1.0], [-1.0, 0.0], [1.0, 0.0]),
            0.0
        );
        assert_eq!(
            segment_segment_distance([0.0, 0.0], [1.0, 0.0], [0.0, 2.0], [1.0, 2.0]),
            2.0
        );
    }

    #[test]
    fn chains_reversed_pieces() {
        let pieces = vec![
            (vec![[0.0, 0.0], [10.0, 0.0]], false),
            (vec![[10.0, 5.0], [10.0, 0.0]], false), // reversed
            (vec![[0.0, 5.0], [0.0, 0.0]], false),
            (vec![[10.0, 5.0], [0.0, 5.0]], false),
        ];
        let out = chain_outline(pieces);
        assert_eq!(out.len(), 4);
        assert!((polygon_area(&out).abs() - 50.0).abs() < 1e-9);
    }

    #[test]
    fn arc_through_mid() {
        // Quarter circle of radius 1 from (1,0) through 45° to (0,1).
        let h = std::f64::consts::FRAC_1_SQRT_2;
        let pts = arc_points([1.0, 0.0], [h, h], [0.0, 1.0]);
        assert_eq!(pts[0], [1.0, 0.0]);
        assert_eq!(*pts.last().unwrap(), [0.0, 1.0]);
        for p in &pts {
            assert!((dist(*p, [0.0, 0.0]) - 1.0).abs() < 1e-9);
        }
        assert!(pts.len() >= 19);
    }
}

#[cfg(test)]
mod polygon_tests {
    use super::*;

    #[test]
    fn point_in_polygon_even_odd() {
        let sq = [[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0]];
        assert!(point_in_polygon([5.0, 5.0], &sq));
        assert!(!point_in_polygon([11.0, 5.0], &sq));
        // A hole joined by a slit.
        let holed = [
            [0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 5.0],
            [4.0, 5.0], [4.0, 6.0], [6.0, 6.0], [6.0, 4.0], [4.0, 4.0], [4.0, 5.0], [0.0, 5.0],
        ];
        assert!(!point_in_polygon([5.0, 5.5], &holed));
        assert!(point_in_polygon([8.0, 5.5], &holed));
        assert_eq!(bounds_of(&sq), ([0.0, 0.0], [10.0, 10.0]));
    }
}
