//! BoardHistory: transforms on FootprintMoved, deterministic scrubbing,
//! diff tracking, and the spatial index / ratsnest following the cursor.

use pcb_core::history::BoardHistory;
use pcb_core::ids::fnv1a64;
use pcb_core::spatial::SpatialIndex;
use pcb_core::{
    BoardEvent, BoardState, DemoBoardGenerator, EventSource, LayerId, TrackSegment, Via,
};

fn close(a: [f64; 2], b: [f64; 2]) -> bool {
    (a[0] - b[0]).abs() < 1e-9 && (a[1] - b[1]).abs() < 1e-9
}

fn loaded() -> BoardHistory {
    let mut h = BoardHistory::new();
    h.publish(
        EventSource::DemoGenerator,
        BoardEvent::BoardLoaded(DemoBoardGenerator::new().board()),
        0,
    );
    h
}

#[test]
fn footprint_moved_recomputes_pad_transforms() {
    let mut h = loaded();
    let before = h.state().board.footprints["C1"].clone();
    let pad = &before.pads[0];
    assert_eq!(pad.local_position, [-0.5, 0.0]);

    h.publish(
        EventSource::KiCad10Ipc,
        BoardEvent::FootprintMoved {
            reference: "C1".into(),
            x_mm: 12.0,
            y_mm: 8.0,
            rotation_deg: 30.0,
            layer: LayerId::FCu,
        },
        1,
    );
    let fp = &h.state().board.footprints["C1"];
    let pad = &fp.pads[0];
    // SPEC 9.2 with theta = 30°:
    let t = 30f64.to_radians();
    let (xl, yl) = (-0.5, 0.0);
    let want = [12.0 + xl * t.cos() + yl * t.sin(), 8.0 - xl * t.sin() + yl * t.cos()];
    assert!(close(pad.position, want), "{:?} vs {want:?}", pad.position);
    assert_eq!(pad.rotation_deg, 30.0 + pad.local_rotation_deg);

    // Quarter turns are exact.
    h.publish(
        EventSource::KiCad10Ipc,
        BoardEvent::FootprintMoved {
            reference: "C1".into(),
            x_mm: 12.0,
            y_mm: 8.0,
            rotation_deg: 90.0,
            layer: LayerId::FCu,
        },
        2,
    );
    let pad = &h.state().board.footprints["C1"].pads[0];
    assert_eq!(pad.position, [12.0, 8.5]);
    assert_eq!(pad.rotation_deg, 90.0);

    // The index found the pads at their new place.
    let idx = h.index();
    let hits = idx.query_rect([11.9, 8.4], [12.1, 8.6]);
    assert!(hits.contains(&pcb_core::SpatialItem::Pad(pad.id)));
    let stale = idx.query_rect(
        [before.pads[0].position[0] - 0.01, before.pads[0].position[1] - 0.01],
        [before.pads[0].position[0] + 0.01, before.pads[0].position[1] + 0.01],
    );
    assert!(!stale.contains(&pcb_core::SpatialItem::Pad(pad.id)));
}

#[test]
fn flipping_to_bottom_mirrors_pads() {
    let mut h = loaded();
    h.publish(
        EventSource::KiCad10Ipc,
        BoardEvent::FootprintMoved {
            reference: "C3".into(),
            x_mm: 19.0,
            y_mm: 27.5,
            rotation_deg: 0.0,
            layer: LayerId::BCu,
        },
        1,
    );
    let fp = &h.state().board.footprints["C3"];
    assert_eq!(fp.layer, LayerId::BCu);
    assert_eq!(fp.pads[0].local_position, [0.5, 0.0]);
    assert!(fp.pads[0].on_layer(LayerId::BCu));
    assert!(!fp.pads[0].on_layer(LayerId::FCu));
}

/// A long, varied event stream on the demo board: the routing script, then
/// rounds of moves, rip-ups, re-routes, removals and annotations, well past
/// several snapshot intervals.
fn long_history(interval: usize) -> BoardHistory {
    let gen = DemoBoardGenerator::new();
    let mut h = BoardHistory::with_snapshot_interval(interval);
    let mut t = 0;
    let mut publish = |h: &mut BoardHistory, e: BoardEvent| {
        t += 10;
        h.publish(EventSource::EmbeddedRouter, e, t);
    };
    publish(&mut h, BoardEvent::BoardLoaded(gen.board()));
    for e in gen.routing_script() {
        publish(&mut h, e);
    }
    let refs = ["C1", "C2", "C3", "C4", "C5", "C6", "Y1", "J1"];
    let mut k = 0u64;
    while h.events.len() < 1300 {
        k += 1;
        let r = refs[(k as usize) % refs.len()];
        let fp = h.head().board.footprints[r].clone();
        publish(
            &mut h,
            BoardEvent::FootprintMoved {
                reference: r.into(),
                x_mm: fp.position[0] + ((k % 7) as f64 - 3.0) * 0.25,
                y_mm: fp.position[1] + ((k % 5) as f64 - 2.0) * 0.25,
                rotation_deg: ((k * 15) % 360) as f64,
                layer: if k.is_multiple_of(11) { fp.layer.flip_side() } else { fp.layer },
            },
        );
        let net = (k % 20) as u32 + 1;
        let seg = TrackSegment {
            id: fnv1a64(&format!("t:{k}")),
            kicad_uuid: None,
            net_id: net,
            layer: if k.is_multiple_of(2) { LayerId::FCu } else { LayerId::BCu },
            start: [(k % 50) as f64, (k % 40) as f64],
            end: [((k + 3) % 50) as f64, ((k + 7) % 40) as f64],
            width_mm: 0.2,
            locked: false,
        };
        publish(&mut h, BoardEvent::SegmentAdded(seg));
        if k.is_multiple_of(3) {
            publish(
                &mut h,
                BoardEvent::SegmentRemoved {
                    segment_id: fnv1a64(&format!("t:{}", k - 1)),
                },
            );
        }
        if k.is_multiple_of(4) {
            publish(
                &mut h,
                BoardEvent::ViaPlaced(Via {
                    id: fnv1a64(&format!("v:{}", k % 9)), // re-placed ids exercise upserts
                    kicad_uuid: None,
                    net_id: net,
                    position: [(k % 45) as f64 + 2.0, (k % 35) as f64 + 2.0],
                    diameter_mm: 0.6,
                    drill_mm: 0.3,
                    start_layer: LayerId::FCu,
                    end_layer: LayerId::BCu,
                    locked: false,
                }),
            );
        }
        if k.is_multiple_of(17) {
            let name = h.head().board.nets[&net].clone();
            publish(&mut h, BoardEvent::NetRippedUp { net_id: net, net_name: name });
        }
        if k.is_multiple_of(13) {
            publish(
                &mut h,
                BoardEvent::AnnotationAdded {
                    id: format!("a{}", k % 4),
                    x_mm: k as f64 % 50.0,
                    y_mm: 5.0,
                    text: format!("note {k}"),
                    severity: pcb_core::Severity::Warning,
                },
            );
        }
        if k.is_multiple_of(29) {
            publish(&mut h, BoardEvent::AnnotationCleared { id: None });
        }
    }
    h
}

fn assert_index_matches(h: &BoardHistory) {
    let fresh = SpatialIndex::build(&h.state().board);
    assert_eq!(h.index().all_items(), fresh.all_items(), "index drifted at {}", h.cursor_seq);
    let (lo, hi) = ([-5.0, -5.0], [55.0, 45.0]);
    assert_eq!(h.index().query_rect(lo, hi), fresh.query_rect(lo, hi));
}

#[test]
fn snapshots_every_interval_and_on_load() {
    let h = long_history(500);
    let keys: Vec<u64> = h.snapshots.keys().copied().collect();
    assert_eq!(keys[0], 1, "BoardLoaded snapshot");
    assert!(keys.contains(&500) && keys.contains(&1000), "{keys:?}");
    assert_eq!(h.latest_seq() as usize, h.events.len());
    // Seqs are strictly monotonic from 1.
    for (i, e) in h.events.iter().enumerate() {
        assert_eq!(e.seq, i as u64 + 1);
    }
}

#[test]
fn scrubbing_is_deterministic_both_ways() {
    for interval in [500, 37] {
        let mut h = long_history(interval);
        let latest = h.latest_seq();
        let head: BoardState = h.head().clone();
        assert_eq!(h.state(), &head, "following view equals head");

        // A fixed pseudo-random walk over the timeline, backwards and forwards.
        let mut x: u64 = 0x2545_f491_4f6c_dd1d;
        let mut targets = vec![0, 1, latest, 2, 499, 500, 501, latest - 1, 250, 1000, 999, 1001];
        for _ in 0..40 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            targets.push(x % (latest + 1));
        }
        for &t in &targets {
            h.seek(t);
            assert_eq!(h.cursor_seq, t);
            let want = h.replay_from_scratch(t);
            assert_eq!(h.state(), &want, "state at {t} (interval {interval})");
            assert_index_matches(&h);
        }

        // Stepping one event at a time matches too.
        h.seek(480);
        for _ in 0..40 {
            h.step_forward();
            assert_eq!(h.state(), &h.replay_from_scratch(h.cursor_seq));
        }
        for _ in 0..40 {
            h.step_back();
            assert_eq!(h.state(), &h.replay_from_scratch(h.cursor_seq));
        }

        h.follow_live();
        assert_eq!(h.state(), &head);
        assert!(h.is_following());
    }
}

#[test]
fn appending_while_scrubbed_back_keeps_the_view() {
    let mut h = long_history(500);
    h.seek(100);
    let view = h.state().clone();
    let latest = h.latest_seq();
    h.publish(
        EventSource::ClaudeCode,
        BoardEvent::AnnotationAdded {
            id: "late".into(),
            x_mm: 1.0,
            y_mm: 1.0,
            text: "added while scrubbed".into(),
            severity: pcb_core::Severity::Info,
        },
        99_999,
    );
    assert_eq!(h.cursor_seq, 100);
    assert_eq!(h.state(), &view);
    assert_eq!(h.latest_seq(), latest + 1);
    assert!(h.head().meta.annotations.contains_key("late"));
    h.follow_live();
    assert!(h.state().meta.annotations.contains_key("late"));
}

#[test]
fn appended_seqs_must_increase() {
    let mut h = loaded();
    let mut env = h.events[0].clone();
    env.seq = 1;
    assert!(h.append(env.clone()).is_err());
    env.seq = 10; // gaps are fine
    assert!(h.append(env).is_ok());
    assert_eq!(h.latest_seq(), 10);
}

#[test]
fn diff_highlights_items_after_the_base() {
    let gen = DemoBoardGenerator::new();
    let mut h = BoardHistory::new();
    for e in gen.envelopes(1, 0, 5) {
        h.append(e).unwrap();
    }
    // Base just after the load: every routed item is new, pads are not.
    h.set_diff_base(Some(1));
    let st = h.state();
    let seg = *st.board.segments.keys().next().unwrap();
    let pad = st.board.footprints["U1"].pads[0].id;
    assert!(h.is_diff_new(pcb_core::SpatialItem::Segment(seg)));
    assert!(!h.is_diff_new(pcb_core::SpatialItem::Pad(pad)));
    // Base at the head: nothing is new.
    h.set_diff_base(Some(h.latest_seq()));
    assert!(!h.is_diff_new(pcb_core::SpatialItem::Segment(seg)));
    // No base: nothing is highlighted.
    h.set_diff_base(None);
    assert!(!h.is_diff_new(pcb_core::SpatialItem::Segment(seg)));
}

#[test]
fn stages_and_markers() {
    let gen = DemoBoardGenerator::new();
    let mut h = BoardHistory::new();
    for e in gen.envelopes(1, 0, 5) {
        h.append(e).unwrap();
    }
    let stages = &h.state().meta.stages;
    assert_eq!(stages.len(), 1);
    let done = stages[0].completed.as_ref().expect("stage completed");
    // Every signal net routed; only the plane nets are left.
    assert_eq!(done.unrouted_nets, 2);
    let kinds: Vec<&str> = h.timeline_markers().iter().map(|(_, k)| *k).collect();
    assert_eq!(kinds, ["BoardLoaded", "StageStarted", "StageCompleted"]);
    assert!(h.state().meta.wavefront.is_some());
}

#[test]
fn locks_survive_rip_up_and_reports_are_kept() {
    use pcb_core::{DrcKind, DrcMarker, SuggestionStatus};
    let mut h = loaded();
    let net = *h.state().board.nets.keys().find(|n| **n != 0).unwrap();
    let seg = |id: &str, locked: bool| TrackSegment {
        id: fnv1a64(id),
        kicad_uuid: None,
        net_id: net,
        layer: LayerId::FCu,
        start: [1.0, 1.0],
        end: [2.0, 1.0],
        width_mm: 0.2,
        locked,
    };
    h.publish(EventSource::EmbeddedRouter, BoardEvent::SegmentAdded(seg("a", false)), 1);
    h.publish(EventSource::EmbeddedRouter, BoardEvent::SegmentAdded(seg("b", false)), 2);
    h.publish(
        EventSource::KiCad10Ipc,
        BoardEvent::ItemsLocked { segments: vec![fnv1a64("b")], vias: vec![], footprints: vec!["C1".into()], locked: true },
        3,
    );
    assert!(h.state().board.footprints["C1"].locked);
    h.publish(EventSource::EmbeddedRouter, BoardEvent::NetRippedUp { net_id: net, net_name: String::new() }, 4);
    let b = &h.state().board;
    assert!(!b.segments.contains_key(&fnv1a64("a")));
    assert!(b.segments[&fnv1a64("b")].locked, "locked track kept");

    let marker = DrcMarker { kind: DrcKind::Edge, a: fnv1a64("b"), b: None, layer: LayerId::FCu, at: [1.0, 1.0], gap_mm: 0.1, required_mm: 0.3, detail: None };
    h.publish(EventSource::EmbeddedRouter, BoardEvent::DrcReported { stage_id: None, markers: vec![marker.clone()] }, 5);
    assert_eq!(h.state().meta.drc.as_ref().unwrap().1, vec![marker]);

    h.publish(
        EventSource::ClaudeCode,
        BoardEvent::PlacementSuggested {
            id: "s1".into(),
            reference: "C1".into(),
            x_mm: 5.0,
            y_mm: 5.0,
            rotation_deg: 90.0,
            layer: LayerId::FCu,
            reason: "closer to U1".into(),
        },
        6,
    );
    assert_eq!(h.state().meta.suggestions["s1"].status, SuggestionStatus::Pending);
    h.publish(EventSource::EmbeddedRouter, BoardEvent::PlacementSuggestionResolved { id: "s1".into(), accepted: false }, 7);
    assert_eq!(h.state().meta.suggestions["s1"].status, SuggestionStatus::Rejected);
    // Scrubbing back before the report and forward again is deterministic.
    let latest = h.latest_seq();
    h.seek(latest - 3);
    assert!(h.state().meta.drc.is_none() && h.state().meta.suggestions.is_empty());
    h.seek(latest);
    assert_eq!(h.state().meta.suggestions["s1"].status, SuggestionStatus::Rejected);
}
