//! SPEC 13.4 on the A500-ARClone board, when it is checked out beside this
//! repository (or `PCB_LIVE_A500` names its `.kicad_pcb`). Skipped otherwise.

use pcb_core::placement::{companions, decoupling_report, follow_pose, followers, DecouplingConfig, DecouplingIssue, PartPose};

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

fn pins_without_cap<'a>(r: &'a [DecouplingIssue], part: &str) -> Vec<&'a str> {
    let mut v: Vec<&str> = r
        .iter()
        .filter_map(|i| match i {
            DecouplingIssue::PinWithoutCap { reference, pad, .. } if reference == part => Some(pad.as_str()),
            _ => None,
        })
        .collect();
    v.sort_by_key(|p| p.parse::<u32>().unwrap_or(u32::MAX));
    v
}

#[test]
fn a500_decoupling_acceptance() {
    let Some(b) = a500() else { return };
    let cfg = DecouplingConfig::default();
    let r = decoupling_report(&b, &cfg);
    for i in &r {
        eprintln!("{}", i.describe(&b));
    }
    eprintln!("companions: {:?}", companions(&b, &cfg).of_owner);
    assert_eq!(pins_without_cap(&r, "U201"), ["7", "18", "31", "42"]);
    assert_eq!(pins_without_cap(&r, "U203"), ["18", "31"]);
    for c in ["C206", "C209"] {
        assert!(
            r.iter().any(|i| matches!(i, DecouplingIssue::CapFar { cap, .. } | DecouplingIssue::CapUnowned { cap, .. } if cap == c)),
            "{c}"
        );
    }
    for u in ["U205", "U207", "U211"] {
        assert!(!r.iter().any(|i| i.reference() == u), "{u} has no issue");
    }
}

#[test]
fn a500_u206_takes_c215_and_c218_along() {
    let Some(b) = a500() else { return };
    let map = companions(&b, &DecouplingConfig::default());
    let f = followers(&b, &map, &std::collections::BTreeSet::from(["U206".to_string()]));
    assert!(f.contains(&"C215".to_string()) && f.contains(&"C218".to_string()), "{f:?}");
    let u = &b.footprints["U206"];
    let from = PartPose::of(u);
    let to = PartPose { position: [u.position[0] + 7.0, u.position[1] - 3.0], ..from };
    for c in ["C215", "C218"] {
        let cap = &b.footprints[c];
        assert_eq!(cap.layer, pcb_core::LayerId::BCu);
        let p = follow_pose(from, to, PartPose::of(cap));
        assert_eq!(p.layer, pcb_core::LayerId::BCu);
        let d0 = pcb_core::geometry::dist(cap.position, u.position);
        let d1 = pcb_core::geometry::dist(p.position, to.position);
        assert!((d0 - d1).abs() < 1e-9, "{c}");
    }
}
