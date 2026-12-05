//! `.kicad_pcb` parsing and write/parse round trips.

use pcb_core::ids::item_id_from_uuid;
use pcb_core::kicad::{parse_kicad_pcb, write_kicad_pcb};
use pcb_core::{BoardSnapshot, DemoBoardGenerator, LayerId, PadShape};

const MINI: &str = include_str!("fixtures/mini.kicad_pcb");

fn close(a: [f64; 2], b: [f64; 2]) -> bool {
    (a[0] - b[0]).abs() < 1e-9 && (a[1] - b[1]).abs() < 1e-9
}

fn mini() -> BoardSnapshot {
    parse_kicad_pcb(MINI, "mini").expect("fixture parses")
}

#[test]
fn kicad10_nets_are_numbered_by_sorted_name() {
    let b = mini();
    let names: Vec<(u32, &str)> = b.nets.iter().map(|(k, v)| (*k, v.as_str())).collect();
    assert_eq!(names, [(0, ""), (1, "GND"), (2, "SIG")]);
}

#[test]
fn footprints_and_pad_transforms() {
    let b = mini();
    assert_eq!(b.footprints.len(), 2);

    let r1 = &b.footprints["R1"];
    assert_eq!(r1.value, "10k");
    assert_eq!(r1.layer, LayerId::FCu);
    assert_eq!(r1.rotation_deg, 90.0);
    let p1 = &r1.pads[0];
    assert_eq!(p1.pad_number, "1");
    assert_eq!(p1.net_id, 2);
    assert_eq!(p1.shape, PadShape::RoundRect);
    // The file's pad angle (90) includes the footprint's 90°, so the local
    // angle is 0 and the board angle is 90.
    assert_eq!(p1.local_rotation_deg, 0.0);
    assert_eq!(p1.rotation_deg, 90.0);
    // Local (-0.51, 0) turned 90° CCW about (10, 20) lands at (10, 20.51).
    assert!(close(p1.position, [10.0, 20.51]), "{:?}", p1.position);
    assert_eq!(
        p1.layers,
        vec![
            LayerId::FCu,
            LayerId::from_kicad_name("F.Mask").unwrap(),
            LayerId::from_kicad_name("F.Paste").unwrap()
        ]
    );

    let j1 = &b.footprints["J1"];
    assert_eq!(j1.layer, LayerId::BCu);
    // "*.Cu" expands to the board's four copper layers.
    let copper: Vec<LayerId> = j1.pads[0].copper_layers().collect();
    assert_eq!(copper, [LayerId::FCu, LayerId::In1Cu, LayerId::In2Cu, LayerId::BCu]);
    assert_eq!(j1.pads[1].shape, PadShape::Circle);
    assert!(close(j1.pads[1].position, [30.0, 17.46]));
}

#[test]
fn tracks_vias_and_arcs() {
    let b = mini();
    let id = item_id_from_uuid("22222222-0000-0000-0000-000000000001");
    let s = &b.segments[&id];
    assert_eq!(s.kicad_uuid.as_deref(), Some("22222222-0000-0000-0000-000000000001"));
    assert_eq!(s.start, [10.0, 19.49]);
    assert_eq!(s.width_mm, 0.2);
    assert_eq!(s.layer, LayerId::FCu);

    // The arc becomes chords: two plain segments plus at least 18 chords
    // for a half-circle-ish sweep, all on SIG, joined end to end.
    let chords: Vec<_> = b.segments.values().filter(|s| s.kicad_uuid.is_none()).collect();
    assert!(chords.len() >= 10, "{} chords", chords.len());
    assert!(chords.iter().any(|c| c.start == [20.0, 19.49]));
    assert!(chords.iter().any(|c| c.end == [25.0, 19.49]));

    let via = b.vias.values().next().unwrap();
    assert_eq!(via.position, [25.0, 19.49]);
    assert_eq!((via.diameter_mm, via.drill_mm), (0.6, 0.3));
    assert_eq!((via.start_layer, via.end_layer), (LayerId::FCu, LayerId::BCu));
    assert_eq!(b.vias.len(), 1);
}

#[test]
fn outline_is_chained_and_silk_ignored() {
    let b = mini();
    assert_eq!(b.outline.len(), 4);
    let (lo, hi) = b.bounds().unwrap();
    assert_eq!((lo, hi), ([0.0, 0.0], [40.0, 30.0]));
}

#[test]
fn zones_are_parsed_not_turned_into_tracks() {
    let b = mini();
    // The fill adds no copper items...
    assert!(b.segments.values().all(|s| s.layer != LayerId::In1Cu));
    // ...but is kept as a zone.
    assert_eq!(b.zones.len(), 1);
    let z = b.zones.values().next().unwrap();
    assert_eq!(b.net_name(z.net_id), Some("GND"));
    assert_eq!(z.layer, LayerId::In1Cu);
    assert_eq!(z.filled, vec![vec![[0.0, 0.0], [40.0, 0.0], [40.0, 30.0], [0.0, 30.0]]]);
    assert!(z.keepout.is_none());
}

#[test]
fn multi_layer_keepout_becomes_one_zone_per_layer() {
    let text = r#"(kicad_pcb (version 20240108)
        (layers (0 "F.Cu" signal) (4 "In1.Cu" signal) (2 "B.Cu" signal))
        (zone (layers "F.Cu" "B.Cu") (uuid "a0d42e23-9124-4515-a87a-c507dfb6b024") (name "antenna")
            (keepout (tracks not_allowed) (vias not_allowed) (pads allowed) (copperpour not_allowed) (footprints allowed))
            (polygon (pts (xy 1 1) (xy 5 1) (xy 5 3) (xy 1 3)))))"#;
    let b = parse_kicad_pcb(text, "k").unwrap();
    let mut layers: Vec<LayerId> = b.zones.values().map(|z| z.layer).collect();
    layers.sort();
    assert_eq!(layers, vec![LayerId::FCu, LayerId::BCu]);
    for z in b.zones.values() {
        assert_eq!(z.name, "antenna");
        assert_eq!(z.net_id, 0);
        assert_eq!(z.outline.len(), 4);
        let k = z.keepout.unwrap();
        assert!(k.tracks && k.vias && k.copper_pour);
    }
    // And it survives the writer.
    let again = parse_kicad_pcb(&write_kicad_pcb(&b), "k").unwrap();
    assert_eq!(again.zones, b.zones);
}

#[test]
fn round_trip_through_writer() {
    let a = mini();
    let text = write_kicad_pcb(&a);
    let b = parse_kicad_pcb(&text, "mini").expect("written board parses");
    assert_eq!(a, b, "write/parse changed the board");
    // And a second lap is byte-identical.
    assert_eq!(text, write_kicad_pcb(&b));
}

#[test]
fn demo_board_round_trips() {
    let a = DemoBoardGenerator::new().board();
    let b = parse_kicad_pcb(&write_kicad_pcb(&a), &a.board_name).unwrap();
    assert_eq!(a, b);
}

#[test]
fn snapshot_json_round_trip() {
    let a = mini();
    let json = serde_json::to_string(&a).unwrap();
    let b: BoardSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(a, b);
}

/// Parse a real board when `PCB_LIVE_TEST_BOARD` points at one.
#[test]
fn real_board_if_provided() {
    let Ok(path) = std::env::var("PCB_LIVE_TEST_BOARD") else {
        return;
    };
    let t = std::time::Instant::now();
    let b = pcb_core::kicad::parse_kicad_pcb_file(std::path::Path::new(&path)).unwrap();
    eprintln!(
        "{}: {} footprints, {} nets, {} segments, {} vias, outline {} pts, {:?}",
        b.board_name,
        b.footprints.len(),
        b.nets.len(),
        b.segments.len(),
        b.vias.len(),
        b.outline.len(),
        t.elapsed()
    );
    assert!(!b.footprints.is_empty());
    let again = parse_kicad_pcb(&write_kicad_pcb(&b), &b.board_name).unwrap();
    assert_eq!(b.segments, again.segments);
    assert_eq!(b.vias, again.vias);
    assert_eq!(b.nets, again.nets);
}



/// A footprint with one drawing of each kind, in both KiCad 10's
/// `(stroke (width ..))` form and the older bare `(width ..)`.
const DRAWINGS: &str = r#"(kicad_pcb
	(layers (0 "F.Cu" signal) (2 "B.Cu" signal))
	(footprint "test:U"
		(layer "F.Cu")
		(uuid "22222222-0000-0000-0000-000000000001")
		(at 10 20 90)
		(property "Reference" "U1")
		(fp_line (start -1 -2) (end 1 -2) (stroke (width 0.12) (type solid)) (layer "F.SilkS"))
		(fp_rect (start -1.5 -2.5) (end 1.5 2.5) (stroke (width 0.05) (type default)) (fill no) (layer "F.CrtYd"))
		(fp_circle (center 0 0) (end 0.5 0) (width 0.1) (layer "F.Fab"))
		(fp_arc (start -1 2) (mid 0 3) (end 1 2) (stroke (width 0.12) (type solid)) (layer "F.SilkS"))
		(fp_poly (pts (xy -1.2 -2.2) (xy -0.8 -2.2) (xy -1.2 -1.8)) (stroke (width 0) (type solid)) (fill yes) (layer "F.SilkS"))
		(fp_line (start 0 0) (end 1 1) (stroke (width 0.1) (type solid)) (layer "Unknown.Layer"))
		(fp_text user "${REFERENCE}" (at 0 0) (layer "F.Fab"))
		(pad "1" smd rect (at 0 -1 90) (size 1 1) (layers "F.Cu"))
	)
)"#;

#[test]
fn footprint_drawings_are_parsed_moved_and_flipped() {
    use pcb_core::{BoardEvent, BoardHistory, EventSource, GraphicShape};
    let b = parse_kicad_pcb(DRAWINGS, "drawings").unwrap();
    let u1 = &b.footprints["U1"];
    let kinds: Vec<(&str, String)> = u1
        .graphics
        .iter()
        .map(|g| {
            let k = match g.shape {
                GraphicShape::Line { .. } => "line",
                GraphicShape::Rect { .. } => "rect",
                GraphicShape::Circle { .. } => "circle",
                GraphicShape::Arc { .. } => "arc",
                GraphicShape::Poly { .. } => "poly",
            };
            (k, g.layer.kicad_name().unwrap().to_string())
        })
        .collect();
    // The unknown layer and the text are skipped.
    assert_eq!(
        kinds,
        [("line", "F.SilkS"), ("rect", "F.CrtYd"), ("circle", "F.Fab"), ("arc", "F.SilkS"), ("poly", "F.SilkS")]
            .map(|(k, l)| (k, l.to_string()))
    );
    assert_eq!(u1.graphics[0].width_mm, 0.12);
    assert_eq!(u1.graphics[2].width_mm, 0.1, "bare (width ..) is read too");
    assert!(u1.graphics[4].filled && !u1.graphics[1].filled);

    // Drawings turn with the footprint, like pads: local (-1, -2) at 90°
    // about (10, 20) lands at (8, 21).
    let (pts, closed) = u1.graphics[0].board_points(u1);
    assert!(!closed);
    assert!(close(pts[0], [8.0, 21.0]), "{pts:?}");
    let (circle, closed) = u1.graphics[2].board_points(u1);
    assert!(closed && circle.iter().all(|p| ((p[0] - 10.0).hypot(p[1] - 20.0) - 0.5).abs() < 1e-9));

    // Written and read back unchanged.
    let again = parse_kicad_pcb(&write_kicad_pcb(&b), "drawings").unwrap();
    assert_eq!(b, again);

    // Moving to the back mirrors the drawings and swaps their layers.
    let mut h = BoardHistory::new();
    h.publish(EventSource::KiCad10Ipc, BoardEvent::BoardLoaded(b.clone()), 0);
    let mv = |layer| BoardEvent::FootprintMoved { reference: "U1".into(), x_mm: 10.0, y_mm: 20.0, rotation_deg: 90.0, layer };
    h.publish(EventSource::ClaudeCode, mv(LayerId::BCu), 1);
    let back = &h.state().board.footprints["U1"];
    assert_eq!(back.graphics[0].layer, LayerId::BSilkS);
    assert_eq!(back.graphics[1].layer.kicad_name(), Some("B.CrtYd"));
    assert_eq!(back.graphics[0].shape, GraphicShape::Line { start: [1.0, -2.0], end: [-1.0, -2.0] });
    h.publish(EventSource::ClaudeCode, mv(LayerId::FCu), 2);
    assert_eq!(h.state().board.footprints["U1"].graphics, u1.graphics, "flipping twice is a no-op");
}

#[test]
fn locks_are_read_and_written() {
    let mut a = DemoBoardGenerator::new().board();
    let r = a.footprints.keys().next().unwrap().clone();
    a.footprints.get_mut(&r).unwrap().locked = true;
    let text = write_kicad_pcb(&a);
    let b = parse_kicad_pcb(&text, &a.board_name).unwrap();
    assert!(b.footprints[&r].locked);
    // KiCad 7+ `(locked yes)` and the older bare `locked` atom.
    let src = MINI.replacen("(segment", "(segment (locked yes)", 1).replacen("(via", "(via locked", 1);
    let c = parse_kicad_pcb(&src, "mini").unwrap();
    assert_eq!(c.segments.values().filter(|s| s.locked).count(), 1);
    assert!(c.vias.values().all(|v| v.locked));
    let again = parse_kicad_pcb(&write_kicad_pcb(&c), "mini").unwrap();
    assert_eq!(c, again);
}
