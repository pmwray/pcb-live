//! The worker engine routes, steps, pauses, cancels and runs one-shot tasks
//! the way the desktop's threads do.

use pcb_core::zonefill::FillConfig;
use pcb_core::{BoardEvent, DemoBoardGenerator};
use pcb_router::{RouteConfig, RouteSession};
use pcb_worker::{decode, encode, ControlDelta, Engine, Request, Response, MIN_WINDOW};

const WINDOW: usize = 64;

fn route(job: u64, control: ControlDelta) -> Request {
    Request::Route {
        job,
        board: DemoBoardGenerator::new().board(),
        config: RouteConfig::default(),
        control,
        window: WINDOW,
    }
}

/// `work` with room for `steps` iterations.
fn work(e: &mut Engine, steps: usize) -> Vec<Response> {
    let mut n = 0;
    e.work(|| {
        n += 1;
        n <= steps
    })
}

fn events_of(out: &[Response]) -> Vec<BoardEvent> {
    out.iter()
        .flat_map(|r| match r {
            Response::Events { events, .. } => events.clone(),
            _ => vec![],
        })
        .collect()
}

#[test]
fn a_route_in_slices_matches_a_direct_run() {
    let board = DemoBoardGenerator::new().board();
    let mut direct = Vec::new();
    let mut s = RouteSession::new(&board, RouteConfig::default());
    while !s.is_finished() {
        s.advance(250, &mut |e: BoardEvent| direct.push(e));
    }

    let mut e = Engine::new();
    e.handle(route(
        1,
        ControlDelta {
            wavefront_interval: Some(250),
            ..Default::default()
        },
    ));
    let mut got = Vec::new();
    let mut done = false;
    for _ in 0..100_000 {
        let out = work(&mut e, 3);
        let evs = events_of(&out);
        e.handle(Request::Ack {
            job: 1,
            events: evs.len(),
            window: WINDOW,
        });
        got.extend(evs);
        if out
            .iter()
            .any(|r| matches!(r, Response::RouteDone { job: 1 }))
        {
            done = true;
            break;
        }
    }
    assert!(done, "the route finished");
    assert_eq!(got, direct);
    assert!(!e.has_work());
}

#[test]
fn unacknowledged_events_hold_the_route() {
    let mut e = Engine::new();
    // Frequent wavefronts: many more events than the window.
    e.handle(route(
        1,
        ControlDelta {
            wavefront_interval: Some(5),
            ..Default::default()
        },
    ));
    let first = events_of(&work(&mut e, 1_000_000));
    assert!(
        first.len() >= WINDOW && first.len() < WINDOW + 200,
        "stopped near the window: {}",
        first.len()
    );
    assert!(!e.has_work());
    assert!(work(&mut e, 1000).is_empty());

    // Taking none but widening the window lets it run on to the new size.
    e.handle(Request::Ack {
        job: 1,
        events: 0,
        window: 4 * WINDOW,
    });
    let more = events_of(&work(&mut e, 1_000_000));
    let total = first.len() + more.len();
    assert!((4 * WINDOW..4 * WINDOW + 200).contains(&total), "ran on to the wider window: {total}");

    // A window below the minimum is raised to it.
    e.handle(Request::Ack {
        job: 1,
        events: total,
        window: 1,
    });
    let small = events_of(&work(&mut e, 1_000_000));
    assert!(small.len() >= MIN_WINDOW && small.len() < MIN_WINDOW + 200, "{}", small.len());
}

#[test]
fn paused_routes_step_one_net_at_a_time_and_cancel_cleanly() {
    let mut e = Engine::new();
    e.handle(route(
        1,
        ControlDelta {
            paused: Some(true),
            ..Default::default()
        },
    ));
    assert!(
        work(&mut e, 1000).is_empty(),
        "paused before the first step"
    );

    e.handle(Request::Control {
        job: 1,
        delta: ControlDelta {
            step_nets: 1,
            ..Default::default()
        },
    });
    let mut evs = Vec::new();
    for _ in 0..10_000 {
        let out = events_of(&work(&mut e, 10));
        e.handle(Request::Ack {
            job: 1,
            events: out.len(),
            window: WINDOW,
        });
        if out.is_empty() && !e.has_work() {
            break;
        }
        evs.extend(out);
    }
    assert!(
        evs.iter().any(|x| matches!(x, BoardEvent::SegmentAdded(_))),
        "one net routed"
    );
    assert!(
        !evs.iter()
            .any(|x| matches!(x, BoardEvent::StageCompleted { .. })),
        "and then it waits"
    );

    e.handle(Request::Control {
        job: 1,
        delta: ControlDelta {
            cancel: true,
            ..Default::default()
        },
    });
    let out = work(&mut e, 10);
    assert!(events_of(&out)
        .iter()
        .any(|x| matches!(x, BoardEvent::StageCompleted { .. })));
    assert!(matches!(out.last(), Some(Response::RouteDone { job: 1 })));
}

#[test]
fn a_dropped_job_says_nothing_more_and_a_new_route_replaces_the_old() {
    let mut e = Engine::new();
    e.handle(route(1, ControlDelta::default()));
    let _ = work(&mut e, 5);
    e.handle(Request::Drop { job: 1 });
    assert!(work(&mut e, 1000).is_empty());

    e.handle(route(2, ControlDelta::default()));
    e.handle(route(3, ControlDelta::default()));
    let out = work(&mut e, 5);
    assert!(out.iter().all(|r| r.job() == Some(3)));
}

#[test]
fn tasks_check_fill_and_parse() {
    let board = DemoBoardGenerator::new().board();
    let mut e = Engine::new();
    e.handle(Request::Drc {
        job: 7,
        board: board.clone(),
        config: RouteConfig::default(),
    });
    e.handle(Request::Fill {
        job: 8,
        board,
        config: FillConfig::default(),
    });
    e.handle(Request::Parse {
        job: 9,
        name: "x".into(),
        text: "(kicad_pcb (version 20240108) (generator pcbnew))".into(),
    });
    e.handle(Request::Parse {
        job: 10,
        name: "bad".into(),
        text: "not a board".into(),
    });
    e.handle(Request::Drop { job: 8 });
    let out = work(&mut e, 100);
    let jobs: Vec<u64> = out.iter().filter_map(Response::job).collect();
    assert_eq!(jobs, vec![7, 9, 10], "in order, without the dropped one");
    assert!(matches!(&out[1], Response::Parsed { board: Ok(_), .. }));
    assert!(matches!(&out[2], Response::Parsed { board: Err(_), .. }));
}

#[test]
fn messages_survive_json() {
    let r = route(
        4,
        ControlDelta {
            paused: Some(true),
            step_nets: 2,
            ..Default::default()
        },
    );
    let back: Request = decode(&encode(&r)).unwrap();
    assert_eq!(encode(&back), encode(&r));
}
