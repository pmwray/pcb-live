//! Milestone 3 gate: route the demo board end to end through rust_router.

use pcb_core::{
    compute_ratsnest, BoardEvent, BoardHistory, DemoBoardGenerator, EventSource,
};
use pcb_router::{RouteConfig, RouteSession, RouterControl};

fn route_demo(cfg: RouteConfig) -> (Vec<BoardEvent>, pcb_router::RouteSummary) {
    let board = DemoBoardGenerator::new().board();
    let mut session = RouteSession::new(&board, cfg);
    let mut events = Vec::new();
    let mut guard = 0u64;
    while !session.is_finished() {
        session.advance(250, &mut |e: BoardEvent| events.push(e));
        guard += 1;
        assert!(guard < 50_000_000, "router did not finish");
    }
    (events, session.summary().clone())
}

#[test]
fn routes_the_demo_board_end_to_end() {
    // Every net, GND and +3V3 included: with no planes on this 2-layer board
    // the power nets have to cross the signal tracks, which needs vias.
    let cfg = RouteConfig { skip_power_nets: false, ..RouteConfig::default() };
    let (events, summary) = route_demo(cfg);
    eprintln!("{summary:?}");

    assert!(matches!(events.first(), Some(BoardEvent::StageStarted { .. })));
    match events.last() {
        Some(BoardEvent::StageCompleted { routed_nets, unrouted_nets, drc_violations, .. }) => {
            assert!(*routed_nets > 0);
            assert_eq!(*unrouted_nets, 0, "failed: {:?}", summary.failed);
            assert_eq!(*drc_violations, 0);
        }
        other => panic!("last event: {other:?}"),
    }
    let segs = events.iter().filter(|e| matches!(e, BoardEvent::SegmentAdded(_))).count();
    let vias = events.iter().filter(|e| matches!(e, BoardEvent::ViaPlaced(_))).count();
    let waves = events.iter().filter(|e| matches!(e, BoardEvent::SearchWavefront { .. })).count();
    assert!(segs > 0, "no SegmentAdded");
    assert!(vias > 0, "no ViaPlaced");
    assert!(waves > 0, "no SearchWavefront");

    // Replay through the history: seqs are monotonic and every routed net
    // ends up connected (no airwires left).
    let mut h = BoardHistory::new();
    h.publish(EventSource::DemoGenerator, BoardEvent::BoardLoaded(DemoBoardGenerator::new().board()), 0);
    let mut last = h.latest_seq();
    for (i, e) in events.into_iter().enumerate() {
        let env = h.publish(EventSource::EmbeddedRouter, e, i as u64);
        assert_eq!(env.seq, last + 1);
        last = env.seq;
    }
    let board = &h.head().board;
    for (net, wires) in compute_ratsnest(board) {
        let name = board.net_name(net).unwrap_or_default();
        assert!(wires.is_empty(), "{name} still has {} airwires", wires.len());
    }
}

#[test]
fn routing_is_deterministic() {
    let a = serde_json::to_string(&route_demo(RouteConfig::default()).0).unwrap();
    let b = serde_json::to_string(&route_demo(RouteConfig::default()).0).unwrap();
    assert!(a == b, "two runs on the same board differ");
}

#[test]
fn paused_router_steps_one_net_at_a_time() {
    let board = DemoBoardGenerator::new().board();
    let mut session = RouteSession::new(&board, RouteConfig::default());
    let control = RouterControl::new();
    control.set_paused(true);
    let mut events = Vec::new();
    let mut obs = |e: BoardEvent| events.push(e);

    // Paused with no budget: nothing may happen.
    assert!(!control.may_advance());

    control.step_net();
    let before = session.nets_left();
    while control.may_advance() {
        let adv = session.advance(250, &mut obs);
        control.consume(&adv);
    }
    assert_eq!(session.nets_left(), before - 1);
    assert!(control.is_paused());

    // A wavefront step stops at the next wavefront.
    control.step_wavefront();
    let mut waves = 0;
    while control.may_advance() {
        let adv = session.advance(50, &mut obs);
        waves += usize::from(adv.wavefront);
        control.consume(&adv);
    }
    assert!(waves <= 1);
    assert!(!session.is_finished());
}

#[test]
fn worker_thread_streams_events_until_done() {
    let board = DemoBoardGenerator::new().board();
    let handle = pcb_router::spawn_router(board, RouteConfig::default(), RouterControl::new(), 4096, || {});
    let mut done = false;
    let mut segs = 0;
    for e in handle.events.iter() {
        match e {
            BoardEvent::SegmentAdded(_) => segs += 1,
            BoardEvent::StageCompleted { unrouted_nets, .. } => {
                assert_eq!(unrouted_nets, 0);
                done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(done && segs > 0);
    assert!(handle.join().is_some());
}

#[test]
fn cancel_ends_the_run_with_stage_completed() {
    let board = DemoBoardGenerator::new().board();
    let control = RouterControl::new();
    control.set_paused(true);
    let handle = pcb_router::spawn_router(board, RouteConfig::default(), control.clone(), 4096, || {});
    control.cancel();
    let last = handle.events.iter().last();
    assert!(matches!(last, Some(BoardEvent::StageCompleted { .. })), "{last:?}");
}

#[test]
fn excluded_layer_gets_no_copper() {
    // Keep the router off B.Cu: everything must go on F.Cu, with no vias.
    let cfg = RouteConfig { excluded_layers: vec![pcb_core::LayerId::BCu], ..RouteConfig::default() };
    let (events, summary) = route_demo(cfg);
    let mut segs = 0;
    for e in &events {
        match e {
            BoardEvent::SegmentAdded(s) => {
                segs += 1;
                assert_eq!(s.layer, pcb_core::LayerId::FCu, "segment on {:?}", s.layer);
            }
            BoardEvent::ViaPlaced(_) => panic!("via placed with B.Cu excluded"),
            _ => {}
        }
    }
    assert!(segs > 0, "nothing routed: {summary:?}");
}
