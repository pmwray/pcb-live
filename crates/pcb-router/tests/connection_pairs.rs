//! SPEC 12.1 (route one connection), 12.2 (differential pairs) and 12.7
//! (plane connection markers).

use pcb_core::{
    compute_ratsnest, ids::fnv1a64, BoardEvent, BoardHistory, BoardSnapshot, Connection, DrcKind, EventSource, Footprint, LayerId,
    NetClass, Pad, PadShape,
};
use pcb_router::{drc, RouteConfig, RouteSession};

fn pad(fp: &str, num: &str, net: u32, at: [f64; 2]) -> Pad {
    Pad {
        id: fnv1a64(&format!("{fp}.{num}")),
        footprint_ref: fp.into(),
        pad_number: num.into(),
        net_id: net,
        local_position: at,
        local_rotation_deg: 0.0,
        position: at,
        size_mm: [0.5, 0.5],
        rotation_deg: 0.0,
        shape: PadShape::Rect,
        layers: vec![LayerId::FCu],
        pin_function: String::new(),
    }
}

fn part(r: &str, pads: Vec<Pad>) -> Footprint {
    let mut f = Footprint {
        reference: r.into(),
        kicad_uuid: None,
        value: String::new(),
        position: [0.0, 0.0],
        rotation_deg: 0.0,
        layer: LayerId::FCu,
        pads,
        graphics: vec![],
        locked: false,
        group: None,
    };
    f.recompute_pads();
    f
}

/// J1 and J2 joined by a USB pair (nets 1/2) and a three-pad SIG net (3).
fn board() -> BoardSnapshot {
    let mut b = BoardSnapshot { outline: vec![[-5.0, -5.0], [25.0, -5.0], [25.0, 12.0], [-5.0, 12.0]], ..Default::default() };
    for (id, n) in [(1, "/USB_DP"), (2, "/USB_DM"), (3, "/SIG")] {
        b.nets.insert(id, n.into());
    }
    let j1 = part("J1", vec![pad("J1", "1", 1, [0.0, 0.0]), pad("J1", "2", 2, [0.0, 1.0]), pad("J1", "3", 3, [0.0, 6.0])]);
    let j2 = part("J2", vec![pad("J2", "1", 1, [18.0, 2.0]), pad("J2", "2", 2, [18.0, 3.0]), pad("J2", "3", 3, [18.0, 8.0])]);
    let tp = part("TP1", vec![pad("TP1", "1", 3, [9.0, 10.0])]);
    for f in [j1, j2, tp] {
        b.footprints.insert(f.reference.clone(), f);
    }
    b
}

fn route(board: &BoardSnapshot, cfg: RouteConfig) -> (BoardSnapshot, Vec<BoardEvent>) {
    let mut h = BoardHistory::new();
    h.publish(EventSource::DemoGenerator, BoardEvent::BoardLoaded(board.clone()), 0);
    let mut session = RouteSession::new(board, cfg);
    let mut events = Vec::new();
    while !session.is_finished() {
        session.advance(0, &mut |e: BoardEvent| events.push(e));
    }
    for e in &events {
        h.publish(EventSource::EmbeddedRouter, e.clone(), 0);
    }
    (h.head().board.clone(), events)
}

fn usb_class() -> NetClass {
    NetClass {
        name: "USB".into(),
        pattern: "*USB_D*".into(),
        trace_width_mm: 0.2,
        clearance_mm: 0.2,
        via_diameter_mm: 0.6,
        via_drill_mm: 0.3,
        diff_pair_gap_mm: Some(0.2),
    }
}

#[test]
fn one_connection_routes_only_that_airwire() {
    let b = board();
    let cfg = RouteConfig {
        connection: Some(Connection { net_name: "/SIG".into(), from: [0.0, 6.0], to: [9.0, 10.0] }),
        ..RouteConfig::default()
    };
    let (after, _) = route(&b, cfg);
    assert!(!after.segments.is_empty());
    assert!(after.segments.values().all(|s| s.net_id == 3), "only /SIG is routed");
    // J1.3 and TP1 are joined; J2.3 still has its airwire.
    let rats = compute_ratsnest(&after);
    let sig = rats.get(&3).expect("one airwire left on /SIG");
    assert_eq!(sig.len(), 1);
    assert!(rats.contains_key(&1) && rats.contains_key(&2));
}

#[test]
fn a_diff_pair_routes_coupled_at_its_gap() {
    let b = board();
    let cfg = RouteConfig { net_classes: vec![usb_class()], nets: Some(vec![1, 2]), ..RouteConfig::default() };
    let (after, events) = route(&b, cfg.clone());
    let uncoupled: Vec<_> =
        events.iter().filter(|e| matches!(e, BoardEvent::AnnotationAdded { text, .. } if text.contains("uncoupled"))).collect();
    assert!(uncoupled.is_empty(), "{uncoupled:?}");
    let rats = compute_ratsnest(&after);
    assert!(!rats.contains_key(&1) && !rats.contains_key(&2), "{rats:?}");
    // Somewhere the two nets run side by side, centre lines w + gap apart.
    let (p, n): (Vec<_>, Vec<_>) = after.segments.values().partition(|s| s.net_id == 1);
    let coupled = p.iter().any(|a| {
        n.iter().any(|c| {
            let la = pcb_core::geometry::dist(a.start, a.end);
            let lc = pcb_core::geometry::dist(c.start, c.end);
            la > 2.0 && lc > 2.0 && {
                let mid = [(c.start[0] + c.end[0]) / 2.0, (c.start[1] + c.end[1]) / 2.0];
                (pcb_core::geometry::point_segment_distance(mid, a.start, a.end) - 0.4).abs() < 0.02
            }
        })
    });
    assert!(coupled, "no parallel run at 0.4 mm: {p:?} {n:?}");
    let markers = drc::check_board(&after, &cfg);
    assert!(markers.is_empty(), "{markers:?}");
}

#[test]
fn a_pad_cut_off_from_its_plane_is_reported() {
    let mut b = board();
    b.nets.insert(4, "GND".into());
    // A GND pour on the right half with a GND pad in it and one far away.
    let gnd = part("G1", vec![pad("G1", "1", 4, [20.0, 10.0]), pad("G1", "2", 4, [-3.0, 10.0])]);
    b.footprints.insert(gnd.reference.clone(), gnd);
    let fill = vec![[15.0, 9.0], [24.0, 9.0], [24.0, 11.5], [15.0, 11.5]];
    let z = pcb_core::Zone {
        id: fnv1a64("gnd"),
        kicad_uuid: None,
        net_id: 4,
        name: String::new(),
        layer: LayerId::FCu,
        outline: fill.clone(),
        filled: vec![fill],
        keepout: None,
    };
    b.zones.insert(z.id, z);
    let markers = drc::check_board(&b, &RouteConfig::default());
    let un: Vec<_> = markers.iter().filter(|m| m.kind == DrcKind::Unconnected).collect();
    assert_eq!(un.len(), 1, "{markers:?}");
}
