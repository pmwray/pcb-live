//! Self-contained demo board and a scripted routing run (SPEC 5.2).
//!
//! A 50 × 40 mm two-layer board with a 48-pin QFP (U1), two 12-pin headers
//! (J1, J2), four decoupling caps, a crystal (Y1) and its two load caps.
//! Everything is computed, so the viewer can start with no files at all.

use std::collections::BTreeMap;

use crate::events::{BoardEvent, EventEnvelope, EventSource, Severity};
use crate::ids::{fnv1a64, pad_id};
use crate::model::{BoardSnapshot, Footprint, FpGraphic, GraphicShape, LayerId, NetId, Pad, PadShape, TrackSegment, Via};
use crate::ratsnest::island_counts;
use crate::transform::{self, normalize_deg};

const W: f64 = 50.0;
const H: f64 = 40.0;

/// Builds the demo board and a deterministic routing script for it.
#[derive(Debug, Clone)]
pub struct DemoBoardGenerator {
    /// Spacing of `SearchWavefront` events in the script, in cells (0 = none).
    pub wavefront_cells_per_event: usize,
}

impl Default for DemoBoardGenerator {
    fn default() -> Self {
        Self {
            wavefront_cells_per_event: 40,
        }
    }
}

struct Nets {
    by_name: BTreeMap<String, NetId>,
}

impl Nets {
    fn id(&mut self, name: &str) -> NetId {
        if name.is_empty() {
            return 0;
        }
        let next = self.by_name.len() as NetId + 1;
        *self.by_name.entry(name.to_string()).or_insert(next)
    }
}

struct PadSpec {
    number: String,
    at: [f64; 2],
    rot: f64,
    size: [f64; 2],
    shape: PadShape,
    tht: bool,
    net: String,
}

/// A fab body outline and a courtyard around the pads, in the footprint's
/// frame, the way library footprints draw them.
fn outlines(pads: &[Pad]) -> Vec<FpGraphic> {
    let (mut lo, mut hi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
    for p in pads {
        let r = transform::rotated_half_extents(p.size_mm, p.local_rotation_deg);
        for k in 0..2 {
            lo[k] = lo[k].min(p.local_position[k] - r[k]);
            hi[k] = hi[k].max(p.local_position[k] + r[k]);
        }
    }
    if !lo[0].is_finite() {
        return Vec::new();
    }
    let rect = |grow: f64| GraphicShape::Rect { start: [lo[0] - grow, lo[1] - grow], end: [hi[0] + grow, hi[1] + grow] };
    vec![
        FpGraphic { layer: LayerId::FFab, shape: rect(0.1), width_mm: 0.1, filled: false },
        FpGraphic { layer: LayerId::from_kicad_name("F.CrtYd").unwrap(), shape: rect(0.5), width_mm: 0.05, filled: false },
    ]
}

fn footprint(
    reference: &str,
    value: &str,
    at: [f64; 2],
    rot: f64,
    pads: Vec<PadSpec>,
    nets: &mut Nets,
) -> Footprint {
    let uuid = format!("demo-{reference}");
    let pads = pads
        .into_iter()
        .enumerate()
        .map(|(i, p)| Pad {
            id: pad_id(&uuid, i, &p.number),
            footprint_ref: reference.to_string(),
            net_id: nets.id(&p.net),
            pad_number: p.number,
            local_position: p.at,
            local_rotation_deg: normalize_deg(p.rot),
            position: [0.0; 2],
            size_mm: p.size,
            rotation_deg: 0.0,
            shape: p.shape,
            layers: if p.tht {
                vec![
                    LayerId::FCu,
                    LayerId::BCu,
                    LayerId::from_kicad_name("F.Mask").unwrap(),
                    LayerId::from_kicad_name("B.Mask").unwrap(),
                ]
            } else {
                vec![
                    LayerId::FCu,
                    LayerId::from_kicad_name("F.Mask").unwrap(),
                    LayerId::from_kicad_name("F.Paste").unwrap(),
                ]
            },
            pin_function: String::new(),
        })
        .collect::<Vec<_>>();
    let graphics = outlines(&pads);
    let mut fp = Footprint {
        reference: reference.to_string(),
        kicad_uuid: Some(uuid),
        value: value.to_string(),
        position: at,
        rotation_deg: rot,
        layer: LayerId::FCu,
        pads,
        graphics,
        locked: false,
        group: None,
    };
    fp.recompute_pads();
    fp
}

/// Net of QFP pin `n` (1–48, counter-clockwise from the top of the left side).
fn qfp_net(n: usize) -> String {
    match n {
        1 | 13 | 36 | 37 => "+3V3".into(),
        12 | 24 | 25 | 48 => "GND".into(),
        2..=11 => format!("P{}", n - 2),       // left side -> J1
        26..=35 => format!("P{}", 45 - n),     // right side, bottom up -> J2
        17 => "XIN".into(),
        18 => "XOUT".into(),
        _ => String::new(),
    }
}

fn two_pad(net1: &str, net2: &str, pitch: f64, size: [f64; 2]) -> Vec<PadSpec> {
    let (n1, n2) = (net1.to_string(), net2.to_string());
    vec![
        PadSpec { number: "1".into(), at: [-pitch / 2.0, 0.0], rot: 0.0, size, shape: PadShape::RoundRect, tht: false, net: n1 },
        PadSpec { number: "2".into(), at: [pitch / 2.0, 0.0], rot: 0.0, size, shape: PadShape::RoundRect, tht: false, net: n2 },
    ]
}

impl DemoBoardGenerator {
    pub fn new() -> Self {
        Self::default()
    }

    /// The demo board, unrouted.
    pub fn board(&self) -> BoardSnapshot {
        let mut nets = Nets {
            by_name: BTreeMap::new(),
        };
        let mut footprints = BTreeMap::new();

        // U1: LQFP-48, 7 × 7 mm body, 0.5 mm pitch, pad rows 4.25 mm out.
        let mut qfp = Vec::new();
        let names: Vec<String> = (1..=48).map(qfp_net).collect();
        for n in 1..=48usize {
            let k = ((n - 1) % 12) as f64;
            let off = -2.75 + 0.5 * k;
            let (at, rot) = match (n - 1) / 12 {
                0 => ([-4.25, off], 0.0),  // left, top to bottom
                1 => ([off, 4.25], 90.0),  // bottom, left to right
                2 => ([4.25, -off], 0.0),  // right, bottom to top
                _ => ([-off, -4.25], 90.0), // top, right to left
            };
            qfp.push(PadSpec {
                number: n.to_string(),
                at,
                rot,
                size: [1.5, 0.3],
                shape: PadShape::RoundRect,
                tht: false,
                net: names[n - 1].clone(),
            });
        }
        let u1 = footprint("U1", "MCU-LQFP48", [25.0, 20.0], 0.0, qfp, &mut nets);
        footprints.insert(u1.reference.clone(), u1);

        // J1, J2: 1×12 headers, 2.54 mm pitch, pin 1 at the top.
        for (r, x, offset) in [("J1", 4.0, 0usize), ("J2", 46.0, 10usize)] {
            let pins = (1..=12usize)
                .map(|i| {
                    let net = match i {
                        1 => "+3V3".to_string(),
                        12 => "GND".to_string(),
                        _ => format!("P{}", offset + i - 2),
                    };
                    PadSpec {
                        number: i.to_string(),
                        at: [0.0, -13.97 + 2.54 * (i as f64 - 1.0)],
                        rot: 0.0,
                        size: [1.7, 1.7],
                        shape: if i == 1 { PadShape::Rect } else { PadShape::Circle },
                        tht: true,
                        net,
                    }
                })
                .collect();
            let fp = footprint(r, "Conn_01x12", [x, 20.0], 0.0, pins, &mut nets);
            footprints.insert(fp.reference.clone(), fp);
        }

        // Decoupling caps, one per QFP side, 0402.
        for (r, at, rot) in [
            ("C1", [18.5, 14.0], 90.0),
            ("C2", [31.5, 26.0], 90.0),
            ("C3", [19.0, 27.5], 0.0),
            ("C4", [31.0, 12.5], 0.0),
        ] {
            let fp = footprint(r, "100nF", at, rot, two_pad("+3V3", "GND", 1.0, [0.6, 0.6]), &mut nets);
            footprints.insert(fp.reference.clone(), fp);
        }

        // Crystal and load caps.
        let y1 = footprint("Y1", "12MHz", [25.5, 31.0], 0.0, two_pad("XIN", "XOUT", 2.4, [1.4, 1.2]), &mut nets);
        footprints.insert(y1.reference.clone(), y1);
        for (r, at, net) in [("C5", [22.0, 34.0], "XIN"), ("C6", [29.0, 34.0], "XOUT")] {
            let fp = footprint(r, "18pF", at, 90.0, two_pad(net, "GND", 1.0, [0.6, 0.6]), &mut nets);
            footprints.insert(fp.reference.clone(), fp);
        }

        let mut net_map: BTreeMap<NetId, String> = nets
            .by_name
            .into_iter()
            .map(|(name, id)| (id, name))
            .collect();
        net_map.insert(0, String::new());
        BoardSnapshot {
            board_name: "pcb-live demo".to_string(),
            outline: vec![[0.0, 0.0], [W, 0.0], [W, H], [0.0, H]],
            nets: net_map,
            footprints,
            segments: BTreeMap::new(),
            vias: BTreeMap::new(),
            zones: BTreeMap::new(),
        }
    }

    /// A scripted routing run over [`Self::board`]: one stage, and per
    /// signal net a rip-up, a few wavefront frames, then a dog-leg route
    /// (with a via to B.Cu for every third net), then the stage result.
    /// Plane nets (GND, +3V3) are left as airwires.
    pub fn routing_script(&self) -> Vec<BoardEvent> {
        let board = self.board();
        let mut ev = vec![BoardEvent::StageStarted {
            stage_id: "demo-route".into(),
            label: "Demo routing pass".into(),
            metadata: serde_json::json!({ "router": "demo", "grid_mm": 0.1 }),
        }];
        let mut routed = board.clone();
        let mut k = 0usize;
        for (net_id, name) in &board.nets {
            if *net_id == 0 || name == "GND" || name == "+3V3" {
                continue;
            }
            let pads: Vec<&Pad> = board.pads().filter(|p| p.net_id == *net_id).collect();
            if pads.len() < 2 {
                continue;
            }
            ev.push(BoardEvent::NetRippedUp {
                net_id: *net_id,
                net_name: name.clone(),
            });
            for w in pads.windows(2) {
                let (a, b) = (w[0].position, w[1].position);
                let mid_x = (a[0] + b[0]) / 2.0;
                let path = [a, [mid_x, a[1]], [mid_x, b[1]], b];
                if self.wavefront_cells_per_event > 0 {
                    let cells: Vec<[f32; 2]> = (0..self.wavefront_cells_per_event)
                        .map(|i| {
                            let t = i as f64 / self.wavefront_cells_per_event as f64;
                            [
                                (a[0] + (b[0] - a[0]) * t) as f32,
                                (a[1] + (b[1] - a[1]) * t + ((i % 5) as f64 - 2.0) * 0.2) as f32,
                            ]
                        })
                        .collect();
                    ev.push(BoardEvent::SearchWavefront {
                        net_id: *net_id,
                        layer: LayerId::FCu,
                        explored_cells: cells,
                        active_path: path.iter().map(|p| [p[0] as f32, p[1] as f32]).collect(),
                    });
                }
                let use_via = k % 3 == 2;
                for (i, s) in path.windows(2).enumerate() {
                    let layer = if use_via && i == 1 { LayerId::BCu } else { LayerId::FCu };
                    let seg = TrackSegment {
                        id: fnv1a64(&format!("demo-seg:{net_id}:{k}:{i}")),
                        kicad_uuid: None,
                        net_id: *net_id,
                        layer,
                        start: s[0],
                        end: s[1],
                        width_mm: 0.25,
                        locked: false,
                    };
                    routed.segments.insert(seg.id, seg.clone());
                    ev.push(BoardEvent::SegmentAdded(seg));
                }
                if use_via {
                    for (j, p) in [path[1], path[2]].into_iter().enumerate() {
                        let via = Via {
                            id: fnv1a64(&format!("demo-via:{net_id}:{k}:{j}")),
                            kicad_uuid: None,
                            net_id: *net_id,
                            position: p,
                            diameter_mm: 0.6,
                            drill_mm: 0.3,
                            start_layer: LayerId::FCu,
                            end_layer: LayerId::BCu,
                            locked: false,
                        };
                        routed.vias.insert(via.id, via.clone());
                        ev.push(BoardEvent::ViaPlaced(via));
                    }
                }
                k += 1;
            }
        }
        let counts = island_counts(&routed);
        let unrouted = counts.values().filter(|c| **c > 1).count();
        ev.push(BoardEvent::AnnotationAdded {
            id: "demo-planes".into(),
            x_mm: 25.0,
            y_mm: 2.0,
            text: "GND and +3V3 are left to the planes".into(),
            severity: Severity::Info,
        });
        ev.push(BoardEvent::StageCompleted {
            stage_id: "demo-route".into(),
            routed_nets: counts.len() - unrouted,
            unrouted_nets: unrouted,
            drc_violations: 0,
        });
        ev
    }

    /// `BoardLoaded` followed by the routing script, as envelopes from
    /// `first_seq`, `step_ms` apart.
    pub fn envelopes(&self, first_seq: u64, start_ms: u64, step_ms: u64) -> Vec<EventEnvelope> {
        std::iter::once(BoardEvent::BoardLoaded(self.board()))
            .chain(self.routing_script())
            .enumerate()
            .map(|(i, event)| EventEnvelope {
                seq: first_seq + i as u64,
                timestamp_ms: start_ms + step_ms * i as u64,
                source: EventSource::DemoGenerator,
                event,
            })
            .collect()
    }
}
