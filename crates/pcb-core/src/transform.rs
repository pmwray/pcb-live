//! Footprint-to-board transform math (SPEC 9.2).
//!
//! KiCad convention: +X right, +Y down, angles in degrees, positive angles
//! turn counter-clockwise on screen. With `theta` in radians:
//!
//! ```text
//! x_board = x_fp + x_local * cos(theta) + y_local * sin(theta)
//! y_board = y_fp - x_local * sin(theta) + y_local * cos(theta)
//! ```
//!
//! Multiples of 90 degrees use exact sines and cosines, so a pad on a
//! footprint at 90 degrees lands on exact coordinates instead of picking up
//! 1e-16 errors.

use crate::model::{Footprint, Pad};

/// Angle in degrees normalised to `[0, 360)`.
pub fn normalize_deg(a: f64) -> f64 {
    let mut r = a % 360.0;
    if r < 0.0 {
        r += 360.0;
    }
    if r >= 360.0 {
        r -= 360.0;
    }
    // Fold -0.0 into 0.0 so equal angles compare and serialise equal.
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

/// `(sin, cos)` of an angle in degrees, exact at multiples of 90.
pub fn sin_cos_deg(a: f64) -> (f64, f64) {
    let n = normalize_deg(a);
    if n == 0.0 {
        (0.0, 1.0)
    } else if n == 90.0 {
        (1.0, 0.0)
    } else if n == 180.0 {
        (0.0, -1.0)
    } else if n == 270.0 {
        (-1.0, 0.0)
    } else {
        n.to_radians().sin_cos()
    }
}

/// Map a footprint-local point to board space.
pub fn local_to_board(origin: [f64; 2], rotation_deg: f64, local: [f64; 2]) -> [f64; 2] {
    let (s, c) = sin_cos_deg(rotation_deg);
    [
        origin[0] + local[0] * c + local[1] * s,
        origin[1] - local[0] * s + local[1] * c,
    ]
}

/// Inverse of [`local_to_board`].
pub fn board_to_local(origin: [f64; 2], rotation_deg: f64, p: [f64; 2]) -> [f64; 2] {
    let (s, c) = sin_cos_deg(rotation_deg);
    let dx = p[0] - origin[0];
    let dy = p[1] - origin[1];
    [dx * c - dy * s, dx * s + dy * c]
}

/// Half extents of the axis-aligned box around a `size` rectangle rotated by
/// `rotation_deg`.
pub fn rotated_half_extents(size: [f64; 2], rotation_deg: f64) -> [f64; 2] {
    let (s, c) = sin_cos_deg(rotation_deg);
    let hw = size[0] / 2.0;
    let hh = size[1] / 2.0;
    [
        (hw * c).abs() + (hh * s).abs(),
        (hw * s).abs() + (hh * c).abs(),
    ]
}

/// Recompute one pad's board-space position and angle from its local ones.
pub fn apply_pad_transform(pad: &mut Pad, fp_position: [f64; 2], fp_rotation_deg: f64) {
    pad.position = local_to_board(fp_position, fp_rotation_deg, pad.local_position);
    pad.rotation_deg = normalize_deg(fp_rotation_deg + pad.local_rotation_deg);
}

/// Recompute every pad of a footprint (on `BoardLoaded` and `FootprintMoved`).
pub fn recompute_footprint_pads(fp: &mut Footprint) {
    let pos = fp.position;
    let rot = fp.rotation_deg;
    for pad in &mut fp.pads {
        apply_pad_transform(pad, pos, rot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: [f64; 2], b: [f64; 2]) -> bool {
        (a[0] - b[0]).abs() < 1e-12 && (a[1] - b[1]).abs() < 1e-12
    }

    #[test]
    fn quarter_turns_are_exact() {
        // A point to the right of the origin turns to "up" (−Y) at 90°.
        assert_eq!(local_to_board([0.0, 0.0], 90.0, [1.0, 0.0]), [0.0, -1.0]);
        assert_eq!(local_to_board([0.0, 0.0], 180.0, [1.0, 0.0]), [-1.0, 0.0]);
        assert_eq!(local_to_board([0.0, 0.0], -90.0, [1.0, 0.0]), [0.0, 1.0]);
    }

    #[test]
    fn inverse_round_trips() {
        for rot in [0.0, 12.5, 90.0, 133.0, 270.0, -45.0] {
            let p = local_to_board([3.0, -2.0], rot, [1.25, 0.75]);
            assert!(close(board_to_local([3.0, -2.0], rot, p), [1.25, 0.75]));
        }
    }

    #[test]
    fn normalize_handles_edges() {
        assert_eq!(normalize_deg(-90.0), 270.0);
        assert_eq!(normalize_deg(720.0), 0.0);
        assert_eq!(normalize_deg(-0.0).to_bits(), 0.0f64.to_bits());
        assert_eq!(normalize_deg(-1e-20), 0.0);
    }

    #[test]
    fn extents_of_rotated_rect() {
        assert_eq!(rotated_half_extents([2.0, 1.0], 90.0), [0.5, 1.0]);
    }
}
