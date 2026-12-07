//! After a move: plane nets' copper left behind is cleared, moved pads are
//! fanned out to their planes, plane-less power nets are rerouted, and the
//! pours are refilled first.

use pcb_core::ids::fnv1a64;
use pcb_core::{
    compute_ratsnest, BoardEvent, BoardHistory, BoardSnapshot, EventSource, Footprint, LayerId, NetId, Pad, PadShape,
    TrackSegment, Via, Zone,
};
use pcb_router::{RouteConfig, RouteSession};

const GND: NetId = 1;
const SIG: NetId = 2;
const P5V: NetId = 3;

fn part(r: &str, at: [f64; 2], pads: &[(&str, NetId, [f64; 2])]) -> Footprint {
    let mut f = Footprint {
        reference: r.into(),
        kicad_uuid: None,
        value: String::new(),
        position: at,
        rotation_deg: 0.0,
        layer: LayerId::FCu,
        pads: pads
            .iter()
            .map(|(n, net, local)| Pad {
                id: fnv1a64(&format!("{r}.{n}")),
                footprint_ref: r.into(),
                pad_number: (*n).into(),
                net_id: *net,
                local_position: *local,
                local_rotation_deg: 0.0,
                position: [0.0, 0.0],
                size_mm: [0.6, 0.6],
                rotation_deg: 0.0,
                shape: PadShape::Rect,
                layers: vec![LayerId::FCu],
                pin_function: String::new(),
            })
            .collect(),
        graphics: vec![],
        locked: false,
        group: None,
    };
    f.recompute_pads();
    f
}

fn via(id: &str, at: [f64; 2]) -> Via {
    Via {
        id: fnv1a64(id),
        kicad_uuid: None,
        net_id: GND,
        position: at,
        diameter_mm: 0.6,
        drill_mm: 0.3,
        start_layer: LayerId::FCu,
        end_layer: LayerId::BCu,
        locked: false,
    }
}

/// U1's GND pad fans out to the GND plane on In1.Cu (a stub and a via);
/// a stitching via sits elsewhere. SIG and +5V go to R1, unrouted.
fn board() -> BoardSnapshot {
    let mut b = BoardSnapshot::default();
    let outline = vec![[0.0, 0.0], [40.0, 0.0], [40.0, 30.0], [0.0, 30.0]];
    b.outline = outline.clone();
    b.nets.insert(GND, "GND".into());
    b.nets.insert(SIG, "SIG".into());
    b.nets.insert(P5V, "+5V".into());
    for f in [
        part("U1", [10.0, 15.0], &[("1", GND, [-1.0, 0.0]), ("2", SIG, [0.0, 0.0]), ("3", P5V, [1.0, 0.0])]),
        part("R1", [30.0, 15.0], &[("1", SIG, [0.0, 0.0]), ("2", P5V, [0.0, 1.5])]),
        part("C1", [30.0, 5.0], &[("1", GND, [0.0, 0.0])]),
    ] {
        b.footprints.insert(f.reference.clone(), f);
    }
    let stub = TrackSegment {
        id: fnv1a64("stub"),
        kicad_uuid: None,
        net_id: GND,
        layer: LayerId::FCu,
        start: [9.0, 15.0],
        end: [9.0, 16.5],
        width_mm: 0.2,
        locked: false,
    };
    b.segments.insert(stub.id, stub);
    for v in [via("fanout", [9.0, 16.5]), via("stitch", [20.0, 25.0]), via("c1", [30.0, 6.2])] {
        b.vias.insert(v.id, v);
    }
    let c1_stub = TrackSegment {
        id: fnv1a64("c1stub"),
        kicad_uuid: None,
        net_id: GND,
        layer: LayerId::FCu,
        start: [30.0, 5.0],
        end: [30.0, 6.2],
        width_mm: 0.2,
        locked: false,
    };
    b.segments.insert(c1_stub.id, c1_stub);
    let plane = Zone {
        id: fnv1a64("plane"),
        kicad_uuid: None,
        net_id: GND,
        name: String::new(),
        layer: LayerId::In1Cu,
        outline: outline.clone(),
        filled: vec![outline],
        keepout: None,
    };
    b.zones.insert(plane.id, plane);
    b
}

#[test]
fn a_move_clears_the_old_fanout_and_makes_a_new_one() {
    let mut h = BoardHistory::new();
    h.publish(EventSource::DemoGenerator, BoardEvent::BoardLoaded(board()), 0);
    let old = h.head().board.footprints["U1"].pads.clone();
    h.publish(
        EventSource::EmbeddedRouter,
        BoardEvent::FootprintMoved { reference: "U1".into(), x_mm: 12.0, y_mm: 8.0, rotation_deg: 0.0, layer: LayerId::FCu },
        0,
    );
    let cfg = RouteConfig {
        nets: Some(vec![SIG]),
        keep_valid_copper: true,
        excluded_layers: vec![LayerId::In1Cu],
        vacated_pads: old,
        refill_zones_first: true,
        ..RouteConfig::default()
    };
    let mut session = RouteSession::new(&h.head().board.clone(), cfg);
    let mut events = Vec::new();
    while !session.is_finished() {
        session.advance(0, &mut |e: BoardEvent| events.push(e));
    }
    let refill = events.iter().position(|e| matches!(e, BoardEvent::ZonesRefilled { .. })).expect("refilled first");
    let first_add = events.iter().position(|e| matches!(e, BoardEvent::SegmentAdded(_))).unwrap();
    assert!(refill < first_add, "the pours are refilled before routing");
    for e in events {
        h.publish(EventSource::EmbeddedRouter, e, 0);
    }
    let b = &h.head().board;

    // The old stub and its via are gone; other GND copper stays.
    assert!(!b.segments.contains_key(&fnv1a64("stub")));
    assert!(!b.vias.contains_key(&fnv1a64("fanout")));
    for kept in ["stitch", "c1"] {
        assert!(b.vias.contains_key(&fnv1a64(kept)), "{kept} via kept");
    }
    assert!(b.segments.contains_key(&fnv1a64("c1stub")));

    // The moved GND pad has a new via nearby, reached on its own layer.
    let pad = b.footprints["U1"].pads.iter().find(|p| p.net_id == GND).unwrap().clone();
    let new_vias: Vec<&Via> = b.vias.values().filter(|v| v.net_id == GND && !["stitch", "c1"].iter().any(|k| fnv1a64(k) == v.id)).collect();
    assert_eq!(new_vias.len(), 1, "one new GND via");
    assert!(pcb_core::geometry::dist(new_vias[0].position, pad.position) <= 2.5);
    assert!(b.segments.values().filter(|s| s.net_id == GND).all(|s| s.layer == LayerId::FCu), "fan-out stays on F.Cu");
    let copper = pcb_router::prune::NetCopper::of(b, GND);
    let (pg, _, vg) = copper.split_groups();
    let i = copper.pads.iter().position(|p| p.id == pad.id).unwrap();
    assert!(vg.contains(&pg[i]), "the GND pad reaches a via");

    // SIG (asked for) and +5V (a power net with no plane) are routed.
    let rn = compute_ratsnest(b);
    for net in [SIG, P5V] {
        assert!(rn.get(&net).is_none_or(|w| w.is_empty()), "{} still open", b.net_name(net).unwrap());
    }
}

#[test]
fn without_a_move_power_nets_and_pours_are_left_alone() {
    let b = board();
    let cfg = RouteConfig { nets: Some(vec![SIG]), keep_valid_copper: true, ..RouteConfig::default() };
    let mut session = RouteSession::new(&b, cfg);
    let mut events = Vec::new();
    while !session.is_finished() {
        session.advance(0, &mut |e: BoardEvent| events.push(e));
    }
    assert!(!events.iter().any(|e| matches!(e, BoardEvent::ZonesRefilled { .. } | BoardEvent::ViaRemoved { .. })));
    assert!(!events.iter().any(|e| matches!(e, BoardEvent::SegmentAdded(s) if s.net_id != SIG)));
}
