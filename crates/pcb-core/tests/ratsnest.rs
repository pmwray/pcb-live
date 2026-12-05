//! Ratsnest airwires: islands per net and the MST between them.

use pcb_core::history::BoardHistory;
use pcb_core::ids::fnv1a64;
use pcb_core::ratsnest::{compute_net_ratsnest, compute_ratsnest, island_counts};
use pcb_core::{BoardEvent, DemoBoardGenerator, EventSource, LayerId, TrackSegment, Via};

fn seg(id: &str, net: u32, layer: LayerId, a: [f64; 2], b: [f64; 2]) -> TrackSegment {
    TrackSegment {
        id: fnv1a64(id),
        kicad_uuid: None,
        net_id: net,
        layer,
        start: a,
        end: b,
        width_mm: 0.2,
    }
}

#[test]
fn unrouted_demo_has_pads_minus_one_airwires_per_net() {
    let b = DemoBoardGenerator::new().board();
    let rn = compute_ratsnest(&b);
    for (net, wires) in &rn {
        let pads = b.pads().filter(|p| p.net_id == *net).count();
        assert_eq!(wires.len(), pads - 1, "net {}", b.nets[net]);
    }
    // P0 joins one QFP pin to one header pin.
    let p0 = b.net_id("P0").unwrap();
    assert_eq!(rn[&p0].len(), 1);
}

#[test]
fn tracks_and_vias_close_airwires() {
    let mut b = DemoBoardGenerator::new().board();
    let p0 = b.net_id("P0").unwrap();
    // QFP pad (F.Cu only) and header pad (through-hole, F.Cu and B.Cu).
    let qfp = b.footprints["U1"].pads.iter().find(|p| p.net_id == p0).unwrap().position;
    let hdr = b.footprints["J1"].pads.iter().find(|p| p.net_id == p0).unwrap().position;
    let mid = [(qfp[0] + hdr[0]) / 2.0, qfp[1]];

    // Half the route on F.Cu from the QFP: still one airwire.
    let s1 = seg("s1", p0, LayerId::FCu, qfp, mid);
    b.segments.insert(s1.id, s1);
    assert_eq!(compute_net_ratsnest(&b, p0).len(), 1);

    // The other half on B.Cu to the header, with no via at `mid`: the
    // header joins the B.Cu half, but the two halves stay apart.
    let s2 = seg("s2", p0, LayerId::BCu, mid, [hdr[0], mid[1]]);
    let s3 = seg("s3", p0, LayerId::BCu, [hdr[0], mid[1]], hdr);
    b.segments.insert(s2.id, s2);
    b.segments.insert(s3.id, s3);
    assert_eq!(compute_net_ratsnest(&b, p0).len(), 1);
    assert_eq!(island_counts(&b)[&p0], 2);

    // A B.Cu stub into the QFP pad would not connect either (pad is F.Cu only).
    let mut stub_board = b.clone();
    let s4 = seg("s4", p0, LayerId::BCu, mid, qfp);
    stub_board.segments.insert(s4.id, s4);
    assert_eq!(island_counts(&stub_board)[&p0], 2);

    // A via at the layer change joins them.
    let v = Via {
        id: fnv1a64("v"),
        kicad_uuid: None,
        net_id: p0,
        position: mid,
        diameter_mm: 0.6,
        drill_mm: 0.3,
        start_layer: LayerId::FCu,
        end_layer: LayerId::BCu,
    };
    b.vias.insert(v.id, v);
    assert!(compute_net_ratsnest(&b, p0).is_empty());
    assert_eq!(island_counts(&b)[&p0], 1);
}

#[test]
fn airwire_ends_are_nearest_anchors() {
    let b = DemoBoardGenerator::new().board();
    let xin = b.net_id("XIN").unwrap();
    let wires = compute_net_ratsnest(&b, xin);
    // XIN: QFP pin 17, Y1 pad 1, C5 pad 1: two airwires, ends on pad centres.
    assert_eq!(wires.len(), 2);
    let centres: Vec<[f64; 2]> = b.pads().filter(|p| p.net_id == xin).map(|p| p.position).collect();
    for w in &wires {
        assert!(centres.contains(&w.from) && centres.contains(&w.to));
    }
}

#[test]
fn history_ratsnest_follows_events_and_seeks() {
    let gen = DemoBoardGenerator::new();
    let mut h = BoardHistory::new();
    for e in gen.envelopes(1, 0, 5) {
        h.append(e).unwrap();
    }
    let routed = h.ratsnest().clone();
    let gnd = h.state().board.net_id("GND").unwrap();
    let v33 = h.state().board.net_id("+3V3").unwrap();
    let nets: Vec<u32> = routed.keys().copied().collect();
    assert_eq!(nets, {
        let mut v = vec![gnd, v33];
        v.sort();
        v
    });

    h.seek(1);
    let unrouted = h.ratsnest().clone();
    assert_eq!(unrouted, compute_ratsnest(&h.state().board));
    assert!(unrouted.len() > routed.len());

    h.follow_live();
    assert_eq!(h.ratsnest(), &routed);

    // Ripping up a net brings its airwire back.
    let p3 = h.state().board.net_id("P3").unwrap();
    h.publish(
        EventSource::ClaudeCode,
        BoardEvent::NetRippedUp { net_id: p3, net_name: "P3".into() },
        1_000,
    );
    assert_eq!(h.ratsnest()[&p3].len(), 1);
    assert!(h.state().board.segments.values().all(|s| s.net_id != p3));
}
