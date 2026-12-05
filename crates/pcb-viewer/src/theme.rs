//! Colours for layers, items and statuses.

use egui::Color32;
use pcb_core::LayerId;

pub fn layer_color(l: LayerId) -> Color32 {
    match l {
        LayerId::FCu => Color32::from_rgb(200, 52, 52),
        LayerId::In1Cu => Color32::from_rgb(127, 200, 127),
        LayerId::In2Cu => Color32::from_rgb(206, 125, 44),
        LayerId::In3Cu => Color32::from_rgb(79, 203, 203),
        LayerId::In4Cu => Color32::from_rgb(219, 98, 139),
        LayerId::BCu => Color32::from_rgb(77, 127, 196),
        LayerId::EdgeCuts => Color32::from_rgb(208, 210, 205),
        LayerId::FSilkS => Color32::from_rgb(242, 237, 161),
        LayerId::BSilkS => Color32::from_rgb(232, 178, 167),
        LayerId::FFab => Color32::from_rgb(175, 175, 175),
        LayerId::BFab => Color32::from_rgb(88, 93, 132),
        // F.CrtYd and B.CrtYd.
        LayerId::Other(31) => Color32::from_rgb(255, 38, 226),
        LayerId::Other(29) => Color32::from_rgb(38, 233, 255),
        _ => Color32::GRAY,
    }
}

pub const BOARD_FILL: Color32 = Color32::from_rgb(18, 24, 20);
pub const CANVAS_BG: Color32 = Color32::from_rgb(12, 12, 14);
pub const GRID: Color32 = Color32::from_rgba_premultiplied(60, 60, 66, 90);
pub const THT_PAD: Color32 = Color32::from_rgb(194, 166, 63);
pub const VIA_RING: Color32 = Color32::from_rgb(170, 170, 170);
pub const DRILL: Color32 = Color32::from_rgb(30, 30, 30);
pub const RATSNEST: Color32 = Color32::from_rgb(220, 220, 240);
pub const WAVEFRONT: Color32 = Color32::from_rgb(255, 196, 0);
pub const ACTIVE_PATH: Color32 = Color32::from_rgb(0, 230, 255);
pub const HIGHLIGHT: Color32 = Color32::from_rgb(255, 255, 255);
pub const GLOW: Color32 = Color32::from_rgb(120, 255, 170);

pub fn severity_color(s: pcb_core::Severity) -> Color32 {
    match s {
        pcb_core::Severity::Info => Color32::from_rgb(80, 160, 255),
        pcb_core::Severity::Warning => Color32::from_rgb(255, 190, 40),
        pcb_core::Severity::Error => Color32::from_rgb(255, 80, 80),
    }
}

/// `c` with its alpha scaled by `a` (0–1).
pub fn alpha(c: Color32, a: f32) -> Color32 {
    let [r, g, b, _] = c.to_array();
    Color32::from_rgba_unmultiplied(r, g, b, (a.clamp(0.0, 1.0) * 255.0) as u8)
}
