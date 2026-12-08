//! SPEC 14.11 wave 1 on the A500-ARClone board, when it is checked out
//! beside this repository (or `PCB_LIVE_A500` names its `.kicad_pcb`):
//! the blockers of its unrouted signal airwires. Skipped otherwise.

use pcb_core::assist::{BlockerKind, ItemKind};
use pcb_core::{compute_ratsnest, is_power_net_name, LayerId};
use pcb_router::blockers::airwire_blockers;
use pcb_router::RouteConfig;

fn a500() -> Option<pcb_core::BoardSnapshot> {
    let path = std::env::var("PCB_LIVE_A500")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../A500-ARClone/A500-ARClone/A500-ARClone.kicad_pcb"));
    if !path.exists() {
        eprintln!("skipped: no A500 board at {}", path.display());
        return None;
    }
    Some(pcb_core::kicad::parse_kicad_pcb_file(&path).expect("parses"))
}

#[test]
fn a500_unrouted_airwires_are_explained() {
    let Some(b) = a500() else { return };
    // As the viewer routes it: In1.Cu is the ground plane.
    let cfg = RouteConfig { excluded_layers: vec![LayerId::In1Cu], ..RouteConfig::default() };
    let mut classes = std::collections::BTreeMap::<String, usize>::new();
    for (net, wires) in compute_ratsnest(&b) {
        let name = b.net_name(net).unwrap_or_default();
        if net == 0 || is_power_net_name(name) {
            continue;
        }
        for w in wires {
            let r = airwire_blockers(&b, &cfg, net, w.from, w.to);
            for e in [&r.from, &r.to] {
                *classes.entry(format!("{:?}", e.class)).or_default() += 1;
                if e.class != BlockerKind::PathBlocked {
                    let names: Vec<String> = e.blockers.iter().map(|x| x.describe()).collect();
                    eprintln!("{name} {:?} {:?} free={:?} via={}: {}", e.pad, e.class, e.free_directions_deg, e.via_fits, names.join("; "));
                }
            }
            // A boxed-in end names what boxes it in.
            for e in [&r.from, &r.to].into_iter().filter(|e| e.class == BlockerKind::BoxedIn) {
                assert!(!e.blockers.is_empty(), "{name} {:?}", e.pad);
            }
        }
    }
    eprintln!("{classes:?}");
}

/// Route the board as the viewer does, then explain every airwire the run
/// gave up on (slower: `cargo test -p pcb-router --release --test
/// a500_blockers -- --ignored --nocapture`).
#[test]
#[ignore]
fn a500_failed_airwires_after_a_route() {
    let Some(b) = a500() else { return };
    let cfg = RouteConfig {
        excluded_layers: vec![LayerId::In1Cu],
        keep_valid_copper: true,
        net_classes: pcb_core::NetClass::defaults(),
        ..RouteConfig::default()
    };
    let mut s = pcb_router::RouteSession::new(&b, cfg.clone());
    while !s.is_finished() {
        s.advance(0, &mut |_e: pcb_core::BoardEvent| {});
    }
    let after = s.board().clone();
    let failed = s.summary().failed_airwires.clone();
    eprintln!("{} failed airwires", failed.len());
    let mut boxed_with_tracks = 0;
    for f in &failed {
        let net = after.net_id(&f.net).unwrap();
        let r = airwire_blockers(&after, &cfg, net, f.from, f.to);
        for e in [&r.from, &r.to] {
            let names: Vec<String> = e.blockers.iter().map(|x| x.describe()).collect();
            eprintln!("{} {:?} {:?} via={}: {}", f.net, e.pad, e.class, e.via_fits, names.join("; "));
            if e.class == BlockerKind::BoxedIn && e.blockers.iter().any(|x| x.kind == ItemKind::Track) {
                boxed_with_tracks += 1;
            }
        }
    }
    eprintln!("boxed in by named tracks: {boxed_with_tracks}");
    // SPEC 14.11 wave 1: an airwire that failed for lack of room is
    // reported BoxedIn with its neighbouring tracks named. (On 2026-12-07:
    // 18 failed airwires, 15 ends boxed in, round U205 and J401.)
    if !failed.is_empty() {
        assert!(boxed_with_tracks > 0);
    }
}
