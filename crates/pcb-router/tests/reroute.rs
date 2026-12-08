//! SPEC 11.6–11.9: net classes, locks, keeping valid copper, DRC reports.

use std::collections::BTreeSet;

use pcb_core::{compute_ratsnest, BoardEvent, BoardHistory, DemoBoardGenerator, EventSource, NetClass, NetId};
use pcb_router::{drc, RouteConfig, RouteSession};

fn run(board: &pcb_core::BoardSnapshot, cfg: RouteConfig) -> Vec<BoardEvent> {
    let mut session = RouteSession::new(board, cfg);
    let mut events = Vec::new();
    while !session.is_finished() {
        session.advance(0, &mut |e: BoardEvent| events.push(e));
    }
    events
}

fn routed_history(cfg: RouteConfig) -> BoardHistory {
    let mut h = BoardHistory::new();
    h.publish(EventSource::DemoGenerator, BoardEvent::BoardLoaded(DemoBoardGenerator::new().board()), 0);
    for e in run(&h.head().board.clone(), cfg) {
        h.publish(EventSource::EmbeddedRouter, e, 0);
    }
    h
}

#[test]
fn net_classes_set_track_width_and_the_report_is_clean() {
    let class = NetClass {
        name: "Wide".into(),
        pattern: "P1, XIN".into(),
        trace_width_mm: 0.3,
        clearance_mm: 0.2,
        via_diameter_mm: 0.7,
        via_drill_mm: 0.35,
        diff_pair_gap_mm: None,
    };
    let cfg = RouteConfig { net_classes: vec![class.clone()], ..RouteConfig::default() };
    let h = routed_history(cfg.clone());
    let b = &h.head().board;
    let wide: BTreeSet<NetId> = ["P1", "XIN"].iter().filter_map(|n| b.net_id(n)).collect();
    assert_eq!(wide.len(), 2);
    let mut seen = 0;
    for s in b.segments.values() {
        let want = if wide.contains(&s.net_id) { 0.3 } else { 0.2 };
        assert_eq!(s.width_mm, want, "net {}", b.net_name(s.net_id).unwrap_or(""));
        seen += usize::from(wide.contains(&s.net_id));
    }
    assert!(seen > 0);
    // No violations (decoupling warnings on the demo board don't count).
    let markers = drc::check_board(b, &cfg);
    assert_eq!(drc::violations(&markers), 0, "{markers:?}");
    // The run reported its DRC just before StageCompleted.
    assert!(h.head().meta.drc.as_ref().is_some_and(|(_, m)| drc::violations(m) == 0));
}

#[test]
fn a_move_reroutes_only_what_broke_and_keeps_locked_copper() {
    let mut h = routed_history(RouteConfig::default());
    let board = h.head().board.clone();
    // The part with the most routed signal nets.
    let fp = board
        .footprints
        .values()
        .max_by_key(|f| f.pads.iter().filter(|p| board.segments.values().any(|s| s.net_id == p.net_id)).count())
        .unwrap()
        .clone();
    let nets: BTreeSet<NetId> = fp
        .pads
        .iter()
        .map(|p| p.net_id)
        .filter(|n| *n != 0 && !pcb_core::is_power_net_name(board.net_name(*n).unwrap_or("")))
        .collect();
    // Lock one segment of one of its nets, away from the part.
    let locked = board
        .segments
        .values()
        .filter(|s| nets.contains(&s.net_id))
        .max_by(|a, b| {
            let d = |s: &pcb_core::TrackSegment| pcb_core::geometry::dist(s.start, fp.position);
            d(a).total_cmp(&d(b))
        })
        .unwrap()
        .id;
    h.publish(
        EventSource::KiCad10Ipc,
        BoardEvent::ItemsLocked { segments: vec![locked], vias: vec![], footprints: vec![], locked: true },
        0,
    );
    let before: BTreeSet<_> = h.head().board.segments.keys().copied().collect();
    h.publish(
        EventSource::ClaudeCode,
        BoardEvent::FootprintMoved {
            reference: fp.reference.clone(),
            x_mm: fp.position[0] + 1.0,
            y_mm: fp.position[1],
            rotation_deg: fp.rotation_deg,
            layer: fp.layer,
        },
        0,
    );
    let cfg = RouteConfig {
        stage_id: "after-move".into(),
        nets: Some(nets.iter().copied().collect()),
        keep_valid_copper: true,
        ..RouteConfig::default()
    };
    let events = run(&h.head().board.clone(), cfg);
    assert!(!events.iter().any(|e| matches!(e, BoardEvent::NetRippedUp { .. })), "no whole-net rip-up");
    assert!(events.iter().any(|e| matches!(e, BoardEvent::SegmentRemoved { .. })), "broken copper removed");
    let n = events.len();
    assert!(matches!(events[n - 2], BoardEvent::DrcReported { .. }));
    for e in events {
        h.publish(EventSource::EmbeddedRouter, e, 0);
    }
    let b = &h.head().board;
    assert!(b.segments[&locked].locked, "locked segment kept");
    let kept = before.iter().filter(|id| b.segments.get(id).is_some_and(|s| nets.contains(&s.net_id))).count();
    assert!(kept > 1, "some of the moved part's copper was kept");
    let rn = compute_ratsnest(b);
    for net in &nets {
        assert!(rn.get(net).is_none_or(|w| w.is_empty()), "{} not joined", b.net_name(*net).unwrap_or(""));
    }
}

#[test]
fn without_keep_a_rip_up_still_spares_locked_copper() {
    let mut h = routed_history(RouteConfig::default());
    let b = h.head().board.clone();
    let s = b.segments.values().next().unwrap().clone();
    h.publish(
        EventSource::KiCad10Ipc,
        BoardEvent::ItemsLocked { segments: vec![s.id], vias: vec![], footprints: vec![], locked: true },
        0,
    );
    let cfg = RouteConfig { stage_id: "again".into(), nets: Some(vec![s.net_id]), ..RouteConfig::default() };
    for e in run(&h.head().board.clone(), cfg) {
        h.publish(EventSource::EmbeddedRouter, e, 0);
    }
    let b = &h.head().board;
    assert!(b.segments.contains_key(&s.id));
    assert!(compute_ratsnest(b).get(&s.net_id).is_none_or(|w| w.is_empty()));
}
