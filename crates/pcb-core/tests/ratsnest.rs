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
        locked: false,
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
        locked: false,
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

fn fill(net: u32, layer: LayerId, poly: Vec<[f64; 2]>) -> pcb_core::Zone {
    pcb_core::Zone {
        id: fnv1a64(&format!("zone{net}{layer:?}{poly:?}")),
        kicad_uuid: None,
        net_id: net,
        name: String::new(),
        layer,
        outline: Vec::new(),
        filled: vec![poly],
        keepout: None,
    }
}

fn rect(lo: [f64; 2], hi: [f64; 2]) -> Vec<[f64; 2]> {
    vec![lo, [hi[0], lo[1]], hi, [lo[0], hi[1]]]
}

#[test]
fn a_plane_joins_what_it_reaches() {
    let b0 = DemoBoardGenerator::new().board();
    // A net with two QFP pads (F.Cu SMD) or more.
    let (net, _pads): (u32, Vec<pcb_core::Pad>) = b0
        .nets
        .keys()
        .map(|n| (*n, b0.pads().filter(|p| p.net_id == *n).cloned().collect::<Vec<_>>()))
        .find(|(n, ps)| *n != 0 && ps.len() >= 2 && ps.iter().all(|p| !p.on_layer(LayerId::BCu)))
        .expect("a net of SMD pads");
    let (lo, hi) = b0.bounds().unwrap();
    let whole = rect(lo, hi);
    let open = island_counts(&b0)[&net];
    assert!(open >= 2);

    // A B.Cu plane under SMD pads on F.Cu connects nothing.
    let mut b = b0.clone();
    let z = fill(net, LayerId::BCu, whole.clone());
    b.zones.insert(z.id, z);
    assert_eq!(island_counts(&b)[&net], open);

    // An F.Cu pour over them joins them.
    let mut b = b0.clone();
    let z = fill(net, LayerId::FCu, whole.clone());
    b.zones.insert(z.id, z);
    assert_eq!(island_counts(&b)[&net], 1);
    assert!(compute_net_ratsnest(&b, net).is_empty());

    // A pour of another net joins nothing.
    let mut b = b0.clone();
    let other = b0.nets.keys().copied().find(|n| *n != 0 && *n != net).unwrap();
    let z = fill(other, LayerId::FCu, whole);
    b.zones.insert(z.id, z);
    assert_eq!(island_counts(&b)[&net], open);

}

#[test]
fn a_spoke_touching_pad_edges_connects_without_covering_centres() {
    // P0: one QFP pad and one header pad. Put them on a line 10 mm apart.
    let mut b = DemoBoardGenerator::new().board();
    let p0 = b.net_id("P0").unwrap();
    let mut halves = Vec::new();
    for fp in b.footprints.values_mut() {
        for p in fp.pads.iter_mut().filter(|p| p.net_id == p0) {
            p.position = if halves.is_empty() { [10.0, 10.0] } else { [20.0, 10.0] };
            let (lo, hi) = p.bounds();
            halves.push((hi[0] - lo[0]) / 2.0);
        }
    }
    assert_eq!(halves.len(), 2);
    let band = |x0: f64, x1: f64| vec![[x0, 9.95], [x1, 9.95], [x1, 10.05], [x0, 10.05]];
    // From just inside pad A's edge to just inside pad B's edge.
    let mut joined = b.clone();
    let z = fill(p0, LayerId::FCu, band(10.0 + halves[0] - 0.01, 20.0 - halves[1] + 0.01));
    joined.zones.insert(z.id, z);
    assert_eq!(island_counts(&joined)[&p0], 1);
    // Stopping 0.1 mm short of pad B: still two islands.
    let mut short = b.clone();
    let z = fill(p0, LayerId::FCu, band(10.0 + halves[0] - 0.01, 20.0 - halves[1] - 0.1));
    short.zones.insert(z.id, z);
    assert_eq!(island_counts(&short)[&p0], 2);
}

#[test]
fn zones_refilled_updates_the_ratsnest_and_seeks_back() {
    let mut b0 = DemoBoardGenerator::new().board();
    let net = b0
        .nets
        .keys()
        .copied()
        .find(|n| {
            let ps: Vec<_> = b0.pads().filter(|p| p.net_id == *n).collect();
            *n != 0 && ps.len() >= 2 && ps.iter().all(|p| !p.on_layer(LayerId::BCu))
        })
        .expect("a net of SMD pads");
    let (lo, hi) = b0.bounds().unwrap();
    // The zone exists but was never filled.
    let mut zone = fill(net, LayerId::FCu, rect(lo, hi));
    zone.filled.clear();
    b0.zones.insert(zone.id, zone.clone());

    let mut h = BoardHistory::new();
    h.publish(EventSource::KiCad10Ipc, BoardEvent::BoardLoaded(b0), 0);
    let loaded = h.state().meta.zones_seq;
    let open = h.ratsnest()[&net].len();
    assert!(open >= 1);

    zone.filled = vec![rect(lo, hi)];
    let env = h.publish(EventSource::KiCad10Ipc, BoardEvent::ZonesRefilled { zones: vec![zone.clone()] }, 1);
    assert_eq!(h.state().meta.zones_seq, Some(env.seq));
    assert_ne!(h.state().meta.zones_seq, loaded);
    assert!(!h.ratsnest().contains_key(&net), "the pour joins the net");
    assert_eq!(h.state().board.zones[&zone.id].filled.len(), 1);

    h.seek(env.seq - 1);
    assert_eq!(h.ratsnest()[&net].len(), open);
    assert!(h.state().board.zones[&zone.id].filled.is_empty());
    assert_eq!(h.state().meta.zones_seq, loaded);
}
