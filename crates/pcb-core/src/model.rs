//! Board geometry (SPEC 4.1–4.2). All lengths are `f64` millimetres in
//! KiCad's frame: +X right, +Y down, angles in degrees counter-clockwise.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::transform;

pub type NetId = u32;
pub type ItemId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum LayerId {
    FCu,
    In1Cu,
    In2Cu,
    In3Cu,
    In4Cu,
    BCu,
    FSilkS,
    BSilkS,
    FFab,
    BFab,
    EdgeCuts,
    /// Any other layer, by its KiCad 9/10 standard layer ordinal (see
    /// [`LayerId::from_kicad_name`]).
    Other(u16),
}

/// Copper layers in stack order, top to bottom.
/// Whether a net name looks like a power or plane net (GND, +3V3, VCC, ...).
/// Such nets are usually left to copper planes, so the ratsnest hides them
/// and the embedded router skips them by default. Hierarchical prefixes
/// (`/sheet/GND`) are ignored.
pub fn is_power_net_name(name: &str) -> bool {
    let n = name.rsplit('/').next().unwrap_or(name).to_ascii_uppercase();
    n.starts_with('+')
        || ["GND", "AGND", "DGND", "PGND", "VCC", "VDD", "VSS", "VEE"]
            .iter()
            .any(|p| n == *p || n.starts_with(&format!("{p}_")))
}

/// Whether a net is a ground net (SPEC 13.1): its name after the last `/`
/// is, case-insensitively, `GND`, `VSS` or `0V`, or starts or ends with
/// `GND` (`AGND`, `GNDA`, `DGND`, `GND_ISO`).
pub fn is_ground_net_name(name: &str) -> bool {
    let n = name.rsplit('/').next().unwrap_or(name).to_ascii_uppercase();
    n == "VSS" || n == "0V" || n.starts_with("GND") || n.ends_with("GND")
}

pub const COPPER_LAYERS: [LayerId; 6] = [
    LayerId::FCu,
    LayerId::In1Cu,
    LayerId::In2Cu,
    LayerId::In3Cu,
    LayerId::In4Cu,
    LayerId::BCu,
];

/// Non-copper layers without a dedicated variant, keyed by the layer
/// ordinals KiCad 9 and 10 write. Fixing the ordinal here (rather than using
/// whatever a file's layer table says) keeps `Other(n)` the same for every
/// file version, and lets the writer name the layer again.
const STANDARD_OTHER_LAYERS: &[(&str, u16)] = &[
    ("F.Mask", 1),
    ("B.Mask", 3),
    ("F.Adhes", 9),
    ("B.Adhes", 11),
    ("F.Paste", 13),
    ("B.Paste", 15),
    ("Dwgs.User", 17),
    ("Cmts.User", 19),
    ("Eco1.User", 21),
    ("Eco2.User", 23),
    ("Margin", 27),
    ("B.CrtYd", 29),
    ("F.CrtYd", 31),
    ("User.1", 39),
    ("User.2", 41),
    ("User.3", 43),
    ("User.4", 45),
    ("User.5", 47),
    ("User.6", 49),
    ("User.7", 51),
    ("User.8", 53),
    ("User.9", 55),
];

/// Long user-facing names KiCad accepts for the canonical short ones.
const LAYER_ALIASES: &[(&str, &str)] = &[
    ("F.Silkscreen", "F.SilkS"),
    ("B.Silkscreen", "B.SilkS"),
    ("F.Courtyard", "F.CrtYd"),
    ("B.Courtyard", "B.CrtYd"),
    ("F.Adhesive", "F.Adhes"),
    ("B.Adhesive", "B.Adhes"),
    ("User.Drawings", "Dwgs.User"),
    ("User.Comments", "Cmts.User"),
    ("User.Eco1", "Eco1.User"),
    ("User.Eco2", "Eco2.User"),
];

impl LayerId {
    /// Layer for a KiCad layer name (canonical or long form). `None` for
    /// wildcard names such as `*.Cu` and for unknown layers.
    pub fn from_kicad_name(name: &str) -> Option<LayerId> {
        let name = LAYER_ALIASES
            .iter()
            .find(|(alias, _)| *alias == name)
            .map_or(name, |(_, canonical)| canonical);
        Some(match name {
            "F.Cu" => LayerId::FCu,
            "In1.Cu" => LayerId::In1Cu,
            "In2.Cu" => LayerId::In2Cu,
            "In3.Cu" => LayerId::In3Cu,
            "In4.Cu" => LayerId::In4Cu,
            "B.Cu" => LayerId::BCu,
            "F.SilkS" => LayerId::FSilkS,
            "B.SilkS" => LayerId::BSilkS,
            "F.Fab" => LayerId::FFab,
            "B.Fab" => LayerId::BFab,
            "Edge.Cuts" => LayerId::EdgeCuts,
            other => {
                return STANDARD_OTHER_LAYERS
                    .iter()
                    .find(|(n, _)| *n == other)
                    .map(|(_, ord)| LayerId::Other(*ord))
            }
        })
    }

    /// Canonical KiCad name, if the layer has one.
    pub fn kicad_name(&self) -> Option<&'static str> {
        Some(match self {
            LayerId::FCu => "F.Cu",
            LayerId::In1Cu => "In1.Cu",
            LayerId::In2Cu => "In2.Cu",
            LayerId::In3Cu => "In3.Cu",
            LayerId::In4Cu => "In4.Cu",
            LayerId::BCu => "B.Cu",
            LayerId::FSilkS => "F.SilkS",
            LayerId::BSilkS => "B.SilkS",
            LayerId::FFab => "F.Fab",
            LayerId::BFab => "B.Fab",
            LayerId::EdgeCuts => "Edge.Cuts",
            LayerId::Other(ord) => {
                return STANDARD_OTHER_LAYERS
                    .iter()
                    .find(|(_, o)| o == ord)
                    .map(|(n, _)| *n)
            }
        })
    }

    pub fn is_copper(&self) -> bool {
        self.copper_index().is_some()
    }

    /// Position in [`COPPER_LAYERS`] (0 = F.Cu, 5 = B.Cu).
    pub fn copper_index(&self) -> Option<usize> {
        COPPER_LAYERS.iter().position(|l| l == self)
    }

    /// The matching layer on the other side of the board. Inner copper and
    /// side-less layers map to themselves.
    pub fn flip_side(&self) -> LayerId {
        match self {
            LayerId::FCu => LayerId::BCu,
            LayerId::BCu => LayerId::FCu,
            LayerId::FSilkS => LayerId::BSilkS,
            LayerId::BSilkS => LayerId::FSilkS,
            LayerId::FFab => LayerId::BFab,
            LayerId::BFab => LayerId::FFab,
            LayerId::Other(ord) => {
                let flipped = match ord {
                    1 => 3,
                    3 => 1,
                    9 => 11,
                    11 => 9,
                    13 => 15,
                    15 => 13,
                    29 => 31,
                    31 => 29,
                    o => *o,
                };
                LayerId::Other(flipped)
            }
            other => *other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PadShape {
    Rect,
    Circle,
    Oval,
    RoundRect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackSegment {
    pub id: ItemId,
    pub kicad_uuid: Option<String>, // Preserved for KiCad 10 IPC round-trip updates
    pub net_id: NetId,
    pub layer: LayerId,
    pub start: [f64; 2],
    pub end: [f64; 2],
    pub width_mm: f64,
    /// Kept by every rip-up (SPEC 11.7).
    #[serde(default)]
    pub locked: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Via {
    pub id: ItemId,
    pub kicad_uuid: Option<String>,
    pub net_id: NetId,
    pub position: [f64; 2],
    pub diameter_mm: f64,
    pub drill_mm: f64,
    pub start_layer: LayerId,
    pub end_layer: LayerId,
    /// Kept by every rip-up (SPEC 11.7).
    #[serde(default)]
    pub locked: bool,
}

impl Via {
    /// Inclusive range of copper indices the via spans.
    pub fn copper_span(&self) -> (usize, usize) {
        let a = self.start_layer.copper_index().unwrap_or(0);
        let b = self
            .end_layer
            .copper_index()
            .unwrap_or(COPPER_LAYERS.len() - 1);
        (a.min(b), a.max(b))
    }

    pub fn on_layer(&self, layer: LayerId) -> bool {
        match layer.copper_index() {
            Some(i) => {
                let (a, b) = self.copper_span();
                a <= i && i <= b
            }
            None => false,
        }
    }
}

/// What a keep-out zone forbids.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoneKeepout {
    pub tracks: bool,
    pub vias: bool,
    pub copper_pour: bool,
}

/// A copper zone (or keep-out area) on one copper layer. KiCad zones that
/// span several layers become one `Zone` per layer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Zone {
    pub id: ItemId,
    pub kicad_uuid: Option<String>,
    /// 0 for keep-outs and unconnected pours.
    pub net_id: NetId,
    pub name: String,
    pub layer: LayerId,
    /// The zone's outline as drawn.
    pub outline: Vec<[f64; 2]>,
    /// The poured copper, as KiCad last filled it: one polygon per
    /// connected area, holes joined to the outside by zero-width slits
    /// (even-odd fill). Empty if the zone was never filled.
    pub filled: Vec<Vec<[f64; 2]>>,
    /// `Some` for a rule area (keep-out), which has no copper.
    pub keepout: Option<ZoneKeepout>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pad {
    pub id: ItemId,
    pub footprint_ref: String,
    pub pad_number: String,
    pub net_id: NetId,
    pub local_position: [f64; 2], // Footprint-relative position from .kicad_pcb (at ...)
    pub local_rotation_deg: f64,  // Footprint-relative angle
    pub position: [f64; 2],       // Computed board-space absolute position
    pub size_mm: [f64; 2],
    pub rotation_deg: f64, // Computed board-space absolute angle
    pub shape: PadShape,
    pub layers: Vec<LayerId>,
    /// KiCad's `pinfunction` (the symbol pin's name), if known.
    #[serde(default)]
    pub pin_function: String,
}

impl Pad {
    pub fn on_layer(&self, layer: LayerId) -> bool {
        self.layers.contains(&layer)
    }

    pub fn copper_layers(&self) -> impl Iterator<Item = LayerId> + '_ {
        self.layers.iter().copied().filter(LayerId::is_copper)
    }

    /// Whether `p` lies inside the pad grown by `inflate` mm. Circles use
    /// their radius; the other shapes use their bounding rectangle.
    pub fn contains(&self, p: [f64; 2], inflate: f64) -> bool {
        if self.shape == PadShape::Circle {
            let r = self.size_mm[0].min(self.size_mm[1]) / 2.0 + inflate;
            let dx = p[0] - self.position[0];
            let dy = p[1] - self.position[1];
            return dx * dx + dy * dy <= r * r + 1e-12;
        }
        let l = transform::board_to_local(self.position, self.rotation_deg, p);
        l[0].abs() <= self.size_mm[0] / 2.0 + inflate + 1e-9
            && l[1].abs() <= self.size_mm[1] / 2.0 + inflate + 1e-9
    }

    /// Axis-aligned bounds `(min, max)` in board space.
    pub fn bounds(&self) -> ([f64; 2], [f64; 2]) {
        let h = transform::rotated_half_extents(self.size_mm, self.rotation_deg);
        (
            [self.position[0] - h[0], self.position[1] - h[1]],
            [self.position[0] + h[0], self.position[1] + h[1]],
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Footprint {
    pub reference: String, // Unique key, e.g. "U1"
    pub kicad_uuid: Option<String>,
    pub value: String,
    pub position: [f64; 2],
    pub rotation_deg: f64,
    pub layer: LayerId,
    pub pads: Vec<Pad>,
    /// Silkscreen, fab, courtyard and other drawings, in the footprint's own
    /// frame (like `Pad::local_position`).
    #[serde(default)]
    pub graphics: Vec<FpGraphic>,
    /// Not moved by viewer gestures (SPEC 11.7).
    #[serde(default)]
    pub locked: bool,
    /// The uuid of the KiCad group the footprint belongs to (the innermost
    /// one if groups nest). Footprints in one group move together (SPEC 13.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

/// One footprint drawing, kept as KiCad describes it so a `.kicad_pcb`
/// round trip is exact. Coordinates are footprint-local:
/// `board = local_to_board(fp.position, fp.rotation_deg, local)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum GraphicShape {
    Line { start: [f64; 2], end: [f64; 2] },
    Arc { start: [f64; 2], mid: [f64; 2], end: [f64; 2] },
    /// A circle through `end`.
    Circle { center: [f64; 2], end: [f64; 2] },
    /// Opposite corners, axis-aligned in the footprint's frame.
    Rect { start: [f64; 2], end: [f64; 2] },
    Poly { points: Vec<[f64; 2]> },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FpGraphic {
    pub layer: LayerId,
    pub shape: GraphicShape,
    pub width_mm: f64,
    pub filled: bool,
}

impl GraphicShape {
    /// The outline as points in the footprint's frame, and whether it closes.
    /// Arcs and circles are sampled at 5° or finer.
    pub fn local_points(&self) -> (Vec<[f64; 2]>, bool) {
        match self {
            GraphicShape::Line { start, end } => (vec![*start, *end], false),
            GraphicShape::Arc { start, mid, end } => (crate::geometry::arc_points(*start, *mid, *end), false),
            GraphicShape::Circle { center, end } => {
                let mut pts = crate::geometry::arc_points_center(*center, *end, *end, None, Some(360.0));
                pts.pop();
                (pts, true)
            }
            GraphicShape::Rect { start: a, end: b } => (vec![*a, [b[0], a[1]], *b, [a[0], b[1]]], true),
            GraphicShape::Poly { points } => (points.clone(), true),
        }
    }

    /// Mirror across the footprint's local Y axis (x -> -x).
    pub fn mirror_x(&mut self) {
        let m = |p: &mut [f64; 2]| p[0] = -p[0];
        match self {
            GraphicShape::Line { start, end } | GraphicShape::Rect { start, end } => {
                m(start);
                m(end);
            }
            GraphicShape::Arc { start, mid, end } => {
                m(start);
                m(mid);
                m(end);
            }
            GraphicShape::Circle { center, end } => {
                m(center);
                m(end);
            }
            GraphicShape::Poly { points } => points.iter_mut().for_each(m),
        }
    }
}

impl FpGraphic {
    /// Board-space outline for this drawing of `fp`, and whether it closes.
    pub fn board_points(&self, fp: &Footprint) -> (Vec<[f64; 2]>, bool) {
        let (pts, closed) = self.shape.local_points();
        (
            pts.into_iter()
                .map(|p| transform::local_to_board(fp.position, fp.rotation_deg, p))
                .collect(),
            closed,
        )
    }
}

impl Footprint {
    /// Recompute every pad's board-space transform (SPEC 9.2).
    pub fn recompute_pads(&mut self) {
        transform::recompute_footprint_pads(self);
    }

    /// Mirror the footprint's pads and drawings to the other side of the
    /// board: local X is negated, local angles are negated and layers swap
    /// sides. This is how a `FootprintMoved` that changes `layer` between
    /// F.Cu and B.Cu is applied.
    pub fn mirror_pads_to_other_side(&mut self) {
        for pad in &mut self.pads {
            pad.local_position[0] = -pad.local_position[0];
            pad.local_rotation_deg = transform::normalize_deg(-pad.local_rotation_deg);
            for l in &mut pad.layers {
                *l = l.flip_side();
            }
        }
        for g in &mut self.graphics {
            g.shape.mirror_x();
            g.layer = g.layer.flip_side();
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BoardSnapshot {
    pub board_name: String,
    pub outline: Vec<[f64; 2]>, // Closed polygon from Edge.Cuts
    pub nets: BTreeMap<NetId, String>,
    pub footprints: BTreeMap<String, Footprint>,
    pub segments: BTreeMap<ItemId, TrackSegment>,
    pub vias: BTreeMap<ItemId, Via>,
    /// Copper zones and keep-outs (an amendment to SPEC 4.2; absent in
    /// older snapshots).
    #[serde(default)]
    pub zones: BTreeMap<ItemId, Zone>,
}

impl BoardSnapshot {
    pub fn net_name(&self, id: NetId) -> Option<&str> {
        self.nets.get(&id).map(String::as_str)
    }

    pub fn net_id(&self, name: &str) -> Option<NetId> {
        self.nets
            .iter()
            .find(|(_, n)| n.as_str() == name)
            .map(|(id, _)| *id)
    }

    pub fn pads(&self) -> impl Iterator<Item = &Pad> {
        self.footprints.values().flat_map(|f| f.pads.iter())
    }

    /// Bounding box `(min, max)` of the outline, or of all copper items when
    /// the board has no outline. `None` for an empty board.
    pub fn bounds(&self) -> Option<([f64; 2], [f64; 2])> {
        let mut b = Bounds::default();
        if !self.outline.is_empty() {
            for p in &self.outline {
                b.add(*p);
            }
        } else {
            for pad in self.pads() {
                let (lo, hi) = pad.bounds();
                b.add(lo);
                b.add(hi);
            }
            for s in self.segments.values() {
                b.add(s.start);
                b.add(s.end);
            }
            for v in self.vias.values() {
                b.add(v.position);
            }
        }
        b.get()
    }
}

#[derive(Default)]
struct Bounds(Option<([f64; 2], [f64; 2])>);

impl Bounds {
    fn add(&mut self, p: [f64; 2]) {
        self.0 = Some(match self.0 {
            None => (p, p),
            Some((lo, hi)) => (
                [lo[0].min(p[0]), lo[1].min(p[1])],
                [hi[0].max(p[0]), hi[1].max(p[1])],
            ),
        });
    }
    fn get(&self) -> Option<([f64; 2], [f64; 2])> {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layer_names_round_trip() {
        for name in [
            "F.Cu", "In1.Cu", "In4.Cu", "B.Cu", "F.SilkS", "B.Fab", "Edge.Cuts", "F.Mask",
            "B.Paste", "F.CrtYd", "User.3",
        ] {
            let l = LayerId::from_kicad_name(name).unwrap();
            assert_eq!(l.kicad_name(), Some(name));
        }
        assert_eq!(
            LayerId::from_kicad_name("F.Silkscreen"),
            Some(LayerId::FSilkS)
        );
        assert_eq!(LayerId::from_kicad_name("*.Cu"), None);
    }

    #[test]
    fn flip_side_is_an_involution() {
        for name in ["F.Cu", "B.Mask", "F.Paste", "B.CrtYd", "In2.Cu", "Edge.Cuts"] {
            let l = LayerId::from_kicad_name(name).unwrap();
            assert_eq!(l.flip_side().flip_side(), l);
        }
        assert_eq!(
            LayerId::from_kicad_name("F.Mask").unwrap().flip_side(),
            LayerId::from_kicad_name("B.Mask").unwrap()
        );
    }
}
